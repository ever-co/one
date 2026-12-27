//! `projects` — the workspace registry and its projects: `/v1/projects/*` (rules R1–R9,
//! R40–R45, R50–R57, R70, R100, R130).
//!
//! **Git is canonical** (R9). Each team's `ever-workspace` repo holds `ever.yml`, `team.yml` and
//! one `projects/<name>.yml` pointer per project, in exactly the format Ever Zero's local `0 ui`
//! reads (R1, R40 — `ever-one-registry`). Postgres mirrors the addresses so pages are fast and
//! live; the mirror never overrides Git. Writes to Git happen **as the person** through the `vcs`
//! contract (R56), read-merge (R8), and never overwrite a concurrent change (R43).
//!
//! Projects resolve by slug inside the active workspace only (R70): outside it, not found.
//! Typed refusals use stable prefixes the UI keys on: `github-not-connected`, `name-collision`,
//! `repo-already-connected`, `repo-not-found`, `branch-not-found`, `registry-conflict`,
//! `registry-not-connected`, `host-unsupported`, `repo-unchanged`.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod actions;
mod config_io;
mod defaults;
mod ops;
mod pointers;
mod registry_io;
mod registry_pull;
mod request_keys;
mod store;
mod watch;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_db::PgPool;
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, TopicAccess, TopicRule,
};
use ever_one_plugin_api::{
    Action, Capability, EventConsumer, JobHandler, Migration, MigrationSet, Plugin, PluginContext,
    PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use ever_one_vcs_api::{RepoRef, VcsProviders};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use store::{Event, Project, Registry, Watch};
pub use watch::RERENDER_EVENT;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("projects"),
    name: "Projects",
    version: "0.1.0",
    description: "The ever-workspace registry, projects and their data-repo watch.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::Page,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::VcsWrite,
        Capability::AssistantTool,
    ],
    permissions: &[
        "projects:read",
        "projects:create",
        "projects:write",
        "projects:delete",
        "projects:manage",
    ],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_020_150_000,
        name: "projects",
        sql: include_str!("../migrations/20261020150000_projects.sql"),
    },
    Migration {
        version: 20_261_020_150_100,
        name: "repo_per_workspace",
        sql: include_str!("../migrations/20261020150100_repo_per_workspace.sql"),
    },
    Migration {
        version: 20_261_025_700_000,
        name: "tombstones",
        sql: include_str!("../migrations/20261025700000_tombstones.sql"),
    },
    Migration {
        version: 20_261_025_800_000,
        name: "access_checked",
        sql: include_str!("../migrations/20261025800000_access_checked.sql"),
    },
    Migration {
        version: 20_261_026_100_000,
        name: "access_lost",
        sql: include_str!("../migrations/20261026100000_access_lost.sql"),
    },
    Migration {
        version: 20_261_026_200_000,
        name: "workspace_defaults",
        sql: include_str!("../migrations/20261026200000_workspace_defaults.sql"),
    },
    Migration {
        version: 20_261_027_100_000,
        name: "pointer_checked",
        sql: include_str!("../migrations/20261027100000_pointer_checked.sql"),
    },
    Migration {
        version: 20_261_027_100_100,
        name: "pointer_lost",
        sql: include_str!("../migrations/20261027100100_pointer_lost.sql"),
    },
    Migration {
        version: 20_261_107_120_000,
        name: "project_kind",
        sql: include_str!("../migrations/20261107120000_project_kind.sql"),
    },
    Migration {
        version: 20_261_113_110_000,
        name: "project_labels",
        sql: include_str!("../migrations/20261113110000_project_labels.sql"),
    },
    Migration {
        version: 20_261_113_210_000,
        name: "request_keys",
        sql: include_str!("../migrations/20261113210000_request_keys.sql"),
    },
    Migration {
        version: 20_261_114_120_000,
        name: "request_key_caller",
        sql: include_str!("../migrations/20261114120000_request_key_caller.sql"),
    },
    Migration {
        version: 20_261_114_150_000,
        name: "request_key_per_caller",
        sql: include_str!("../migrations/20261114150000_request_key_per_caller.sql"),
    },
];

