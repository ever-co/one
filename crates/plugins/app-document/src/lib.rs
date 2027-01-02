//! `app-document` — the App document of each push (spec 089 / H68, T5–T7).
//!
//! Each push to a resource's branch is read at its commit (`.works/works.yml`, through
//! `sources`), checked by `ever-one-app-document`, and stored once in `p_app_document`. The push
//! gate only checks: a commit whose document has errors, or states a newer version than this
//! reader knows, starts no release (a push is held, a deploy that names the commit is refused),
//! and its commit gets a red status and the workspace a notice. The document in force is that of
//! the commit the running release was built from: it follows `deployment.released`, which
//! `deployments` publishes as it moves its release pointer. A commit without a document releases
//! as before, and then nothing is in force. The document wins over `ever-app.json` and Compose
//! beside it (`two_documents`), and a person may accept a newer version (`app-document.accept`).
//!
//! A value changed on the screen (`app-document.update`, decisions 27 to 29) is the smallest
//! change of the text, written as one commit in the person's name through H08 on the branch the
//! source follows, made again on the new text when the file changed meanwhile, and asked of the
//! person when the same value changed; a protected branch (or a person who asks) gets a pull
//! request, and nothing is pushed by force. An app without a repository keeps its document in One,
//! every version of it, and the same writer changes it.
//!
//! Switched off (`{"enabled": false}`, decision 59): no consumer runs and nothing is read, the
//! actions answer `feature_off`, apps without a document deploy as before, and a push of an app
//! whose document is in force is held with `feature_off`: it runs on with that version.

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
mod check;
mod format;
mod http;
mod kept;
mod needs;
mod notices;
mod settle;
mod store;
mod write;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_db::PgPool;
use ever_one_deploy_api::pipeline::{DeployRequests, PushGate, PushGates, PushQuery, PushVerdict};
use ever_one_http_api::HttpSurface;
use ever_one_plugin_api::{
    Action, Capability, EventConsumer, Migration, MigrationSet, Plugin, PluginContext, PluginError,
    PluginId, PluginManifest, PluginResult, Registrar, Registration,
};
use ever_one_resources_api::slots::ResourceSpecs;
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_vcs_api::SourceCheckout;
use ever_one_vcs_api::slots::{RepoReader, RepoWriter};
use serde_json::Value;

use crate::settle::Push;
use crate::store::State;

/// Reading a document and what was found.
pub const READ: &str = "app-document:read";
/// Changing which document is in force.
pub const WRITE: &str = "app-document:write";

/// What the plugin answers while it is switched off (decision 59).
pub const FEATURE_OFF: &str = "feature_off";

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("app-document"),
    name: "App document",
    version: "0.1.0",
    description: "Reads the App document of each push; the one of the commit that runs is in force. Writes a value changed on the screen as one commit or a pull request.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::NotifySend,
        Capability::Gate,
        // A value changed on the screen is a commit in the person's repository (decision 29).
        Capability::VcsWrite,
        // The published schema, `/v1/app-document/schema/2.json` (decision 8).
        Capability::PluginRoute,
    ],
    permissions: &[READ, WRITE],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_220_090_000,
        name: "documents",
        sql: include_str!("../migrations/20261220090000_documents.sql"),
    },
    Migration {
        version: 20_261_220_120_000,
        name: "release_follows",
        sql: include_str!("../migrations/20261220120000_release_follows.sql"),
    },
    Migration {
        version: 20_261_220_130_000,
        name: "accepted",
        sql: include_str!("../migrations/20261220130000_accepted.sql"),
    },
    Migration {
        version: 20_261_221_090_000,
        name: "inline",
        sql: include_str!("../migrations/20261221090000_inline.sql"),
    },
];

/// What the consumer, the gate and the actions share.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) checkout: SourceCheckout,
    /// Releases what a person accepted (H10's pipeline).
    pub(crate) requests: DeployRequests,
    /// The resources' specs: which source a resource has (decision 29).
    pub(crate) specs: ResourceSpecs,
    /// Finds a resource's repository through its binding's connection (H08).
    pub(crate) reader: RepoReader,
    /// Commits a change and opens a pull request through that connection (H08).
    pub(crate) writer: RepoWriter,
    /// A commit also needs the right to the repository (decision 57); `None` where no
    /// authorizer is installed, and then no commit is made.
    pub(crate) tenancy: Option<TenancyAuthorizer>,
    /// Off: nothing is read and the actions answer [`FEATURE_OFF`].
    pub(crate) on: bool,
}

