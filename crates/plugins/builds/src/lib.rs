//! `builds` — from a resource's source to image digests (spec 032 / H11 decisions 1–4, 19–24).
//!
//! - **The program `builds.run`** ([`run`]) places a build on a builder, starts it there, reads its
//!   events and records the digests. Builds never run on the API process: every build goes to a
//!   builder an executor offers (the workspace's builder nodes, a builder cluster, Ever-managed
//!   builders, or — only when the workspace allows it — the resource's own target, capped), chosen
//!   by the scheduler of the build contract.
//! - **The deployment pipeline's build step** reaches builds through H10's
//!   [`Builds`](ever_one_deploy_api::pipeline::Builds) slot: this plugin installs its builder there
//!   unless another one is installed already (the deployment tests' fake keeps its place).
//! - **History** in `p_builds.builds`; **actions** `builds.list|get|start|cancel` under
//!   `/v1/builds`, as assistant and MCP tools too; **events** `build.queued|started|finished` on
//!   topic `builds:<workspace>`.
//! - **Permissions**: `builds:read` (viewers and up), `builds:create` (members: start and cancel),
//!   `builds:manage` (admins: settings and cache, with the later tasks).
//!
//! Where images go comes from the registry plugin through the
//! [`PushTargets`](ever_one_image_registry_api::PushTargets) slot; the checkout from the sources
//! plugin through [`SourceCheckout`](ever_one_vcs_api::SourceCheckout).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

mod actions;
mod builder;
mod detect;
mod forward;
mod http;
mod logs;
pub mod run;
mod store;
mod variables;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use axum::Router;
use ever_one_build_api::{BuildExecutors, ImageSigners, Placement};
use ever_one_db::PgPool;
use ever_one_deploy_api::pipeline::Builds;
use ever_one_http_api::{HttpSurface, TopicAccess, TopicRule};
use ever_one_image_registry_api::{PushTargets, RegistryReaders};
use ever_one_logs_api::LogSinks;
use ever_one_plugin_api::{
    Action, Capability, CoreAccess, Migration, MigrationSet, Plugin, PluginContext, PluginError,
    PluginId, PluginManifest, PluginResult, ProgramDefinition, Registrar, Registration,
};
use ever_one_programs::Starter;
use ever_one_project_registry_api::ProjectDirectory;
use ever_one_resources_api::ResourceSpecs;
use ever_one_secrets_api::SecretValue;
use ever_one_secrets_api::redact::{Redactor, Unbuilt};
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_vcs_api::slots::{RepoReader, RepoWriter};
use ever_one_vcs_api::{SourceCheckout, SourceResolver};
use serde::Deserialize;
use serde_json::Value;

pub use builder::MAX_OPEN;
pub use run::{MAX_RUNNING, RunOptions, RunState};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("builds"),
    name: "Builds",
    version: "0.1.0",
    description: "Builds a resource's image from its source on the workspace's builders, never on the API servers, and keeps every build's history.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::AssistantTool,
        Capability::McpTool,
        Capability::ProgramsRun,
    ],
    permissions: &["builds:read", "builds:create", "builds:manage"],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_114_090_000,
        name: "builds",
        sql: include_str!("../migrations/20261114090000_builds.sql"),
    },
    Migration {
        version: 20_261_114_150_000,
        name: "build_logs",
        sql: include_str!("../migrations/20261114150000_build_logs.sql"),
    },
    Migration {
        version: 20_261_114_210_000,
        name: "build_log_counters",
        sql: include_str!("../migrations/20261114210000_build_log_counters.sql"),
    },
    Migration {
        version: 20_261_115_160_000,
        name: "build_stacks",
        sql: include_str!("../migrations/20261115160000_build_stacks.sql"),
    },
    Migration {
        version: 20_261_115_180_000,
        name: "build_attestations",
        sql: include_str!("../migrations/20261115180000_build_attestations.sql"),
    },
    Migration {
        version: 20_261_116_040_000,
        name: "build_admitted",
        sql: include_str!("../migrations/20261116040000_build_admitted.sql"),
    },
    Migration {
        version: 20_261_128_100_000,
        name: "build_start_sent",
        sql: include_str!("../migrations/20261128100000_build_start_sent.sql"),
    },
    Migration {
        version: 20_261_128_110_000,
        name: "build_start_sends",
        sql: include_str!("../migrations/20261128110000_build_start_sends.sql"),
    },
    Migration {
        version: 20_261_128_120_000,
        name: "build_tries",
        sql: include_str!("../migrations/20261128120000_build_tries.sql"),
    },
];

