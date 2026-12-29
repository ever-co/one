//! `mcp` — the platform as a Model Context Protocol server (plan phase 7: "every action reachable
//! via UI, assistant, API, MCP and CLI").
//!
//! Streamable HTTP at `POST /mcp` (and `/v1/mcp/`), JSON responses, stateless (no session id).
//! A client authenticates with an API key (`Authorization: Bearer …`) or a browser session; it
//! acts in that principal's workspace with exactly that principal's permissions:
//!
//! - `tools/list` is the action registry filtered by the principal's permissions (and the key's
//!   scopes). Dots in action names become `__` (`teams.invite` → `teams__invite`), because some
//!   clients accept only `[A-Za-z0-9_-]`. `destructiveHint` / `readOnlyHint` carry the action's
//!   nature, so the client asks its person before a destructive call.
//! - `tools/call` runs through the same `invoke` as `/v1/actions` (permission checked in the
//!   workspace) and is audited as `mcp.tool_called`. A refusal is a tool result with
//!   `isError: true`, never a protocol error, so the model can read why.
//!
//! Remote clients that cannot hold an API key sign in with OAuth 2.1 ([`oauth`]): an
//! unauthenticated call answers 401 with `WWW-Authenticate` pointing at the resource metadata.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod oauth;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::State;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use ever_one_core::{OneError, Principal};
use ever_one_db::PgPool;
use ever_one_http_api::{ApiError, CurrentPrincipal, HttpSurface, PublicUrl, SignedIn};
use ever_one_plugin_api::{
    Action, ActionContext, ActionRegistry, Capability, Migration, MigrationSet, Plugin,
    PluginContext, PluginId, PluginManifest, PluginResult, Registrar, Registration, invoke,
};
use ever_one_tenancy::TenancyAuthorizer;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("mcp"),
    name: "MCP server",
    version: "0.1.0",
    description: "The platform's actions as Model Context Protocol tools (Streamable HTTP).",
    capabilities: &[
        Capability::PluginRoute,
        Capability::DbReadCore,
        Capability::DbOwnSchema,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// Protocol versions this server speaks, newest first.
const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_025_600_000,
        name: "oauth",
        sql: include_str!("../migrations/20261025600000_oauth.sql"),
    },
    Migration {
        version: 20_261_026_000_000,
        name: "oauth_hardening",
        sql: include_str!("../migrations/20261026000000_oauth_hardening.sql"),
    },
    Migration {
        version: 20_261_029_000_000,
        name: "grant_method",
        sql: include_str!("../migrations/20261029000000_grant_method.sql"),
    },
    Migration {
        version: 20_261_030_000_000,
        name: "code_session",
        sql: include_str!("../migrations/20261030000000_code_session.sql"),
    },
];

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    actions: ActionRegistry,
    /// The public origin (no trailing slash), for OAuth metadata and redirects.
    public: String,
    registrations: oauth::Registrations,
}

/// `teams.invite` → `teams__invite`.
#[must_use]
pub fn tool_name(action: &str) -> String {
    action.replace('.', "__")
}

/// `teams__invite` → `teams.invite`.
#[must_use]
pub fn action_name(tool: &str) -> String {
    tool.replace("__", ".")
}

fn tool(action: &dyn Action) -> Value {
    json!({
        "name": tool_name(action.name()),
        "title": action.name(),
        "description": action.description(),
        "inputSchema": action.input_schema(),
        "annotations": {
            "destructiveHint": action.destructive(),
            "readOnlyHint": action.read_only(),
        },
    })
}