#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) vcs: VcsProviders,
    /// Who keeps things in projects (the `resources` plugin): asked before a project is deleted
    /// (spec 022 / H01, Q-H01-9). Required: a root without the registry fails
    /// at boot instead of deleting projects whatever they hold.
    pub(crate) holders: ever_one_project_registry_api::ProjectHolders,
}

/// The plugin.
#[derive(Default)]
pub struct ProjectsPlugin {
    deps: OnceLock<Deps>,
}

impl ProjectsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for ProjectsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Member lists for project defaults and the registry (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Directory]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_projects",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let pool = r.require::<PgPool>(MANIFEST.id)?;
        let deps = Deps {
            pool,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            vcs: r.require::<VcsProviders>(MANIFEST.id)?,
            holders: r.require::<ever_one_project_registry_api::ProjectHolders>(MANIFEST.id)?,
        };
        if let Some(directory) = r.get::<ever_one_project_registry_api::ProjectDirectory>() {
            directory
                .install(Arc::new(Directory(deps.clone())))
                .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/")?,
            registrar.page("/projects/new")?,
            registrar.page("/projects/:slug")?,
            registrar.page("/settings/registry")?,
            registrar.topic("projects:")?,
        ])
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| vec![watch::handlers(d).0])
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![watch::handlers(d).1, pointers::handler(d)])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![watch::schedule(), pointers::schedule()]
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }
}

impl HttpSurface for ProjectsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(list).post(create))
            .route("/import", post(import))
            .route("/hosts", get(hosts))
            .route("/hosts/{host}/owners", get(host_owners))
            .route("/hosts/{host}/repos", get(host_repos))
            .route(
                "/registry",
                get(registry)
                    .post(connect_registry)
                    .delete(disconnect_registry),
            )
            .route("/registry/sync", post(sync_registry))
            .route("/defaults", get(get_defaults).put(set_defaults))
            .route("/{slug}", get(show).patch(update).delete(remove))
            .route("/{slug}/labels", axum::routing::put(set_labels))
            .route("/{slug}/repoint", post(repoint))
            .route("/{slug}/disconnect", post(disconnect))
            .route("/{slug}/reconnect", post(reconnect))
            .route("/{slug}/check", post(check))
            .route("/{slug}/events", get(events))
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "projects:",
            access: TopicAccess::Workspace {
                permission: "projects:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("project.created", &["id", "slug"]),
            ("project.updated", &["id", "slug"]),
            ("project.deleted", &["id", "slug"]),
            ("registry.updated", &[]),
            (watch::RERENDER_EVENT, &["project_id", "sha", "class"]),
            // Published by whichever renderer applies the decision (renderer-zero).
            (
                "project.rerendered",
                &[
                    "project_id",
                    "slug",
                    "sha",
                    "action",
                    "outcome",
                    "deployment_id",
                    "count",
                ],
            ),
        ]
    }
}

// ── HTTP ────────────────────────────────────────────────────────────────────

async fn actor(
    deps: &Deps,
    principal: &ever_one_core::Principal,
    permission: &str,
) -> ApiResult<ops::Actor> {
    let access = Access::require(&deps.pool, &deps.tenancy, principal, permission).await?;
    Ok(ops::Actor {
        principal: access.principal,
        account: access.account,
        workspace: access.workspace,
    })
}

#[derive(Serialize)]
struct ListView {
    projects: Vec<Project>,
    registry: Option<Value>,
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<ListView>> {
    let a = actor(&deps, &p, "projects:read").await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(store::pg(e)))?;
    Ok(Json(ListView {
        projects: store::list(&mut conn, a.workspace).await?,
        registry: store::registry(&mut conn, a.workspace)
            .await?
            .as_ref()
            .map(registry_io::describe),
    }))
}

async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<ops::Create>,
) -> ApiResult<(StatusCode, Json<Project>)> {
    let a = actor(&deps, &p, "projects:create").await?;
    Ok((
        StatusCode::CREATED,
        Json(ops::create(&deps, &a, body).await?),
    ))
}

async fn import(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<ops::Import>,
) -> ApiResult<(StatusCode, Json<Project>)> {
    let a = actor(&deps, &p, "projects:create").await?;
    Ok((
        StatusCode::CREATED,
        Json(ops::import(&deps, &a, body).await?),
    ))
}