/// The plugin's settings (`ONE_PLUGIN_CONFIG`, key `builds`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// `own | ever | target-fallback` (decision 2; default `target-fallback`).
    placement: Option<String>,
    /// `local` (decision 29): no registry; a build runs on its resource's own server and the
    /// image stays in that server's engine. Default: the workspace's push registry.
    registry: Option<String>,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// What the plugin's parts share.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) starter: Option<Starter>,
    pub(crate) executors: BuildExecutors,
    pub(crate) specs: ResourceSpecs,
    pub(crate) checkout: SourceCheckout,
    pub(crate) heads: SourceResolver,
    pub(crate) reader: RepoReader,
    pub(crate) writer: RepoWriter,
    pub(crate) push: PushTargets,
    /// The workspace's registries by host: a stack's pulled images are pinned through them.
    pub(crate) readers: RegistryReaders,
    pub(crate) signers: ImageSigners,
    /// Machine time of builds on Ever-managed builders (decision 34).
    pub(crate) metering: ever_one_billing_api::Metering,
    /// The start gate of builds on Ever-managed builders (`TaskStart`).
    pub(crate) gates: ever_one_billing_api::BillingGates,
    pub(crate) placement: Placement,
    /// Local mode (decision 29, `registry: local`).
    pub(crate) local: bool,
    pub(crate) logs: LogSinks,
    pub(crate) projects: ProjectDirectory,
    /// The resource's configuration for the build phase (H09): build arguments and secrets.
    pub(crate) config: ever_one_secrets_api::config::ConfigResolver,
    /// What each running build holds in this process: the secret values of each job composed for
    /// it here, by start, and one redactor over them all (never stored; a process that does not
    /// hold every start counted, after a restart or on another server, hides the build's lines
    /// and the message of its failure: `run.rs`, `keep_lines` and `said`).
    pub(crate) redactors: Arc<Mutex<BTreeMap<String, Held>>>,
    /// Each running build's task forwarding its kept lines to the `logs` plugin.
    pub(crate) forwarders: forward::Forwarders,
}

/// What a running build holds in this process: the secret values of each job composed for it
/// here, by the number of its start ([`store::start_sends`]), and one redactor over them all.
/// Each start composes the job anew (another push grant, another clone lease), and the builder
/// runs whichever start it took: the first, whose answer was lost, or a later one, after it
/// refused the first. So the build's text is redacted only where every start counted is held
/// (one job's redactor alone would keep another job's values as printed), by one redactor over
/// the values of all, so values of two jobs that overlap in a line are hidden whole (one redactor
/// after the other would leave the tail of the second).
/// While that redactor is built, one that withholds every line stands in for it ([`reserve`]),
/// and it is handed out shared, never cloned with its up to 256 Ki labels under the lock every
/// build's poll takes.
#[derive(Debug, Clone)]
pub(crate) struct Held {
    starts: BTreeSet<u32>,
    values: Vec<(String, SecretValue)>,
    redactor: Arc<Redactor>,
}

/// What [`reserve`] returns: the starts of the build held, and the values to build its redactor
/// over.
type Reserved = (BTreeSet<u32>, Vec<(String, SecretValue)>);

