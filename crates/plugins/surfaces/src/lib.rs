//! `surfaces` — the framework's own dashboard views, rendered in Ever One (rules R71–R73, R101).
//!
//! - Views are fetched **server-side** from the project's running runtime
//!   (`/_ever/api/v1/{pages,view}`) with the runtime's UI token, which never reaches a browser
//!   (R73), plus the viewer's scope (`x-ever-project`, `x-ever-viewer`) for the framework's
//!   `AuthorizationPort` to narrow — the platform has already authorized the viewer for exactly
//!   this project (R70).
//! - The envelope's `apiVersion` must be `v1` and its `kitVersion` the pinned kit; every view is
//!   validated fail-closed against the full node union (see [`validate`]).
//! - Every answer is one of distinct states (R71): `ok`, `not-configured` (no runtime running),
//!   `not-found` (no such page), `refused` (the framework said no to this viewer) and
//!   `cannot-connect` (anything else: down, bad token, invalid view) — refused is never shown as
//!   cannot-connect, and our own token trouble is never blamed on the viewer.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

pub mod validate;

use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use ever_one_db::PgPool;
use ever_one_deploy_api::{RuntimeEndpoint, Runtimes, valid_environment};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal, HttpSurface};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_project_registry_api::{ProjectDirectory, ProjectRef};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("surfaces"),
    name: "Framework surfaces",
    version: "0.1.0",
    description: "The framework's own dashboard views, validated and rendered in Ever One.",
    capabilities: &[
        Capability::PluginRoute,
        Capability::Page,
        Capability::HttpOutbound,
    ],
    permissions: &["surfaces:read"],
    outbound_hosts: &["*"],
    env: &[],
    storage: &[],
};

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    projects: ProjectDirectory,
    runtimes: Runtimes,
    http: reqwest::Client,
}

/// The plugin.
#[derive(Default)]
pub struct SurfacesPlugin {
    deps: OnceLock<Deps>,
}

impl SurfacesPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn state(state: &str, reason: &str) -> Value {
    json!({ "state": state, "reason": reason })
}

/// Fetches one framework endpoint and unwraps its envelope; `Err` is the state to answer with.
async fn fetch(
    deps: &Deps,
    endpoint: &RuntimeEndpoint,
    project: &ProjectRef,
    viewer: &str,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Value, Value> {
    let response = deps
        .http
        .get(format!(
            "{}/_ever/api/v1/{path}",
            endpoint.base_url.trim_end_matches('/')
        ))
        .query(query)
        .query(&[("t", endpoint.ui_token.as_str())])
        .header("x-ever-project", project.slug.as_str())
        .header("x-ever-viewer", viewer)
        .send()
        .await
        .map_err(|_| state("cannot-connect", "the project's runtime did not answer"))?;
    let status = response.status().as_u16();
    // A token failure is ours, never the viewer's: it is a 401 HTML body, not an envelope.
    if status == 401 {
        return Err(state(
            "cannot-connect",
            "the platform could not authenticate to the runtime",
        ));
    }
    let envelope: Value = response
        .json()
        .await
        .map_err(|_| state("cannot-connect", "the runtime's answer is not an envelope"))?;
    if envelope.get("apiVersion").and_then(Value::as_str) != Some("v1") {
        return Err(state(
            "cannot-connect",
            "the runtime speaks another API version",
        ));
    }
    let kit = envelope
        .get("kitVersion")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !validate::kit_supported(kit) {
        return Err(state(
            "cannot-connect",
            &format!(
                "the runtime's kit {kit} is not {} (update one side)",
                validate::KIT
            ),
        ));
    }
    let data = envelope.get("data").cloned().unwrap_or(Value::Null);
    if let Some(error) = data.get("error") {
        let code = error.get("code").and_then(Value::as_str).unwrap_or("");
        return Err(match code {
            "forbidden" => state("refused", "the framework does not show this to you"),
            "unknown-route" | "unknown-endpoint" => state("not-found", "no such page"),
            _ => state("cannot-connect", "the runtime refused the request"),
        });
    }
    Ok(data)
}

#[derive(Debug, Deserialize)]
struct ViewQuery {
    project: String,
    route: Option<String>,
    env: Option<String>,
}

async fn context(
    deps: &Deps,
    p: &ever_one_core::Principal,
    q: &ViewQuery,
) -> ApiResult<Result<(ProjectRef, RuntimeEndpoint, String), Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, p, "surfaces:read").await?;
    let project = deps.projects.resolve(a.workspace, &q.project).await?;
    let env = q.env.as_deref().unwrap_or("production");
    if !valid_environment(env) {
        return Err(ApiError::invalid("invalid environment"));
    }
    match deps.runtimes.endpoint(&project, env).await {
        Ok(Some(e)) => Ok(Ok((project, e, a.account.to_string()))),
        Ok(None) => Ok(Err(state(
            "not-configured",
            "nothing is running for this environment yet — deploy it first",
        ))),
        Err(_) => Ok(Err(state(
            "cannot-connect",
            "the runtime could not be reached",
        ))),
    }
}

async fn pages(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<ViewQuery>,
) -> ApiResult<Json<Value>> {
    let (project, endpoint, viewer) = match context(&deps, &p, &q).await? {
        Ok(c) => c,
        Err(s) => return Ok(Json(s)),
    };
    Ok(Json(
        match fetch(&deps, &endpoint, &project, &viewer, "pages", &[]).await {
            Ok(data) => {
                let pages: Vec<Value> = data
                    .get("pages")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter(|p| p.get("id").is_some_and(Value::is_string))
                            .map(|p| {
                                json!({ "id": p["id"], "title": p.get("title"), "route": p.get("route"),
                                        "tier": p.get("tier"), "nav": p.get("nav"), "plugin": p.get("plugin") })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                json!({ "state": if pages.is_empty() { "empty" } else { "ok" }, "pages": pages })
            }
            Err(s) => s,
        },
    ))
}

async fn view(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<ViewQuery>,
) -> ApiResult<Json<Value>> {
    let route = q.route.clone().unwrap_or_else(|| "/".into());
    if !route.starts_with('/') || route.starts_with("//") || route.len() > 512 {
        return Err(ApiError::invalid("a route is an internal path"));
    }
    let (project, endpoint, viewer) = match context(&deps, &p, &q).await? {
        Ok(c) => c,
        Err(s) => return Ok(Json(s)),
    };
    Ok(Json(
        match fetch(
            &deps,
            &endpoint,
            &project,
            &viewer,
            "view",
            &[("route", &route)],
        )
        .await
        {
            Ok(mut data) => match validate::view(&mut data) {
                Ok(()) => json!({ "state": "ok", "view": data }),
                Err(issues) => json!({ "state": "cannot-connect",
                    "reason": "the view does not validate, so it is not shown", "issues": issues }),
            },
            Err(s) => s,
        },
    ))
}

#[async_trait]
impl Plugin for SurfacesPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            runtimes: r.get::<Runtimes>().unwrap_or_default(),
            http,
        });
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![registrar.page("/projects/:project/surfaces")?])
    }
}

impl HttpSurface for SurfacesPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/pages", get(pages))
            .route("/view", get(view))
            .with_state(deps)
    }
}