#[derive(Serialize)]
struct Host {
    id: String,
    label: String,
    connected: bool,
    /// A grant exists but no longer works (the host refused its refresh, or it was revoked
    /// there): the person must connect again (R20).
    reconnect: bool,
    login: Option<String>,
    connect_url: Option<String>,
    install_url: Option<String>,
}

async fn hosts(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Host>>> {
    let a = actor(&deps, &p, "projects:read").await?;
    let mut out = Vec::new();
    for (id, label) in deps.vcs.list() {
        let Some(host) = deps.vcs.get(&id) else {
            continue;
        };
        let (token, refused) = match host.user_token(a.account).await {
            Ok(token) => (token, false),
            Err(OneError::Forbidden(_)) => (None, true),
            Err(_) => (None, false),
        };
        let who = match &token {
            Some(t) => Some(host.whoami(t).await),
            None => None,
        };
        let stale = matches!(
            who,
            Some(Err(OneError::Forbidden(_) | OneError::NotFound(_)))
        );
        let login = who.and_then(Result::ok).map(|w| w.login);
        out.push(Host {
            connect_url: (id != "fake").then(|| format!("/v1/vcs-{id}/connect")),
            install_url: host.install_url(),
            connected: token.is_some() && !stale,
            reconnect: refused || stale,
            login,
            id,
            label,
        });
    }
    Ok(Json(out))
}

/// Listing the person's own owners and repositories reads their whole Git account: their full
/// browser session only, never a key or a team's single sign-on session (as `vcs-github` does,
/// spec 011 T-b).
fn own_listing(p: &ever_one_core::Principal) -> ApiResult<()> {
    match p {
        ever_one_core::Principal::Account { .. } => Ok(()),
        ever_one_core::Principal::WorkspaceSession { .. } => Err(ApiError::forbidden(
            "listing your own repositories needs your full sign-in, not your team's single sign-on",
        )),
        _ => Err(ApiError::forbidden(
            "listing a person's own repositories needs their browser session",
        )),
    }
}

async fn host_owners(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(host): Path<String>,
) -> ApiResult<Json<Vec<ever_one_vcs_api::Owner>>> {
    own_listing(&p)?;
    let a = actor(&deps, &p, "projects:read").await?;
    let (provider, token) = registry_io::token_for(&deps, &host, a.account).await?;
    Ok(Json(provider.owners(&token).await?))
}

#[derive(Deserialize)]
struct ReposQuery {
    owner: String,
}

async fn host_repos(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(host): Path<String>,
    Query(q): Query<ReposQuery>,
) -> ApiResult<Json<Vec<ever_one_vcs_api::RepoSummary>>> {
    own_listing(&p)?;
    let a = actor(&deps, &p, "projects:read").await?;
    let (provider, token) = registry_io::token_for(&deps, &host, a.account).await?;
    Ok(Json(provider.repos(&token, &q.owner).await?))
}

#[derive(Serialize)]
struct Detail {
    #[serde(flatten)]
    project: Project,
    watch: Option<Watch>,
    html_url: String,
    /// The render kit and deploy target in force, each with its source (R45: project →
    /// workspace → built-in).
    effective: Value,
}

/// `GET /v1/projects/defaults`: the team's defaults and the built-ins they fall back to (R45).
async fn get_defaults(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "projects:read").await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(store::pg(e)))?;
    let d = defaults::get(&mut conn, a.workspace).await?;
    Ok(Json(json!({
        "defaults": d,
        "builtIn": {
            "renderer": defaults::BUILT_IN_RENDERER,
            "deployTarget": defaults::BUILT_IN_DEPLOY_TARGET,
            "visibility": defaults::BUILT_IN_VISIBILITY,
        },
    })))
}

/// `PUT /v1/projects/defaults`: admin-gated (R45), written to the registry's `ever.yml`.
async fn set_defaults(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<defaults::Defaults>,
) -> ApiResult<Json<defaults::Defaults>> {
    let a = actor(&deps, &p, "projects:manage").await?;
    Ok(Json(defaults::set(&deps, &a, body).await?))
}