/// Holds the values of the job composed for start `start` of `build` beside those held, with a
/// redactor that withholds every line, saying why (`meanwhile`), until [`land`] puts the one
/// built over them all in its place ([`Reserved`]). Start 0 (not counted: the build is gone)
/// holds nothing.
fn reserve(
    redactors: &Mutex<BTreeMap<String, Held>>,
    build: &str,
    start: u32,
    values: &[(String, SecretValue)],
    meanwhile: Unbuilt,
) -> Option<Reserved> {
    if start == 0 {
        return None;
    }
    let withheld = Arc::new(Redactor::withheld(meanwhile));
    let mut redactors = redactors.lock().unwrap_or_else(PoisonError::into_inner);
    let held = redactors.entry(build.to_owned()).or_insert_with(|| Held {
        starts: BTreeSet::new(),
        values: Vec::new(),
        redactor: Arc::clone(&withheld),
    });
    held.starts.insert(start);
    for value in values {
        if !held.values.contains(value) {
            held.values.push(value.clone());
        }
    }
    held.redactor = withheld;
    Some((held.starts.clone(), held.values.clone()))
}

/// Puts `redactor`, built over the values [`reserve`] returned with `starts`, in place of the one
/// that withholds meanwhile, while the build still holds just those starts: a build that ended
/// forgot it (the real redactor lands after its deadline), and a start
/// held since is built over these values too.
fn land(
    redactors: &Mutex<BTreeMap<String, Held>>,
    build: &str,
    starts: &BTreeSet<u32>,
    redactor: Redactor,
) {
    if let Some(held) = redactors
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(build)
        && held.starts == *starts
    {
        held.redactor = Arc::new(redactor);
    }
}

/// The redactor of `build` when this process holds every start counted (`starts`, as the
/// build's state keeps it from the start the builder answered); `None` otherwise, and for a
/// build whose starts were not counted (0: its program began before they were).
fn held_redactor(
    redactors: &Mutex<BTreeMap<String, Held>>,
    build: &str,
    starts: u32,
) -> Option<Arc<Redactor>> {
    let redactors = redactors.lock().unwrap_or_else(PoisonError::into_inner);
    let held = redactors.get(build)?;
    (starts > 0 && (1..=starts).all(|n| held.starts.contains(&n))).then(|| held.redactor.clone())
}

impl Deps {
    /// The build's redactor, when this process holds every start counted ([`held_redactor`]).
    pub(crate) fn redactor(&self, build: &str, starts: u32) -> Option<Arc<Redactor>> {
        held_redactor(&self.redactors, build, starts)
    }

    pub(crate) fn forget_redactor(&self, build: &str) {
        self.redactors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(build);
    }
}

/// The plugin.
#[derive(Default)]
pub struct BuildsPlugin {
    deps: Arc<OnceLock<Deps>>,
}

impl BuildsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for BuildsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_builds",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s = settings(cx.config())?;
        let placement = match s.placement.as_deref() {
            None => Placement::default(),
            Some(p) => Placement::parse(p).ok_or_else(|| {
                PluginError::config(
                    MANIFEST.id,
                    format!("placement `{p}`: one of own, ever, target-fallback"),
                )
            })?,
        };
        let local = match s.registry.as_deref() {
            None => false,
            Some("local") => true,
            Some(other) => {
                return Err(PluginError::config(
                    MANIFEST.id,
                    format!("registry `{other}`: only `local` (no registry) can be set"),
                ));
            }
        };
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            starter: r.get::<Starter>(),
            executors: r.require::<BuildExecutors>(MANIFEST.id)?,
            specs: r.get::<ResourceSpecs>().unwrap_or_default(),
            checkout: r.get::<SourceCheckout>().unwrap_or_default(),
            heads: r.get::<SourceResolver>().unwrap_or_default(),
            reader: r.get::<RepoReader>().unwrap_or_default(),
            writer: r.get::<RepoWriter>().unwrap_or_default(),
            push: r.get::<PushTargets>().unwrap_or_default(),
            readers: r.get::<RegistryReaders>().unwrap_or_default(),
            signers: r.get::<ImageSigners>().unwrap_or_default(),
            metering: r
                .get::<ever_one_billing_api::Metering>()
                .unwrap_or_default(),
            gates: r
                .get::<ever_one_billing_api::BillingGates>()
                .unwrap_or_default(),
            placement,
            local,
            logs: r.get::<LogSinks>().unwrap_or_default(),
            projects: r.get::<ProjectDirectory>().unwrap_or_default(),
            config: r
                .get::<ever_one_secrets_api::config::ConfigResolver>()
                .unwrap_or_default(),
            redactors: Arc::new(Mutex::new(BTreeMap::new())),
            forwarders: Arc::new(Mutex::new(BTreeMap::new())),
        };
        // The deployment pipeline's build step: unless a builder is installed already.
        if let Some(builds) = r.get::<Builds>()
            && builds.builder().is_err()
        {
            builds
                .install(Arc::new(builder::PipelineBuilder(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        &[CoreAccess::Programs]
    }

    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| vec![ever_one_programs::contribute(run::Run::new(d.clone()))])
            .unwrap_or_default()
    }
}

