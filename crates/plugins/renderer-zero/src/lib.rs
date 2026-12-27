//! `renderer-zero` — applies the data-repo watch's decisions to the running sites (rules
//! R50–R52): the `projects` plugin decides, with Zero's own `decide()`, between a precise
//! **revalidate** and a **re-bake**, and publishes `project.rerender_requested`; this plugin acts.
//!
//! - **Revalidate**: `POST <runtime>/__ever/revalidate` with the runtime's own token
//!   (`x-ever-revalidate-token`) and `{kind, tags, paths, dataVersion}` — no build.
//! - **Re-bake**: a new production deployment at the pushed commit (`deployments` keeps the row,
//!   the pointer and the live list), built on the project's runner as the project's creator.
//!
//! Each outcome is published as `project.rerendered` on the project's topic. A runtime that is
//! not running has nothing to revalidate (the next deploy reads the new data anyway); a failure
//! is reported, never retried forever.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Event, OneError, PendingEvent};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_deploy_api::{Deployers, Runtimes};
use ever_one_plugin_api::{
    Capability, EventConsumer, Plugin, PluginContext, PluginError, PluginId, PluginManifest,
    PluginResult, Registrar, Registration,
};
use ever_one_project_registry_api::{ProjectDirectory, ProjectRef};
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("renderer-zero"),
    name: "Zero renderer",
    version: "0.1.0",
    description: "Applies the data-repo watch: revalidates running sites, re-bakes on structure changes.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["*"],
    env: &[],
    storage: &[],
};

/// What the watch publishes.
const RERENDER_EVENT: &str = "project.rerender_requested";

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    projects: ProjectDirectory,
    runtimes: Runtimes,
    deployers: Deployers,
    http: reqwest::Client,
}

/// The plugin.
#[derive(Default)]
pub struct ZeroRendererPlugin {
    deps: OnceLock<Deps>,
}

impl ZeroRendererPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

async fn report(deps: &Deps, project: &ProjectRef, data: Value) -> Result<(), OneError> {
    let mut tx = deps
        .pool
        .begin()
        .await
        .map_err(|e| OneError::from(DbError::sql(e)))?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("projects:{}", project.workspace),
            "project.rerendered",
            data,
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit()
        .await
        .map_err(|e| OneError::from(DbError::sql(e)))?;
    Ok(())
}

async fn revalidate(deps: &Deps, project: &ProjectRef, action: &Value) -> Value {
    let endpoint = match deps.runtimes.endpoint(project, "production").await {
        Ok(Some(e)) => e,
        Ok(None) => return json!({ "outcome": "no-runtime" }),
        Err(e) => return json!({ "outcome": "failed", "reason": e.to_string() }),
    };
    let Some(token) = endpoint.revalidate_token else {
        return json!({ "outcome": "unsupported", "reason": "the runtime takes no revalidations" });
    };
    let body = json!({
        "kind": "revalidate",
        "tags": action.get("tags").cloned().unwrap_or_else(|| json!([])),
        "paths": action.get("paths").cloned().unwrap_or_else(|| json!([])),
        "dataVersion": action.get("dataVersion").cloned().unwrap_or(Value::Null),
    });
    let sent = deps
        .http
        .post(format!(
            "{}/__ever/revalidate",
            endpoint.base_url.trim_end_matches('/')
        ))
        .header("x-ever-revalidate-token", token)
        .json(&body)
        .send()
        .await;
    match sent {
        Ok(r) if r.status().is_success() => {
            let answer: Value = r.json().await.unwrap_or(Value::Null);
            json!({ "outcome": "revalidated", "count": answer.get("count").cloned().unwrap_or(Value::Null) })
        }
        Ok(r) => {
            json!({ "outcome": "failed", "reason": format!("the runtime answered {}", r.status()) })
        }
        Err(e) => json!({ "outcome": "failed", "reason": e.to_string() }),
    }
}

struct Apply(Deps);

#[async_trait]
impl EventConsumer for Apply {
    fn name(&self) -> &'static str {
        "renderer-zero.apply"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == RERENDER_EVENT
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let d = &event.data;
        let Some(project_id) = d.get("project_id").and_then(Value::as_str) else {
            return Ok(());
        };
        let Ok(project) = self.0.projects.by_id(project_id).await else {
            return Ok(());
        };
        let action = d.get("action").cloned().unwrap_or(Value::Null);
        let sha = d.get("sha").and_then(Value::as_str);
        let result = match action.get("kind").and_then(Value::as_str) {
            Some("revalidate") => revalidate(&self.0, &project, &action).await,
            Some("rebake") => {
                let for_sha = action.get("forSha").and_then(Value::as_str).or(sha);
                match self
                    .0
                    .deployers
                    .deploy(&project, "production", for_sha, "watch")
                    .await
                {
                    Ok(id) => json!({ "outcome": "deploying", "deployment_id": id }),
                    Err(e) => json!({ "outcome": "failed", "reason": e.to_string() }),
                }
            }
            _ => return Ok(()),
        };
        tracing::info!(project = %project.slug, ?sha, %result, "rerender applied");
        let mut data = json!({ "project_id": project.id, "slug": project.slug, "sha": sha,
                                "action": action.get("kind") });
        if let (Some(obj), Some(r)) = (data.as_object_mut(), result.as_object()) {
            obj.extend(r.clone());
        }
        report(&self.0, &project, data).await
    }
}

#[async_trait]
impl Plugin for ZeroRendererPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        // On by default; `{"enabled": false}` leaves the watch's decisions unapplied.
        if cx.config().get("enabled").and_then(Value::as_bool) == Some(false) {
            return Ok(());
        }
        let r = cx.resources();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            runtimes: r.get::<Runtimes>().unwrap_or_default(),
            deployers: r.get::<Deployers>().unwrap_or_default(),
            http,
        });
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Apply(d.clone())) as Arc<dyn EventConsumer>])
            .unwrap_or_default()
    }
}