async fn show(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(slug): Path<String>,
) -> ApiResult<Json<Detail>> {
    let a = actor(&deps, &p, "projects:read").await?;
    // Reading never changes the project: whether the repo is reachable is decided by someone who
    // may write (`POST /{slug}/check`), never by whoever happens to look.
    let project = ops::get(&deps, a.workspace, &slug).await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(store::pg(e)))?;
    let watch = store::watch_of(&mut conn, &project.id).await?;
    let team_defaults = defaults::get(&mut conn, a.workspace).await?;
    let effective = defaults::effective(&project, &team_defaults);
    let html_url = match project.provider.as_str() {
        "github" => format!("https://github.com/{}/{}", project.owner, project.repo),
        _ => format!("{}:{}/{}", project.provider, project.owner, project.repo),
    };
    Ok(Json(Detail {
        project,
        watch,
        html_url,
        effective,
    }))
}

async fn update(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(slug): Path<String>,
    Json(body): Json<ops::Update>,
) -> ApiResult<Json<Project>> {
    let a = actor(&deps, &p, "projects:write").await?;
    Ok(Json(ops::update(&deps, &a, &slug, body).await?))
}

/// `PUT /v1/projects/{slug}/labels` with `{ "labels": { … } }`: the action `projects.labels.set`.
async fn set_labels(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(slug): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Project>> {
    let a = actor(&deps, &p, "projects:write").await?;
    let labels = body.get("labels").cloned().unwrap_or(Value::Null);
    Ok(Json(ops::set_labels(&deps, &a, &slug, &labels).await?))
}

#[derive(Deserialize)]
struct Confirm {
    confirm: Option<String>,
}

async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(slug): Path<String>,
    Query(q): Query<Confirm>,
) -> ApiResult<StatusCode> {
    let a = actor(&deps, &p, "projects:delete").await?;
    ops::delete(&deps, &a, &slug, q.confirm.as_deref().unwrap_or_default()).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn repoint(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(slug): Path<String>,
    Json(body): Json<ops::Repoint>,
) -> ApiResult<Json<Project>> {
    let a = actor(&deps, &p, "projects:manage").await?;
    Ok(Json(ops::repoint(&deps, &a, &slug, body).await?))
}

async fn disconnect(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(slug): Path<String>,
) -> ApiResult<Json<Project>> {
    let a = actor(&deps, &p, "projects:manage").await?;
    Ok(Json(ops::set_archived(&deps, &a, &slug, true).await?))
}

async fn reconnect(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(slug): Path<String>,
) -> ApiResult<Json<Project>> {
    let a = actor(&deps, &p, "projects:manage").await?;
    Ok(Json(ops::set_archived(&deps, &a, &slug, false).await?))
}

/// R42: re-checks whether the repository is reachable with the caller's own access, and marks the
/// project `dangling` or `active` accordingly.
async fn check(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(slug): Path<String>,
) -> ApiResult<Json<Project>> {
    let a = actor(&deps, &p, "projects:write").await?;
    let project = ops::get(&deps, a.workspace, &slug).await?;
    Ok(Json(ops::check_pointer(&deps, &a, project).await?))
}

async fn events(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(slug): Path<String>,
) -> ApiResult<Json<Vec<Event>>> {
    let a = actor(&deps, &p, "projects:read").await?;
    let project = ops::get(&deps, a.workspace, &slug).await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(store::pg(e)))?;
    Ok(Json(store::events(&mut conn, &project.id).await?))
}

async fn registry(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "projects:read").await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(store::pg(e)))?;
    Ok(Json(
        match store::registry(&mut conn, a.workspace).await? {
            Some(r) => json!({ "connected": true, "registry": registry_io::describe(&r) }),
            None => json!({ "connected": false }),
        },
    ))
}

async fn connect_registry(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<ops::ConnectRegistry>,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "projects:manage").await?;
    Ok(Json(ops::connect_registry(&deps, &a, body).await?))
}

async fn sync_registry(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "projects:manage").await?;
    let sha = ops::sync_registry(&deps, &a).await?;
    Ok(Json(json!({ "commit": sha })))
}

