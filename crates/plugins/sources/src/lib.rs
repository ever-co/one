//! `sources` — where every resource's code comes from (spec 029 / H08).
//!
//! - **Connections** (`p_sources.connections`, `con_<ULID>`): a workspace's links to Git hosts,
//!   linked only with the host's proof (an app installation the person's own token lists; a
//!   token that passes `whoami` and sees a repository). The credential is sealed under row-bound
//!   associated data and reaches a provider only inside a `SourceCx`; no surface returns it.
//! - **Bindings** (`p_sources.bindings`): the index of resources whose spec's `source` block names
//!   a Git repository, mirrored from the resource model after every `resource.*` event
//!   (`sources.bindings_mirror`). A source must name a connection of the resource's own workspace:
//!   the resource model refuses anything else through the `SpecChecks` slot.
//! - **Routing** (`sources.route`): verified `vcs.push` and `vcs.tag` events become
//!   `source.changed` (and `source.ref_deleted`) per binding, after ref matching, skip markers and
//!   watch paths, with compare as the fallback for capped payloads.
//! - **Resolution** (the `SourceResolver` slot): the commit a resource's source points at now, and
//!   whether a named commit belongs to it, for manual and API deploys (spec H10).
//! - **Workflow triggers** ([`triggers`], spec 082): `push` and `tag` over `source.changed`,
//!   registered into the `FlowTriggers` slot when the server has one.
//!
//! The plugin depends on no other plugin: Git hosts come through `VcsProviders`, resources
//! through `ResourceSpecs` and `SpecChecks`. Every action is on every surface: `/v1/actions` and
//! MCP through the action registry, the routes under `/v1/sources`, `ever-one sources`, topic
//! `sources`.
//!
//! - **Provisioning** ([`provision`]): once a resource is bound, the durable program
//!   `sources.hook_install` (spec H02) installs the host webhook and the per-repository clone
//!   credential through the binding's connection, and `sources.hook_remove` takes them away when
//!   the last binding on the repository goes. Providers verify the deliveries of those webhooks
//!   through the `SourceHooks` slot, which this plugin fills.
//! - **Checkout** (the `SourceCheckout` slot): a clone credential minted for one checkout, and
//!   what any resource builds from (`build_source`): a Git checkout with its overlays, a ready
//!   upload, or an inline Dockerfile or Compose document.
//! - **Uploads** ([`uploads`]): archives sent for a resource, validated and normalised by the
//!   durable program `sources.upload_validate`, kept under `uploads/` and expired after 7 days
//!   when no resource names them.
//!
//! - **Repository reads** (the `RepoReader` slot, spec 083 / H62): a repository located by its
//!   address and read through the workspace's own connections, or anonymously when it is public,
//!   before any resource is bound to it (the deploy flow's detection).
//!
//! Host calls never run inside a transaction: the consumers and the programs call out first and
//! write after.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod actions;
mod apps;
mod archive;
mod bindings;
mod branches;
mod checkout;
mod connections;
mod feedback;
mod http;
mod images;
mod inline;
mod installations;
mod oauth;
mod ops;
mod poll;
mod pr_check;
mod preflight;
mod provision;
mod pulls;
mod reader;
mod request_keys;
mod resolver;
mod routing;
mod scope;
mod store;
mod triggers;
mod uploads;
mod watch;
mod webhooks;
mod writer;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use ever_one_crypto::Sealer;
use ever_one_db::PgPool;
use ever_one_http_api::{HttpSurface, PublicUrl, TopicAccess, TopicRule};
use ever_one_plugin_api::{
    Action, Capability, EventConsumer, JobHandler, Migration, MigrationSet, Plugin, PluginContext,
    PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_resources_api::{ResourceSpecs, SpecChecks};
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_vcs_api::{SourceResolver, VcsProviders};
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("sources"),
    name: "Sources",
    version: "0.1.0",
    description: "Git connections, repository bindings and push routing: where every resource's code comes from.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::AssistantTool,
        Capability::McpTool,
        Capability::ProgramsRun,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::Storage,
    ],
    // `sources:write` (bind, upload, hooks) and `sources:read` are member verbs; `manage`
    // (connections, host keys, deploy keys) is for admins and owners (decision 29).
    permissions: &["sources:read", "sources:write", "sources:manage"],
    outbound_hosts: &[],
    env: &[],
    // Uploaded archives (decision 26): `uploads/<workspace>/<upl>.raw|.tar.zst`.
    storage: uploads::STORAGE,
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_108_100_000,
        name: "sources",
        sql: include_str!("../migrations/20261108100000_sources.sql"),
    },
    Migration {
        version: 20_261_108_110_000,
        name: "pull_requests",
        sql: include_str!("../migrations/20261108110000_pull_requests.sql"),
    },
    Migration {
        version: 20_261_112_090_000,
        name: "hooks_and_clone",
        sql: include_str!("../migrations/20261112090000_hooks_and_clone.sql"),
    },
    Migration {
        version: 20_261_112_110_000,
        name: "git_hooks",
        sql: include_str!("../migrations/20261112110000_git_hooks.sql"),
    },
    Migration {
        version: 20_261_113_090_000,
        name: "uploads",
        sql: include_str!("../migrations/20261113090000_uploads.sql"),
    },
    Migration {
        version: 20_261_113_130_000,
        name: "ssh_keys",
        sql: include_str!("../migrations/20261113130000_ssh_keys.sql"),
    },
    Migration {
        version: 20_261_113_210_000,
        name: "request_keys",
        sql: include_str!("../migrations/20261113210000_request_keys.sql"),
    },
    Migration {
        version: 20_261_114_100_000,
        name: "apps",
        sql: include_str!("../migrations/20261114100000_apps.sql"),
    },
    Migration {
        version: 20_261_114_110_000,
        name: "connection_apps",
        sql: include_str!("../migrations/20261114110000_connection_apps.sql"),
    },
    Migration {
        version: 20_261_114_120_000,
        name: "image_watches",
        sql: include_str!("../migrations/20261114120000_image_watches.sql"),
    },
    Migration {
        version: 20_261_114_130_000,
        name: "request_key_caller",
        sql: include_str!("../migrations/20261114130000_request_key_caller.sql"),
    },
    Migration {
        version: 20_261_114_150_000,
        name: "request_key_per_caller",
        sql: include_str!("../migrations/20261114150000_request_key_per_caller.sql"),
    },
    Migration {
        version: 20_261_116_170_000,
        name: "branch_deliveries",
        sql: include_str!("../migrations/20261116170000_branch_deliveries.sql"),
    },
    Migration {
        version: 20_261_122_150_000,
        name: "pr_comments",
        sql: include_str!("../migrations/20261122150000_pr_comments.sql"),
    },
];