impl HttpSurface for BuildsPlugin {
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
            prefix: "builds:",
            access: TopicAccess::Workspace {
                permission: "builds:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("build.queued", store::EVENT_FIELDS),
            ("build.started", store::EVENT_FIELDS),
            ("build.succeeded", store::EVENT_FIELDS),
            ("build.failed", store::EVENT_FIELDS),
            ("build.canceled", store::EVENT_FIELDS),
        ]
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        http::openapi(&actions::described())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use ever_one_secrets_api::SecretValue;
    use ever_one_secrets_api::redact::{Budget, Redactor, Unbuilt};
    use serde_json::Value;

    use super::{Held, held_redactor, land, reserve};

    /// Holds start `start` of `build` and puts its redactor in place at once ([`reserve`],
    /// [`land`]), as a start whose redactor is built within its deadline does.
    fn hold(
        held: &Mutex<BTreeMap<String, Held>>,
        build: &str,
        start: u32,
        values: &[(String, SecretValue)],
    ) {
        if let Some((starts, all)) = reserve(
            held,
            build,
            start,
            values,
            Unbuilt::Deadline(Duration::ZERO),
        ) {
            land(
                held,
                build,
                &starts,
                crate::run::redactor_over(
                    &ever_one_secrets_api::redact::Room::of("ws_test"),
                    &all,
                    Budget::DEFAULT,
                ),
            );
        }
    }

    /// A build's redactor is handed out shared, never copied (with its
    /// up to 256 Ki labels) under the lock every build's poll takes. The real redactor
    /// that lands past the deadline replaces the one that withholds meanwhile, but not once the
    /// build has ended and forgotten it, nor once a later start is held (its own covers both).
    /// Control: it replaces one still held.
    #[test]
    fn a_builds_redactor_is_shared_and_replaced_only_while_kept() {
        let value = SecretValue::new("a-secret-value-9t3k");
        let values = |name: &str| vec![(name.to_owned(), value.clone())];
        let meanwhile = || Unbuilt::Deadline(Duration::ZERO);
        let map = Mutex::new(BTreeMap::new());
        hold(&map, "bld_1", 1, &values("V"));
        let (one, two) = (
            held_redactor(&map, "bld_1", 1),
            held_redactor(&map, "bld_1", 1),
        );
        assert!(
            one.zip(two).is_some_and(|(a, b)| Arc::ptr_eq(&a, &b)),
            "two polls share one redactor"
        );
        let (ended, _) = reserve(&map, "bld_ended", 1, &values("V"), meanwhile()).expect("held");
        map.lock().unwrap().remove("bld_ended");
        land(&map, "bld_ended", &ended, Redactor::new([("V", &value)]));
        assert!(
            held_redactor(&map, "bld_ended", 1).is_none(),
            "a build forgotten stays forgotten"
        );
        let (first, _) = reserve(&map, "bld_2", 1, &values("V"), meanwhile()).expect("held");
        let (both, _) = reserve(&map, "bld_2", 2, &values("W"), meanwhile()).expect("held");
        land(&map, "bld_2", &first, Redactor::new([("V", &value)]));
        assert!(
            held_redactor(&map, "bld_2", 2).is_some_and(|r| r.unbuilt().is_some()),
            "a later start held: it withholds until its own lands"
        );
        land(&map, "bld_2", &both, Redactor::new([("W", &value)]));
        assert!(
            held_redactor(&map, "bld_2", 2)
                .is_some_and(|r| r.redact("x a-secret-value-9t3k") == "x [redacted:W]"),
            "control: it replaces one still held"
        );
    }