/// The plugin.
#[derive(Default)]
pub struct AppDocumentPlugin {
    on: OnceLock<bool>,
    deps: OnceLock<Deps>,
}

impl std::fmt::Debug for AppDocumentPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppDocumentPlugin").finish_non_exhaustive()
    }
}

impl AppDocumentPlugin {
    /// A fresh, uninitialised plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn on(&self) -> bool {
        self.on.get().copied().unwrap_or(true)
    }
}

/// Whether the plugin's settings leave it on (the default).
fn enabled(config: &Value) -> bool {
    config
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// The refusal of everything while switched off.
pub(crate) fn feature_off() -> OneError {
    OneError::NotConfigured(format!(
        "{FEATURE_OFF}: the App document is switched off in this installation"
    ))
}

#[async_trait]
impl Plugin for AppDocumentPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_app_document",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        let _ = self.on.set(enabled(config));
        Ok(())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let on = self.on();
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            checkout: r.get::<SourceCheckout>().unwrap_or_default(),
            requests: r.get::<DeployRequests>().unwrap_or_default(),
            specs: r.get::<ResourceSpecs>().unwrap_or_default(),
            reader: r.get::<RepoReader>().unwrap_or_default(),
            writer: r.get::<RepoWriter>().unwrap_or_default(),
            tenancy: r.get::<TenancyAuthorizer>(),
            on,
        };
        if on && let Some(events) = r.get::<ever_one_notify_api::NotifyEvents>() {
            notices::declare(&events).map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Decision 10: an App document imports as one `app` resource (format `works-app`).
        if on && let Some(formats) = r.get::<ever_one_resources_api::ManifestFormats>() {
            formats.register(Arc::new(format::WorksApp));
        }
        // Decision 9: such an app is placed only where it can run.
        if on && let Some(checks) = r.get::<ever_one_resources_api::slots::SpecChecks>() {
            checks.install(Arc::new(check::SpecRule));
        }
        if on && let Some(checks) = r.get::<ever_one_resources_api::slots::PlacementChecks>() {
            let targets = r
                .get::<ever_one_deploy_api::workload_target::TargetDirectory>()
                .unwrap_or_default();
            checks.install(Arc::new(check::Placed { targets }));
        }
        if let Some(gates) = r.get::<PushGates>() {
            gates
                .install(Arc::new(Gate(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        match self.deps.get() {
            Some(deps) if deps.on => vec![
                Arc::new(OnSource(deps.clone())),
                Arc::new(OnRelease(deps.clone())),
                Arc::new(OnPurge(deps.clone())),
            ],
            _ => Vec::new(),
        }
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }
}

impl HttpSurface for AppDocumentPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> axum::Router {
        http::router(self.on())
    }
}

/// The workspace an event of `<prefix><workspace>` belongs to.
fn workspace_of(event: &Event, prefix: &str) -> Option<WorkspaceId> {
    event
        .topic
        .as_str()
        .strip_prefix(prefix)
        .and_then(|w| w.parse().ok())
}

fn text<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// The consumer `app-document.on_source`: every Git push of a resource is read, whether or not
/// it deploys (a resource with `deploy.auto` off still gets its commit status). It puts nothing in
/// force: only the release that runs does ([`OnRelease`]).
struct OnSource(Deps);

#[async_trait]
impl EventConsumer for OnSource {
    fn name(&self) -> &'static str {
        "app-document.on_source"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "source.changed"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let data = &event.data;
        if text(data, "kind").is_some_and(|k| k != "git") {
            return Ok(());
        }
        let (Some(workspace), Some(resource), Some(commit)) = (
            workspace_of(event, "sources:"),
            text(data, "resource_id"),
            text(data, "commit"),
        ) else {
            return Ok(());
        };
        let push = Push {
            workspace,
            resource,
            git_ref: text(data, "ref").unwrap_or_default(),
            commit,
        };
        if settle::settle(&self.0, &push).await?.is_some() {
            // The newest push of the commit: an accept never takes the app back past it.
            store::pushed(
                &self.0.pool,
                resource,
                commit,
                settle::PATH,
                &event.id.to_string(),
            )
            .await?;
        }
        Ok(())
    }
}

/// The consumer `app-document.on_release`: the document in force follows what runs (decision 6).
/// `deployments` publishes `deployment.released` with its release pointer, naming the commit the
/// release was built from; that commit's document comes in force (read now if no push read it),
/// and with no commit or no document nothing is. A release older than the one followed last
/// changes nothing.
struct OnRelease(Deps);

#[async_trait]
impl EventConsumer for OnRelease {
    fn name(&self) -> &'static str {
        "app-document.on_release"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "deployment.released"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let data = &event.data;
        let (Some(workspace), Some(resource)) = (
            workspace_of(event, "deployments:"),
            text(data, "resource_id"),
        ) else {
            return Ok(());
        };
        let commit = text(data, "commit");
        let push = commit.map(|commit| Push {
            workspace,
            resource,
            git_ref: "",
            commit,
        });
        if let Some(push) = &push {
            settle::settle(&self.0, push).await?;
        }
        let seq = i64::try_from(event.seq).unwrap_or(i64::MAX);
        store::follow(&self.0.pool, resource, commit, settle::PATH, seq, |row| {
            let push = Push {
                workspace,
                resource,
                git_ref: &row.git_ref,
                commit: commit.unwrap_or_default(),
            };
            settle::in_force(&push, &row.hash, row.version)
        })
        .await
        .map(|_| ())
    }
}