/// What the plugin's parts share.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) vcs: VcsProviders,
    pub(crate) sealer: Arc<Sealer>,
    pub(crate) specs: ResourceSpecs,
    /// The access scope of a resource (spec 044 / H23).
    pub(crate) catalog: ever_one_resources_api::slots::ResourceCatalog,
    /// Starts the provisioning programs; `None` in a build that runs no programs (bindings are
    /// then never provisioned and stay `pending`).
    pub(crate) programs: Option<ever_one_programs::Starter>,
    /// Where this installation answers: generic webhook URLs are built on it.
    pub(crate) public_url: PublicUrl,
    /// Whether `public_url` names this machine (`reader::on_loopback`), decided once at `init`.
    pub(crate) loopback: bool,
    /// Object storage for uploads (`uploads/` only).
    pub(crate) storage: ever_one_storage_api::Storages,
    /// A workspace's registries, opened to read the images it watches (spec H11's slot).
    pub(crate) readers: ever_one_image_registry_api::RegistryReaders,
}

/// The plugin.
#[derive(Default)]
pub struct SourcesPlugin {
    deps: Arc<OnceLock<Deps>>,
}

impl SourcesPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for SourcesPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Spec 044 / H23: a role binding grants `sources:*` on what belongs to a resource it
    /// reaches (the source check, the webhook, uploads); connections stay with the role.
    fn hosting_verbs(&self) -> bool {
        true
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_sources",
            migrations: MIGRATIONS,
        })
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[
            ever_one_plugin_api::SealedColumn {
                table: "p_sources.connections",
                column: "credential_sealed",
                key: &["id"],
                aad: "sources:connection:{id}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_sources.hooks",
                column: "secret_sealed",
                key: &["id"],
                aad: "sources:hook:{id}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_sources.apps",
                column: "client_secret_sealed",
                key: &["id"],
                aad: "sources:app:{id}:client_secret",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_sources.apps",
                column: "webhook_secret_sealed",
                key: &["id"],
                aad: "sources:app:{id}:webhook_secret",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_sources.apps",
                column: "private_key_sealed",
                key: &["id"],
                aad: "sources:app:{id}:private_key",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_sources.clone_credentials",
                column: "secret_sealed",
                key: &["connection_id", "repo_key"],
                aad: "sources:clone:{connection_id}:{repo_key}",
                seals_plain: false,
            },
        ]
    }

    /// The provisioning programs (spec 023), and the round trip of a connection's OAuth
    /// application (decision 10).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[
            ever_one_plugin_api::CoreAccess::Programs,
            ever_one_plugin_api::CoreAccess::OAuthStates,
        ]
    }

    fn programs(&self) -> Vec<Arc<dyn ever_one_plugin_api::ProgramDefinition>> {
        vec![
            ever_one_programs::contribute(provision::Install(self.deps.clone())),
            ever_one_programs::contribute(provision::Remove(self.deps.clone())),
            ever_one_programs::contribute(uploads::Validate(self.deps.clone())),
        ]
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        if config.is_null() || config.as_object().is_some_and(serde_json::Map::is_empty) {
            Ok(())
        } else {
            Err(PluginError::config(
                MANIFEST.id,
                "the sources plugin takes no configuration",
            ))
        }
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let public_url = r
            .get::<PublicUrl>()
            .unwrap_or_else(|| PublicUrl("http://localhost:8970".into()));
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            vcs: r.require::<VcsProviders>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            specs: r.require::<ResourceSpecs>(MANIFEST.id)?,
            catalog: r
                .get::<ever_one_resources_api::slots::ResourceCatalog>()
                .unwrap_or_default(),
            programs: r.get::<ever_one_programs::Starter>(),
            loopback: reader::on_loopback(&public_url),
            public_url,
            storage: r
                .get::<ever_one_storage_api::Storages>()
                .unwrap_or_default(),
            readers: r
                .get::<ever_one_image_registry_api::RegistryReaders>()
                .unwrap_or_default(),
        };
        r.require::<SpecChecks>(MANIFEST.id)?
            .install(Arc::new(bindings::Check(deps.clone())));
        r.require::<SourceResolver>(MANIFEST.id)?
            .install(Arc::new(resolver::Resolver(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        r.require::<ever_one_vcs_api::SourceCheckout>(MANIFEST.id)?
            .install(Arc::new(checkout::Checkout(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        if let Some(hooks) = r.get::<ever_one_vcs_api::SourceHooks>() {
            hooks
                .install(Arc::new(provision::Registry(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // The workflow triggers `push` and `tag` (spec 082), when the server has the slot.
        if let Some(triggers) = r.get::<ever_one_flow_api::FlowTriggers>() {
            triggers::register(&triggers);
        }
        // Spec 083 / H62: the checks of the repository a deploy names.
        if let Some(checks) = r.get::<ever_one_preflight_api::PreflightChecks>() {
            checks.register(Arc::new(preflight::Access(deps.clone())));
            checks.register(Arc::new(preflight::Ref(deps.clone())));
        }
        // Spec 083 / H62: reads of a repository before any resource is bound to it.
        if let Some(reader) = r.get::<ever_one_vcs_api::RepoReader>() {
            reader
                .install(Arc::new(reader::Reader(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Spec 028 / H07: a GitOps target's repository, read and proposed to through a connection.
        if let Some(writer) = r.get::<ever_one_vcs_api::RepoWriter>() {
            writer
                .install(Arc::new(writer::Writer(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(bindings::Mirror(d.clone())) as Arc<dyn EventConsumer>,
                    Arc::new(routing::Route(d.clone())),
                    Arc::new(pulls::RoutePr(d.clone())),
                    Arc::new(feedback::WriteFeedback(d.clone())),
                    Arc::new(pr_check::PrCheck(d.clone())),
                    Arc::new(installations::Installations(d.clone())),
                    Arc::new(images::Packages(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }

    /// `sources.git_poll` (decision 21) and `sources.uploads_expire` (decision 26).
    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(poll::Poll(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(uploads::Expire(d.clone())),
                    Arc::new(images::Poll(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![poll::schedule(), uploads::schedule(), images::schedule()]
    }
}

/// The fields of the plugin's events clients may see (decision 29): never commit messages, file
/// paths or URLs with credentials.
const SOURCE_FIELDS: &[&str] = &["resource_id", "kind", "ref", "commit_short", "health", "at"];
/// Connection events: which connection changed, its host, kind and status.
const CONNECTION_FIELDS: &[&str] = &["id", "host", "kind", "status", "at"];
/// Upload events: which upload, for which resource, now in which status.
const UPLOAD_FIELDS: &[&str] = &["id", "resource_id", "status", "at"];
/// Image events: which resource's image moved to which tag and digest.
const IMAGE_FIELDS: &[&str] = &["resource_id", "kind", "tag", "digest", "at"];

impl HttpSurface for SourcesPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        let actions: BTreeMap<&'static str, Arc<dyn Action>> = actions::all(&deps)
            .into_iter()
            .map(|a| (a.name(), a))
            .collect();
        http::router(http::Http {
            deps,
            actions: Arc::new(actions),
        })
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "sources:",
            access: TopicAccess::Workspace {
                permission: "sources:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("connection.created", CONNECTION_FIELDS),
            ("connection.deleted", CONNECTION_FIELDS),
            ("connection.updated", CONNECTION_FIELDS),
            ("binding.updated", SOURCE_FIELDS),
            ("binding.deleted", SOURCE_FIELDS),
            ("source.changed", SOURCE_FIELDS),
            ("source.ref_deleted", SOURCE_FIELDS),
            ("source.unavailable", SOURCE_FIELDS),
            ("source.pull_request", SOURCE_FIELDS),
            ("hook.blocked", SOURCE_FIELDS),
            ("upload.ready", UPLOAD_FIELDS),
            ("upload.refused", UPLOAD_FIELDS),
            ("source.image_updated", IMAGE_FIELDS),
        ]
    }

    /// The generic webhook at the platform's hook path (`/v1/hooks/git/{hook}`).
    fn root_router(&self) -> Option<Router> {
        self.deps
            .get()
            .cloned()
            .map(|d| webhooks::root_router(d.clone()).merge(images::root_router(d)))
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        http::openapi(&actions::described())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    #[test]
    fn every_route_runs_a_described_action_and_takes_no_unknown_field() {
        let actions = super::actions::described();
        for action in &actions {
            assert_eq!(
                action.input_schema()["additionalProperties"],
                Value::Bool(false),
                "{} accepts unknown fields",
                action.name()
            );
            assert!(action.name().starts_with("sources."), "{}", action.name());
        }
        let doc = serde_json::to_value(super::http::openapi(&actions).unwrap()).unwrap();
        for (method, path, name) in super::http::ROUTES {
            assert!(
                actions.iter().any(|a| a.name() == *name),
                "{path} runs unknown {name}"
            );
            assert_eq!(
                doc["paths"][format!("/v1/sources{path}")][*method]["operationId"],
                *name,
                "{method} {path}"
            );
        }
    }

    #[test]
    fn the_topic_never_shows_paths_messages_or_urls() {
        for (_, fields) in <super::SourcesPlugin as ever_one_http_api::HttpSurface>::event_fields(
            &super::SourcesPlugin::new(),
        ) {
            for forbidden in [
                "matched_paths",
                "changed_paths",
                "message",
                "url",
                "previous",
                "delivery",
                "reason",
            ] {
                assert!(!fields.contains(&forbidden), "{forbidden} is on the topic");
            }
        }
    }

    #[test]
    fn every_migration_file_is_registered() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        for entry in std::fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".sql") {
                let logical = stem.split_once('_').map_or(stem, |(_, rest)| rest);
                assert!(
                    super::MIGRATIONS.iter().any(|m| m.name == logical),
                    "{name}"
                );
            }
        }
    }
}