    /// A build's text is redacted only where the job of every
    /// start counted is held, by one redactor over all their values. Each start composes the job
    /// anew, and the builder runs whichever start it took. Values of two jobs that overlap in a
    /// line are hidden whole (one redactor after the other would leave the tail of the second).
    /// Control: one start held, its own values.
    #[test]
    fn a_build_is_redacted_only_where_every_start_counted_is_held() {
        let values = |name: &str, value: &str| vec![(name.to_owned(), SecretValue::new(value))];
        let line = "pushed with grant-one-7q2w-token-two";
        let held = Mutex::new(BTreeMap::new());
        let redacted =
            |build: &str, starts: u32| held_redactor(&held, build, starts).map(|r| r.redact(line));
        hold(&held, "bld_1", 1, &values("A", "grant-one-7q2w"));
        assert_eq!(
            redacted("bld_1", 1).as_deref(),
            Some("pushed with [redacted:A]-token-two"),
            "control: one start held, its own values"
        );
        hold(&held, "bld_1", 2, &values("B", "7q2w-token-two"));
        assert_eq!(
            redacted("bld_1", 2).as_deref(),
            Some("pushed with [redacted:A]"),
            "every start held, one redactor: the overlapping values hidden whole"
        );
        assert_eq!(redacted("bld_1", 3), None, "a start counted elsewhere");
        hold(&held, "bld_2", 2, &values("B", "7q2w-token-two"));
        assert_eq!(
            redacted("bld_2", 2),
            None,
            "the first start counted elsewhere"
        );
        assert_eq!(redacted("bld_1", 0), None, "starts not counted");
        hold(&held, "bld_3", 0, &values("A", "grant-one-7q2w"));
        assert!(
            !held.lock().unwrap().contains_key("bld_3"),
            "a start not counted holds nothing"
        );
    }

    #[test]
    fn the_manifest_is_valid_and_owns_its_schema() {
        assert!(super::MANIFEST.id.is_valid());
        assert!(
            super::MIGRATIONS
                .iter()
                .all(|m| m.sql.contains("p_builds."))
        );
        assert!(
            super::MANIFEST
                .permissions
                .iter()
                .all(|p| p.starts_with("builds:"))
        );
    }

    #[test]
    fn every_route_runs_a_described_action_and_takes_no_unknown_field() {
        let actions = super::actions::described();
        for action in &actions {
            assert_eq!(
                action.input_schema()["additionalProperties"],
                Value::Bool(false),
                "{}",
                action.name()
            );
            assert!(super::MANIFEST.permissions.contains(&action.permission()));
            assert!(
                super::http::ROUTES
                    .iter()
                    .any(|(_, _, n)| *n == action.name()),
                "{} has no route",
                action.name()
            );
        }
        let doc = serde_json::to_value(super::http::openapi(&actions).unwrap()).unwrap();
        for (method, path, name) in super::http::ROUTES {
            assert_eq!(
                doc["paths"][format!("/v1/builds{path}")][*method]["operationId"],
                *name,
                "{method} {path}"
            );
        }
    }

    #[test]
    fn settings_name_a_placement() {
        assert!(super::settings(&serde_json::json!({ "placement": "own" })).is_ok());
        assert!(super::settings(&serde_json::json!({ "registry": "local" })).is_ok());
        assert!(super::settings(&serde_json::json!({ "other": 1 })).is_err());
    }
}