fn rpc_result(id: &Value, result: Value) -> Value {
    let mut out = json!({ "jsonrpc": "2.0", "id": id });
    out["result"] = result;
    out
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The tools this principal may call in its workspace.
async fn permitted(
    deps: &Deps,
    principal: &Principal,
    account: ever_one_core::AccountId,
) -> Result<Vec<Arc<dyn Action>>, OneError> {
    let workspace = ever_one_tenancy::active_workspace(&deps.pool, principal).await?;
    // Spec 044 / H23: what the person holds anywhere; each call is checked on its object.
    let granted = deps
        .tenancy
        .held_anywhere(workspace, account)
        .await?
        .unwrap_or_default();
    let scopes = match principal {
        Principal::ApiKey { key, .. } => {
            let mut conn = deps.pool.acquire().await.map_err(|e| OneError::Upstream {
                service: "postgres".into(),
                message: e.to_string(),
            })?;
            let scopes = ever_one_auth::api_keys::scopes(&mut conn, key)
                .await
                .map_err(OneError::from)?;
            (!scopes.is_empty()).then_some(scopes)
        }
        _ => None,
    };
    let cx = ActionContext {
        principal: principal.clone(),
        workspace,
    };
    let mut actions = deps
        .actions
        .discover(&deps.tenancy, &cx, &granted, scopes.as_deref())
        .await?;
    actions.retain(|a| a.allows_mcp(principal));
    Ok(actions)
}

async fn call(deps: &Deps, signed_in: &SignedIn, params: &Value) -> Value {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = params
        .get("arguments")
        .cloned()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let action = action_name(name);
    let outcome = async {
        let workspace =
            ever_one_tenancy::active_workspace(&deps.pool, &signed_in.principal).await?;
        let cx = ActionContext {
            principal: signed_in.principal.clone(),
            workspace,
        };
        // Recorded before the call, which is refused when it cannot be (fail closed): every tool
        // call an agent makes is in the audit log, whatever happens next (security walkthrough
        // T6). What the action changed is audited by the action itself, in its own transaction.
        audit(deps, &cx, "mcp.tool_called", &action, json!({}))
            .await
            .map_err(|_| OneError::internal("the call could not be recorded; nothing was done"))?;
        let out = if deps
            .actions
            .get(&action)
            .is_some_and(|a| !a.allows_mcp(&cx.principal))
        {
            Err(OneError::forbidden("this action is unavailable over MCP"))
        } else {
            invoke(&deps.actions, &deps.tenancy, &cx, &action, arguments).await
        };
        if let Err(error) = &out {
            let kind = match error {
                OneError::NotFound(_) => "not-found",
                OneError::Invalid(_) => "invalid",
                OneError::Forbidden(_) => "forbidden",
                OneError::Money(_) => "payment-required",
                OneError::Conflict(_) => "conflict",
                OneError::TooMany(_) => "too-many",
                OneError::Upstream { .. } => "upstream",
                OneError::NotConfigured(_) => "not-configured",
                OneError::Internal(_) => "internal",
                _ => "error",
            };
            let _ = audit(
                deps,
                &cx,
                "mcp.tool_failed",
                &action,
                json!({ "error": kind }),
            )
            .await;
        }
        out
    }
    .await;
    match outcome {
        Ok(value) => json!({
            "content": [{ "type": "text", "text": value.to_string() }],
            "structuredContent": if value.is_object() { value } else { json!({ "result": value }) },
            "isError": false,
        }),
        // The API's wording: upstream and internal details are never echoed (logged instead).
        Err(error) => json!({
            "content": [{ "type": "text", "text": ApiError::from(error).detail }],
            "isError": true,
        }),
    }
}

async fn audit(
    deps: &Deps,
    cx: &ActionContext,
    event: &str,
    action: &str,
    data: Value,
) -> Result<(), OneError> {
    let mut tx = deps
        .pool
        .begin()
        .await
        .map_err(|e| OneError::internal(e.to_string()))?;
    let entry = ever_one_audit::Entry::new(&cx.principal, event)
        .in_workspace(cx.workspace)
        .target(format!("action:{action}"))
        .data(data);
    ever_one_audit::record(&mut tx, &entry)
        .await
        .map_err(OneError::from)?;
    tx.commit()
        .await
        .map_err(|e| OneError::internal(e.to_string()))
}

async fn handle(deps: &Deps, signed_in: &SignedIn, message: &Value) -> Option<Value> {
    let id = message.get("id").cloned();
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // Notifications (no id) get no answer.
    let id = id?;
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let asked = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let version = VERSIONS
                .iter()
                .find(|v| **v == asked)
                .copied()
                .unwrap_or(VERSIONS[0]);
            rpc_result(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "ever-one", "title": "Ever One",
                                    "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "Tools are this account's Ever One actions in its active \
                        workspace, limited to what its role (and API key scopes) allow. Ask the \
                        person before calling a tool marked destructive.",
                }),
            )
        }
        "ping" => rpc_result(&id, json!({})),
        "tools/list" => match permitted(deps, &signed_in.principal, signed_in.account).await {
            Ok(actions) => rpc_result(
                &id,
                json!({ "tools": actions.iter().map(|a| tool(a.as_ref())).collect::<Vec<_>>() }),
            ),
            Err(e) => rpc_error(&id, -32603, &ApiError::from(e).detail),
        },
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if deps.actions.get(&action_name(name)).is_none() {
                rpc_error(&id, -32602, &format!("unknown tool `{name}`"))
            } else {
                rpc_result(&id, call(deps, signed_in, &params).await)
            }
        }
        "resources/list" => rpc_result(&id, json!({ "resources": [] })),
        "prompts/list" => rpc_result(&id, json!({ "prompts": [] })),
        _ => rpc_error(&id, -32601, &format!("method `{method}` not found")),
    })
}