/// The push gate: it only checks. A commit releases when it has no document, one without errors
/// or one a person accepted; one with errors is held, one of a newer version waits for a person.
struct Gate(Deps);

#[async_trait]
impl PushGate for Gate {
    async fn admit(&self, query: &PushQuery) -> Result<PushVerdict, OneError> {
        let deps = &self.0;
        if !deps.on {
            return Ok(if store::any_in_force(&deps.pool, &query.resource).await? {
                PushVerdict::Hold(FEATURE_OFF.to_owned())
            } else {
                PushVerdict::Release
            });
        }
        let push = Push {
            workspace: query.workspace,
            resource: &query.resource,
            git_ref: &query.git_ref,
            commit: &query.commit,
        };
        Ok(match settle::settle(deps, &push).await? {
            None => PushVerdict::Release,
            Some(found) if found.state.releases() => PushVerdict::Release,
            Some(found) if found.state == State::Ignored => {
                PushVerdict::Waits(settle::waits(&query.commit, &found))
            }
            Some(found) => PushVerdict::Hold(settle::refusal(&query.commit, &found)),
        })
    }
}

/// The consumer `app-document.on_purge`: a document kept in One goes with its resource, every
/// version of it. A resource only deleted can come back, and keeps it.
struct OnPurge(Deps);

/// The workspace and the resource a `resource.purged` event names.
fn purged(event: &Event) -> Option<(WorkspaceId, &str)> {
    Some((workspace_of(event, "resources:")?, text(&event.data, "id")?))
}

#[async_trait]
impl EventConsumer for OnPurge {
    fn name(&self) -> &'static str {
        "app-document.on_purge"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "resource.purged"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        match purged(event) {
            Some((workspace, resource)) => kept::erase(&self.0.pool, workspace, resource).await,
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AppDocumentPlugin, MANIFEST, enabled, purged};
    use ever_one_core::{Event, WorkspaceId};
    use ever_one_plugin_api::Plugin as _;
    use serde_json::json;

    #[test]
    fn the_schema_is_its_own_and_well_ordered() {
        let set = AppDocumentPlugin::new().migrations().unwrap();
        assert_eq!(set.schema, MANIFEST.id.schema_name());
        assert!(set.is_well_ordered());
    }

    #[test]
    fn it_is_on_unless_switched_off() {
        assert!(enabled(&json!(null)));
        assert!(enabled(&json!({})));
        assert!(!enabled(&json!({ "enabled": false })));
        let plugin = AppDocumentPlugin::new();
        plugin.configure(&json!({ "enabled": false })).unwrap();
        assert!(!plugin.on());
    }

    /// A purge names its resource by `id`, in the topic of its workspace.
    #[test]
    fn a_purge_names_the_document_that_goes() {
        let workspace = WorkspaceId::new();
        let event = |topic: String, data: serde_json::Value| -> Event {
            serde_json::from_value(json!({
                "id": "01J9W6ZZZZZZZZZZZZZZZZZZZZ", "seq": 1, "topic": topic,
                "type": "resource.purged", "ts": "2026-12-21T09:00:00Z", "data": data
            }))
            .unwrap()
        };
        let data = json!({ "id": "res_1", "kind": "app", "name": "notes" });
        let named = event(format!("resources:{workspace}"), data.clone());
        assert_eq!(purged(&named), Some((workspace, "res_1")));
        assert_eq!(
            purged(&event(format!("sources:{workspace}"), data.clone())),
            None
        );
        assert_eq!(purged(&event("resources:x".into(), data)), None);
        assert_eq!(
            purged(&event(format!("resources:{workspace}"), json!({}))),
            None
        );
    }
}
