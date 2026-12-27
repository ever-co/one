//! The programs' surfaces (spec 023): the core routes under `/v1/programs`, the actions behind
//! them, and the `programs` topic. Every surface reaches the same functions on [`Programs`]: the
//! REST routes, the actions (`/v1/actions`, the assistant, MCP, `ever-one call`), the `ever-one
//! programs` CLI (over REST) and the console's Cancel button (an action).
//!
//! **Who sees what.** A workspace's programs are read with `programs:read` in that workspace (a
//! stranger gets `404`, as everywhere); an installation's programs (no workspace) by elevated
//! staff with the `programs` scope only. **Who signals.** The permission the definition declares
//! for that signal, in the program's workspace; a signal with no permission is sent by code only.
//! Every signal a person sends is audited (`programs.signal`, with the reason).

use std::str::FromStr as _;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{Authorizer, OneError, Principal, WorkspaceId};
use ever_one_http_api::{ApiResult, HttpSurface, SignedIn, TopicAccess, TopicRule};
use ever_one_plugin_api::{Action, ActionContext, PluginId};
use ever_one_staff_api::Staff;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::{Engine, EventView, ListFilter, ProgramView};
use crate::model::{CANCEL, ProgramId, WAKE};
use crate::store::sql;

/// The permission that reads a workspace's programs.
pub const READ: &str = "programs:read";
/// The staff scope that reads and signals an installation's programs.
pub const STAFF_SCOPE: &str = "programs";
/// The longest reason a signal is audited with.
pub const MAX_REASON: usize = 500;

/// The id the routes mount under (`/v1/programs`), the one core surface outside the plugin rule.
pub const SURFACE_ID: PluginId = PluginId::new("programs");

/// The programs' service: what every surface calls.
#[derive(Clone)]
pub struct Programs {
    engine: Engine,
    authorizer: Arc<dyn Authorizer>,
    staff: Staff,
}

impl std::fmt::Debug for Programs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Programs")
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

fn workspace_of(view: &ProgramView) -> Option<WorkspaceId> {
    view.workspace_id
        .as_deref()
        .and_then(|w| WorkspaceId::from_str(w).ok())
}

impl Programs {
    /// The service over an engine, the installation's authorizer and the staff slot.
    #[must_use]
    pub fn new(engine: Engine, authorizer: Arc<dyn Authorizer>, staff: Staff) -> Self {
        Self {
            engine,
            authorizer,
            staff,
        }
    }