async fn endpoint(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Response {
    // No credentials: the 401 tells an MCP client where to sign in (OAuth discovery).
    let Some(account) = principal.account() else {
        let mut response = (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "sign in: an API key, a browser session or OAuth" })),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&oauth::challenge(&deps.public)) {
            response
                .headers_mut()
                .insert(axum::http::header::WWW_AUTHENTICATE, v);
        }
        return response;
    };
    let signed_in = SignedIn { principal, account };
    // A JSON-RPC batch (2025-03-26) or a single message.
    if let Some(batch) = body.as_array() {
        let mut answers = Vec::new();
        for (i, message) in batch.iter().enumerate() {
            if i >= 50 {
                // Over the batch limit: answered, never silently dropped.
                if let Some(id) = message.get("id") {
                    answers.push(rpc_error(id, -32600, "a batch holds at most 50 messages"));
                }
                continue;
            }
            if let Some(a) = handle(&deps, &signed_in, message).await {
                answers.push(a);
            }
        }
        return if answers.is_empty() {
            StatusCode::ACCEPTED.into_response()
        } else {
            Json(Value::Array(answers)).into_response()
        };
    }
    match handle(&deps, &signed_in, &body).await {
        Some(answer) => Json(answer).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// No server-initiated stream: `GET` is refused, as the spec allows.
async fn no_stream() -> StatusCode {
    StatusCode::METHOD_NOT_ALLOWED
}

/// The plugin.
#[derive(Default)]
pub struct McpPlugin {
    deps: OnceLock<Deps>,
}

impl McpPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for McpPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// MCP OAuth issues, checks and revokes API keys (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::ApiKeys]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_mcp",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            actions: r.require::<ActionRegistry>(MANIFEST.id)?,
            public: r
                .get::<PublicUrl>()
                .map_or_else(String::new, |u| u.0.trim_end_matches('/').to_owned()),
            registrations: oauth::Registrations::default(),
        });
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for McpPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", post(endpoint).get(no_stream))
            .with_state(deps.clone())
            .merge(oauth::api_routes(deps))
    }

    fn root_router(&self) -> Option<Router> {
        let deps = self.deps.get().cloned()?;
        Some(
            Router::new()
                .route("/mcp", post(endpoint).get(no_stream))
                .with_state(deps.clone())
                .merge(oauth::root_routes(deps)),
        )
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use ever_one_core::OneError;
    use ever_one_plugin_api::{Action, ActionContext};
    use serde_json::{Value, json};

    /// An action that keeps the default `read_only`.
    struct Plain(&'static str, bool);

    /// An action that says it only reads, whatever its permission.
    struct Declared(&'static str);

    #[async_trait]
    impl Action for Plain {
        fn name(&self) -> &'static str {
            "things.look"
        }
        fn description(&self) -> &'static str {
            "Look."
        }
        fn input_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn permission(&self) -> &'static str {
            self.0
        }
        fn destructive(&self) -> bool {
            self.1
        }
        async fn run(&self, _cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
            Ok(Value::Null)
        }
    }

    #[async_trait]
    impl Action for Declared {
        fn name(&self) -> &'static str {
            "things.plan"
        }
        fn description(&self) -> &'static str {
            "Plan."
        }
        fn input_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn permission(&self) -> &'static str {
            self.0
        }
        fn read_only(&self) -> bool {
            true
        }
        async fn run(&self, _cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
            Ok(Value::Null)
        }
    }

    #[test]
    fn a_tool_carries_the_actions_own_read_only_and_destructive_declarations() {
        let hints = |a: &dyn Action| super::tool(a)["annotations"].clone();
        assert_eq!(
            hints(&Plain("things:read", false)),
            json!({ "destructiveHint": false, "readOnlyHint": true })
        );
        // A stronger permission is not read-only by default (the control)…
        assert_eq!(hints(&Plain("things:adopt", false))["readOnlyHint"], false);
        // …unless the action says it only reads.
        assert_eq!(hints(&Declared("things:adopt"))["readOnlyHint"], true);
        assert_eq!(
            hints(&Plain("things:adopt", true)),
            json!({ "destructiveHint": true, "readOnlyHint": false })
        );
        assert_eq!(super::tool(&Plain("x:read", false))["name"], "things__look");
        // An action that may stop something is never read-only, even when a read permission
        // lets it run (a verb on an adopted item checks the stronger one itself).
        assert_eq!(
            hints(&Plain("things:read", true)),
            json!({ "destructiveHint": true, "readOnlyHint": false })
        );
    }

    #[test]
    fn tool_names_round_trip() {
        assert_eq!(super::tool_name("teams.invite"), "teams__invite");
        assert_eq!(super::action_name("teams__invite"), "teams.invite");
        assert_eq!(
            super::action_name(&super::tool_name("projects.secrets.set")),
            "projects.secrets.set"
        );
    }
}