async fn disconnect_registry(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<StatusCode> {
    let a = actor(&deps, &p, "projects:manage").await?;
    ops::disconnect_registry(&deps, &a).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The `project-registry` contract, backed by this plugin's rows.
struct Directory(Deps);

fn project_ref(p: Project) -> Option<ever_one_project_registry_api::ProjectRef> {
    Some(ever_one_project_registry_api::ProjectRef {
        workspace: p.workspace_id.parse().ok()?,
        id: p.id,
        slug: p.slug,
        name: p.name,
        provider: p.provider,
        owner: p.owner,
        repo: p.repo,
        branch: p.branch,
        status: p.status,
        created_by: p.created_by.as_deref().and_then(|a| a.parse().ok()),
        kind: p.kind,
        labels: ever_one_resources_api::labels::from_json(&p.labels).unwrap_or_default(),
    })
}

#[async_trait]
impl ever_one_project_registry_api::Projects for Directory {
    async fn resolve(
        &self,
        workspace: ever_one_core::WorkspaceId,
        slug: &str,
    ) -> Result<Option<ever_one_project_registry_api::ProjectRef>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        Ok(store::by_slug(&mut conn, workspace, slug)
            .await?
            .and_then(project_ref))
    }

    async fn by_id(
        &self,
        id: &str,
    ) -> Result<Option<ever_one_project_registry_api::ProjectRef>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        Ok(store::by_id(&mut conn, id).await?.and_then(project_ref))
    }

    async fn list(
        &self,
        workspace: ever_one_core::WorkspaceId,
    ) -> Result<Vec<ever_one_project_registry_api::ProjectRef>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        Ok(store::list(&mut conn, workspace)
            .await?
            .into_iter()
            .filter_map(project_ref)
            .collect())
    }

    async fn page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ever_one_project_registry_api::ProjectRef>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        let limit = i64::try_from(limit.min(1_000)).unwrap_or(1_000);
        Ok(store::page(&mut conn, after, limit)
            .await?
            .into_iter()
            .filter_map(project_ref)
            .collect())
    }

    async fn ensure_app(
        &self,
        workspace: ever_one_core::WorkspaceId,
        name: &str,
        principal: &ever_one_core::Principal,
    ) -> Result<ever_one_project_registry_api::ProjectRef, OneError> {
        let account = principal
            .account()
            .ok_or_else(|| OneError::forbidden("sign in required"))?;
        // The caller checked the principal's permission; a project is still made only for a
        // member of the workspace.
        if self
            .0
            .tenancy
            .effective_permissions(principal, workspace)
            .await?
            .is_none()
        {
            return Err(OneError::forbidden(
                "not-a-member: who asks is not a member of this workspace",
            ));
        }
        let actor = ops::Actor {
            principal: principal.clone(),
            account,
            workspace,
        };
        project_ref(ops::ensure_app(&self.0, &actor, name).await?)
            .ok_or_else(|| OneError::internal("a project's workspace id"))
    }

    async fn read_config(
        &self,
        workspace: ever_one_core::WorkspaceId,
        project: Option<&ever_one_project_registry_api::ProjectRef>,
        file: ever_one_project_registry_api::ConfigFile,
        actor: ever_one_core::AccountId,
    ) -> Result<Option<Value>, OneError> {
        config_io::read(&self.0, workspace, project, file, actor).await
    }

    async fn patch_config(
        &self,
        workspace: ever_one_core::WorkspaceId,
        project: Option<&ever_one_project_registry_api::ProjectRef>,
        file: ever_one_project_registry_api::ConfigFile,
        actor: ever_one_core::AccountId,
        patch: &Value,
    ) -> Result<ever_one_project_registry_api::ConfigWrite, OneError> {
        config_io::patch(&self.0, workspace, project, file, actor, patch).await
    }
}

/// Resolves a project in a workspace for other surfaces (the `project-registry` seam, R70).
///
/// # Errors
/// [`OneError::NotFound`] when the slug is not a project of the workspace.
pub async fn resolve(
    pool: &PgPool,
    workspace: ever_one_core::WorkspaceId,
    slug: &str,
) -> Result<Project, OneError> {
    let mut conn = pool.acquire().await.map_err(store::pg)?;
    store::by_slug(&mut conn, workspace, slug)
        .await?
        .ok_or_else(|| OneError::not_found("project"))
}

/// The repo a project points at.
#[must_use]
pub fn repo_of(p: &Project) -> RepoRef {
    RepoRef {
        host: p.provider.clone(),
        owner: p.owner.clone(),
        repo: p.repo.clone(),
    }
}