    /// The engine.
    #[must_use]
    pub const fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The program, if `principal` may read it. `within`: the workspace the caller acts in (an
    /// action's), outside which a program does not exist for it.
    async fn readable(
        &self,
        principal: &Principal,
        id: &str,
        within: Option<WorkspaceId>,
    ) -> Result<ProgramView, OneError> {
        let id = ProgramId::parse(id)?;
        let missing = || OneError::not_found(format!("program {id}"));
        let view = self.engine.get(&id).await?.ok_or_else(missing)?;
        let allowed = match workspace_of(&view) {
            Some(workspace) => {
                if within.is_some_and(|w| w != workspace) {
                    return Err(missing());
                }
                self.authorizer.authorize(principal, workspace, READ).await
            }
            // An installation program is staff's, and never reached from a workspace's action.
            None if within.is_some() => return Err(missing()),
            None => self.staff.require(principal, STAFF_SCOPE).await,
        };
        match allowed {
            Ok(()) => Ok(view),
            // A stranger learns nothing: the same answer as a program that does not exist.
            Err(
                OneError::NotFound(_) | OneError::SsoRequired(_) | OneError::SecondFactorRequired,
            ) => Err(missing()),
            Err(other) => Err(other),
        }
    }

    /// One program.
    ///
    /// # Errors
    /// [`OneError::NotFound`] when it does not exist or is not the caller's to see.
    pub async fn get(
        &self,
        principal: &Principal,
        id: &str,
        within: Option<WorkspaceId>,
    ) -> Result<ProgramView, OneError> {
        self.readable(principal, id, within).await
    }

    /// A program's timeline.
    ///
    /// # Errors
    /// As [`Programs::get`].
    pub async fn events(
        &self,
        principal: &Principal,
        id: &str,
        within: Option<WorkspaceId>,
    ) -> Result<Vec<EventView>, OneError> {
        let view = self.readable(principal, id, within).await?;
        self.engine.events(&view.id).await
    }

    /// A workspace's programs, newest first (`workspace: None`: the installation's, staff only).
    ///
    /// # Errors
    /// [`OneError::NotFound`] / [`OneError::Forbidden`] without the permission.
    pub async fn list(
        &self,
        principal: &Principal,
        workspace: Option<WorkspaceId>,
        filter: ListFilter,
    ) -> Result<Vec<ProgramView>, OneError> {
        match workspace {
            Some(w) => self.authorizer.authorize(principal, w, READ).await?,
            None => self.staff.require(principal, STAFF_SCOPE).await?,
        }
        self.engine.list(workspace, &filter).await
    }

    /// Sends `name` to a program as `principal`: the definition must accept it and declare the
    /// permission a person needs for it, which the principal must hold in the program's
    /// workspace. Audited with `reason`, in the same transaction as the signal.
    ///
    /// # Errors
    /// [`OneError::NotFound`] when the caller may not see the program, [`OneError::Invalid`] for a
    /// name it does not accept or a program that ended, [`OneError::Forbidden`] without the
    /// signal's permission (or for a signal only code sends).
    pub async fn signal(
        &self,
        principal: &Principal,
        id: &str,
        name: &str,
        reason: Option<&str>,
        within: Option<WorkspaceId>,
    ) -> Result<ProgramView, OneError> {
        let view = self.readable(principal, id, within).await?;
        let declared = self
            .engine
            .definition(&view.kind)
            .and_then(|d| d.spec().signal(name).copied());
        if declared.is_none() && name != WAKE {
            return Err(OneError::invalid(format!(
                "program {} (`{}`) does not accept the signal `{name}`",
                view.id, view.kind
            )));
        }
        let permission = declared.and_then(|s| s.permission).ok_or_else(|| {
            OneError::forbidden(format!(
                "only the platform sends `{name}` to `{}` programs",
                view.kind
            ))
        })?;
        // Installation programs: the staff check in `readable` is the permission.
        if let Some(workspace) = workspace_of(&view) {
            self.authorizer
                .authorize(principal, workspace, permission)
                .await?;
        }
        let reason = reason.map(str::trim).filter(|r| !r.is_empty());
        if reason.is_some_and(|r| r.chars().count() > MAX_REASON) {
            return Err(OneError::invalid(format!(
                "a reason is at most {MAX_REASON} characters"
            )));
        }
        if name == WAKE
            && view.wait_reason == Some(crate::model::WaitReason::Window)
            && reason.is_none()
        {
            // Q-H02-5: skipping a maintenance window is audited with its reason.
            return Err(OneError::invalid(
                "say why: a `wake` that skips a maintenance window needs a reason",
            ));
        }
        // As the program's plugin (spec 010): its role may append to the audit log and write its
        // own programs; the core runtime's may not touch the audit log.
        let pool = self
            .engine
            .pool_for(crate::definition::owner_of(&view.kind));
        let mut tx = pool.begin().await.map_err(sql)?;
        self.engine
            .signal_by(&mut tx, &view.id, name, principal, reason)
            .await?;
        tx.commit().await.map_err(sql)?;
        self.engine
            .get(&view.id)
            .await?
            .ok_or_else(|| OneError::not_found(format!("program {}", view.id)))
    }

    /// The actions (registered by the composition root with every plugin's).
    #[must_use]
    pub fn actions(&self) -> Vec<Arc<dyn Action>> {
        vec![
            Arc::new(ListAction(self.clone())),
            Arc::new(GetAction(self.clone())),
            Arc::new(EventsAction(self.clone())),
            Arc::new(SignalAction(self.clone())),
            Arc::new(CancelAction(self.clone())),
        ]
    }

    /// The HTTP surface (`/v1/programs`, the `programs:` topic).
    #[must_use]
    pub fn surface(&self) -> ProgramsSurface {
        ProgramsSurface(self.clone())
    }
}

// ── REST ───────────────────────────────────────────────────────────────────────────────────────

/// The core HTTP surface of the programs (spec 023 §4: served by the core, so outside the
/// `/v1/<plugin id>/…` rule).
#[derive(Clone, Debug)]
pub struct ProgramsSurface(Programs);

#[derive(Debug, Deserialize)]
struct ListQuery {
    subject: Option<String>,
    status: Option<String>,
    kind: Option<String>,
    limit: Option<i64>,
    /// `installation`: the programs of no workspace (staff).
    scope: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SignalBody {
    reason: Option<String>,
}

async fn list(
    State(p): State<Programs>,
    signed_in: SignedIn,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Vec<ProgramView>>> {
    let workspace = if q.scope.as_deref() == Some("installation") {
        None
    } else {
        Some(ever_one_tenancy::active_workspace(p.engine.pool(), &signed_in.principal).await?)
    };
    let filter = ListFilter {
        subject: q.subject,
        status: q.status,
        kind: q.kind,
        limit: q.limit,
    };
    Ok(Json(p.list(&signed_in.principal, workspace, filter).await?))
}

async fn show(
    State(p): State<Programs>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<Json<ProgramView>> {
    Ok(Json(p.get(&signed_in.principal, &id, None).await?))
}

async fn events(
    State(p): State<Programs>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<EventView>>> {
    Ok(Json(p.events(&signed_in.principal, &id, None).await?))
}

async fn signal(
    State(p): State<Programs>,
    signed_in: SignedIn,
    Path((id, name)): Path<(String, String)>,
    body: Option<Json<SignalBody>>,
) -> ApiResult<Json<ProgramView>> {
    let reason = body.and_then(|Json(b)| b.reason);
    Ok(Json(
        p.signal(&signed_in.principal, &id, &name, reason.as_deref(), None)
            .await?,
    ))
}

impl HttpSurface for ProgramsSurface {
    fn plugin(&self) -> PluginId {
        SURFACE_ID
    }

    fn router(&self) -> Router {
        Router::new()
            .route("/", get(list))
            .route("/{id}", get(show))
            .route("/{id}/events", get(events))
            .route("/{id}/signal/{name}", post(signal))
            .with_state(self.0.clone())
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "programs:",
            access: TopicAccess::Workspace { permission: READ },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        crate::EVENT_FIELDS
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        Some(openapi())
    }
}

/// The routes' `OpenAPI` fragment.
#[must_use]
pub fn openapi() -> utoipa::openapi::OpenApi {
    use utoipa::openapi::path::{
        HttpMethod, OperationBuilder, ParameterBuilder, ParameterIn, PathItem,
    };
    use utoipa::openapi::{OpenApiBuilder, PathsBuilder, Required, ResponseBuilder};

    let param = |name: &str, place: ParameterIn, required: bool, about: &str| {
        ParameterBuilder::new()
            .name(name)
            .parameter_in(place)
            .required(if required {
                Required::True
            } else {
                Required::False
            })
            .description(Some(about))
            .build()
    };
    let op = |summary: &str, ok: &str| {
        OperationBuilder::new()
            .tag("programs")
            .summary(Some(summary))
            .response("200", ResponseBuilder::new().description(ok).build())
            .response(
                "404",
                ResponseBuilder::new()
                    .description("No such program, or not the caller's to see")
                    .build(),
            )
    };
    let id = || param("id", ParameterIn::Path, true, "The program (`prg_…`)");
    let paths = PathsBuilder::new()
        .path(
            "/v1/programs",
            PathItem::new(
                HttpMethod::Get,
                op(
                    "The active workspace's programs, newest first (`scope=installation`: staff)",
                    "The programs, without their state",
                )
                .parameter(param(
                    "subject",
                    ParameterIn::Query,
                    false,
                    "What they act on",
                ))
                .parameter(param(
                    "status",
                    ParameterIn::Query,
                    false,
                    "`active`, or one status",
                ))
                .parameter(param("kind", ParameterIn::Query, false, "One kind"))
                .parameter(param(
                    "limit",
                    ParameterIn::Query,
                    false,
                    "At most 200 (50)",
                ))
                .parameter(param(
                    "scope",
                    ParameterIn::Query,
                    false,
                    "`installation`: the programs of no workspace (staff)",
                )),
            ),
        )
        .path(
            "/v1/programs/{id}",
            PathItem::new(
                HttpMethod::Get,
                op("One program", "The program, without its state").parameter(id()),
            ),
        )
        .path(
            "/v1/programs/{id}/events",
            PathItem::new(
                HttpMethod::Get,
                op("A program's timeline", "Its steps, oldest first").parameter(id()),
            ),
        )
        .path(
            "/v1/programs/{id}/signal/{name}",
            PathItem::new(
                HttpMethod::Post,
                op(
                    "Signals a program (`cancel`, `wake`, …) with an optional `{\"reason\"}`",
                    "The program after the signal; it acts at its next step boundary",
                )
                .parameter(id())
                .parameter(param("name", ParameterIn::Path, true, "The signal"))
                .response(
                    "403",
                    ResponseBuilder::new()
                        .description("Without the permission the program's definition names")
                        .build(),
                ),
            ),
        )
        .build();
    OpenApiBuilder::new().paths(paths).build()
}

// ── actions ────────────────────────────────────────────────────────────────────────────────────

fn str_field<'a>(input: &'a Value, field: &str) -> Option<&'a str> {
    input
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, OneError> {
    serde_json::to_value(value).map_err(|e| OneError::internal(e.to_string()))
}

struct ListAction(Programs);
struct GetAction(Programs);
struct EventsAction(Programs);
struct SignalAction(Programs);
struct CancelAction(Programs);

fn id_schema() -> Value {
    json!({
        "type": "object",
        "required": ["id"],
        "properties": { "id": { "type": "string", "description": "The program (prg_…)" } },
        "additionalProperties": false
    })
}

#[async_trait]
impl Action for ListAction {
    fn name(&self) -> &'static str {
        "programs.list"
    }
    fn description(&self) -> &'static str {
        "Lists the workspace's long-running operations (programs), newest first, optionally for one subject."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "subject": { "type": "string" },
                "status": { "type": "string", "description": "active, or one status" },
                "kind": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
            },
            "additionalProperties": false
        })
    }
    fn permission(&self) -> &'static str {
        READ
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let filter = ListFilter {
            subject: str_field(&input, "subject").map(str::to_owned),
            status: str_field(&input, "status").map(str::to_owned),
            kind: str_field(&input, "kind").map(str::to_owned),
            limit: input.get("limit").and_then(Value::as_i64),
        };
        to_value(
            &self
                .0
                .list(&cx.principal, Some(cx.workspace), filter)
                .await?,
        )
    }
}

#[async_trait]
impl Action for GetAction {
    fn name(&self) -> &'static str {
        "programs.get"
    }
    fn description(&self) -> &'static str {
        "Shows one long-running operation (program): where it is, why it waits, its last error."
    }
    fn input_schema(&self) -> Value {
        id_schema()
    }
    fn permission(&self) -> &'static str {
        READ
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let id = str_field(&input, "id").ok_or_else(|| OneError::invalid("`id` is required"))?;
        to_value(&self.0.get(&cx.principal, id, Some(cx.workspace)).await?)
    }
}

#[async_trait]
impl Action for EventsAction {
    fn name(&self) -> &'static str {
        "programs.events"
    }
    fn description(&self) -> &'static str {
        "Shows a program's timeline: each step, its attempts and its errors."
    }
    fn input_schema(&self) -> Value {
        id_schema()
    }
    fn permission(&self) -> &'static str {
        READ
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let id = str_field(&input, "id").ok_or_else(|| OneError::invalid("`id` is required"))?;
        to_value(&self.0.events(&cx.principal, id, Some(cx.workspace)).await?)
    }
}

#[async_trait]
impl Action for SignalAction {
    fn name(&self) -> &'static str {
        "programs.signal"
    }
    fn description(&self) -> &'static str {
        "Sends a signal (cancel, wake, …) to a long-running operation; it acts at its next step."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["id", "name"],
            "properties": {
                "id": { "type": "string" },
                "name": { "type": "string", "description": "The signal the program accepts" },
                "reason": { "type": "string", "maxLength": 500 }
            },
            "additionalProperties": false
        })
    }
    fn permission(&self) -> &'static str {
        READ
    }
    fn destructive(&self) -> bool {
        true
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let id = str_field(&input, "id").ok_or_else(|| OneError::invalid("`id` is required"))?;
        let name =
            str_field(&input, "name").ok_or_else(|| OneError::invalid("`name` is required"))?;
        let reason = str_field(&input, "reason");
        to_value(
            &self
                .0
                .signal(&cx.principal, id, name, reason, Some(cx.workspace))
                .await?,
        )
    }
}

#[async_trait]
impl Action for CancelAction {
    fn name(&self) -> &'static str {
        "programs.cancel"
    }
    fn description(&self) -> &'static str {
        "Cancels a long-running operation: it stops at its next step and undoes what it must."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["id"],
            "properties": {
                "id": { "type": "string" },
                "reason": { "type": "string", "maxLength": 500 }
            },
            "additionalProperties": false
        })
    }
    fn permission(&self) -> &'static str {
        READ
    }
    fn destructive(&self) -> bool {
        true
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let id = str_field(&input, "id").ok_or_else(|| OneError::invalid("`id` is required"))?;
        let reason = str_field(&input, "reason");
        to_value(
            &self
                .0
                .signal(&cx.principal, id, CANCEL, reason, Some(cx.workspace))
                .await?,
        )
    }
}
