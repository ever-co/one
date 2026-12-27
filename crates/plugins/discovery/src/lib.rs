//! `discovery` — discovery and adoption in place (spec 080 / H59): the platform's side.
//!
//! Ever One starts from what already runs. A **source** (a plugin that registers into the
//! [`ever_one_discovery_api::Sources`] slot: servers with the node agent, a fixture source,
//! later attached clusters and connected accounts) answers what runs at one of its places; this
//! plugin owns everything else, and knows no source by name:
//!
//! - **Scans** (`p_discovery.scans`): `discovery.scan` asks a source, outside any transaction,
//!   validates the answer ([`ever_one_discovery_api::Inventory::validate`]: bounds, shapes,
//!   recomputed fingerprints) and folds it in one transaction (`scan.rs`). One on-demand scan
//!   per place every 10 seconds (429), and a scheduled scan of each place every 15 minutes
//!   (`sweep.rs`).
//! - **The current inventory per place** (`p_discovery.items`) and its **history**
//!   (`p_discovery.item_events`): `found`, `changed` (naming the facts that changed), `gone` only
//!   after two scans in a row in which the reporting probe ran `ok`, `back` (`compare.rs`), and
//!   `noted`, a warning or critical note the item did not carry, or a certificate's note whose
//!   stage stepped down (`noted.rs`). A place's first scan records everything as found and tells
//!   nobody (`first_scan`).
//! - **Adoptions** (`p_discovery.adoptions`): `discovery.plan`, `discovery.adopt`,
//!   `discovery.release` (`adopt.rs`): a record that a found thing is the workspace's own. Effect
//!   none: nothing at the place changes; the place is only handed its new alias map, best effort.
//! - **Adopted resources** (decision 22): each adoption makes a resource of kind `adopted`
//!   (`ADOPTED`, registered into the resource model when it is present: a kind managed
//!   elsewhere, with no workload) in the project and environment the request names (default
//!   "Imported", made when missing, and `production`), through the resource model's `Resources`
//!   slot; a release removes it. Its id is the item's name in its place's alias map. A build
//!   without the resource model records adoptions only, and an adoption's id names it there.
//! - **Verbs in place** (`discovery.act`, `act.rs`): `status`, `logs`, `start`, `stop`, `restart`,
//!   `reload` on an adopted item, carried out by its source on exactly the adopted object, after
//!   the place was handed its alias map; audited with who asked.
//! - **The scan at first link** (`online.rs`): a place a source announces coming online (a
//!   server's agent linking) is scanned once, by `connect`.
//! - **The scan after a change** (`changes.rs`): a place whose source says what runs there
//!   changed (a server's agent saw its engine change) is scanned again, whole, by `change`:
//!   at once, then at most once per `change_interval_seconds`.
//! - **Events** on topic `discovery:<workspace>` through the outbox, in the transaction of the
//!   write they announce, with an audit row: `discovery.scan.finished`,
//!   `discovery.item.found|changed|gone|back|noted`, `discovery.adopted|released`, `discovery.acted`,
//!   `discovery.place_answered` (a place's answer to its alias map changed what it offers or which
//!   adoptions it refuses).
//! - **What a place offers** (`p_discovery.place_offers`): a place whose source takes its verbs
//!   from it (a server's agent) says on each scan and each answer to its alias map what it carries
//!   out in place now; the plan, every adoption's `verbs` and every act follow it, and an act it
//!   does not offer is refused before it is sent.
//!
//! Every action is on every surface: `/v1/actions` and MCP through the action registry (each
//! action says whether it only reads: the read actions, `discovery.plan` and `discovery.inspect`
//! are MCP read-only tools; `discovery.release` and `discovery.act` are destructive and never
//! read-only), the routes under `/v1/discovery`, and the CLI (`ever-one
//! discover|adopt|adoptions|release|adopted`); the console page is the `discovery` console
//! plugin. Permission tokens: `discovery:read` (viewers and up), `discovery:scan`,
//! `discovery:adopt`, `discovery:operate` (admins and owners by default; a custom role can grant
//! them).
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

mod act;
mod actions;
mod adopt;
mod changes;
mod compare;
mod errors;
mod http;
mod ids;
mod noted;
mod notices;
mod online;
mod scan;
mod store;
mod sweep;
mod triggers;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use ever_one_db::PgPool;
use ever_one_discovery_api::{ItemKinds, Sources};
use ever_one_http_api::{HttpSurface, TopicAccess, TopicRule};
use ever_one_plugin_api::{
    Action, Capability, EventConsumer, JobHandler, Migration, MigrationSet, Plugin, PluginContext,
    PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_project_registry_api::ProjectDirectory;
use ever_one_resources_api::ResourceKinds;
use ever_one_resources_api::kinds::KindRegistration;
use ever_one_resources_api::slots::ResourceCatalog;
use ever_one_tenancy::TenancyAuthorizer;
use serde::Deserialize;
use serde_json::Value;

/// The plugin's id: the owner of the `adopted` resource kind in the resource model.
pub(crate) const PLUGIN: &str = "discovery";

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new(PLUGIN),
    name: "Discovery",
    version: "0.1.0",
    description: "See what already runs on your servers, clusters and accounts, and adopt it where it is without changing it.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::AssistantTool,
        Capability::McpTool,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
    ],
    // `read` is a viewer's verb; scanning, adopting and operating adopted things are for admins
    // and owners unless a custom role grants them. `operate` is declared now for the verbs on
    // adopted items (spec 080).
    permissions: &[
        "discovery:read",
        "discovery:scan",
        "discovery:adopt",
        "discovery:operate",
    ],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_113_140_000,
        name: "discovery",
        sql: include_str!("../migrations/20261113140000_discovery.sql"),
    },
    Migration {
        version: 20_261_114_120_000,
        name: "adoptions_resource",
        sql: include_str!("../migrations/20261114120000_adoptions_resource.sql"),
    },
    Migration {
        version: 20_261_115_120_000,
        name: "place_offers",
        sql: include_str!("../migrations/20261115120000_place_offers.sql"),
    },
    Migration {
        version: 20_261_121_120_000,
        name: "place_offers_unlogged",
        sql: include_str!("../migrations/20261121120000_place_offers_unlogged.sql"),
    },
    Migration {
        version: 20_261_123_120_000,
        name: "scan_digest",
        sql: include_str!("../migrations/20261123120000_scan_digest.sql"),
    },
    Migration {
        version: 20_261_128_120_000,
        name: "place_probes",
        sql: include_str!("../migrations/20261128120000_place_probes.sql"),
    },
    Migration {
        version: 20_261_128_130_000,
        name: "item_events_noted",
        sql: include_str!("../migrations/20261128130000_item_events_noted.sql"),
    },
    Migration {
        version: 20_261_128_130_100,
        name: "item_events_noted_valid",
        sql: include_str!("../migrations/20261128130100_item_events_noted_valid.sql"),
    },
    Migration {
        version: 20_261_201_100_000,
        name: "place_offers_unsigned",
        sql: include_str!("../migrations/20261201100000_place_offers_unsigned.sql"),
    },
];

/// The plugin's settings (`ONE_PLUGIN_CONFIG`, key `discovery`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Settings {
    /// Minutes between scheduled scans of a place (spec 080 decision 13: 1 to 1,440); 0 turns
    /// scheduled scans off.
    pub(crate) scan_period_minutes: u32,
    /// Seconds between two on-demand scans of one place (decision 29: 10). 0 lifts the limit, for
    /// tests and demos that scan in quick succession.
    pub(crate) on_demand_interval_seconds: u64,
    /// Seconds an adoption may take before it gives up and removes the resources it made: 1 to
    /// [`adopt::LONGEST_ADOPT_DEADLINE`], default [`adopt::ADOPT_DEADLINE`].
    pub(crate) adopt_deadline_seconds: u64,
    /// Seconds a scan's answer waits for its place to be free before it is stored: an adoption of
    /// the place that began after the scan holds it until the adoption ends; past this wait the
    /// scan is closed as failed (`adoption_under_way`) and nothing is stored. 1 to
    /// [`scan::LONGEST_SCAN_LOCK_WAIT`], default [`scan::SCAN_LOCK_WAIT`].
    pub(crate) scan_lock_wait_seconds: u64,
    /// How many adoptions one team may have under way at once: 1 to
    /// [`adopt::MOST_ADOPTIONS_PER_WORKSPACE`], default [`adopt::ADOPTIONS_PER_WORKSPACE`]. One
    /// more is refused at once, retryable.
    pub(crate) adoptions_per_workspace: usize,
    /// How many adoptions this server may have under way at once, all teams together: 1 to
    /// [`adopt::MOST_ADOPTIONS_AT_ONCE`], default [`adopt::ADOPTIONS_AT_ONCE`], and never more
    /// than a third of the database pool ([`adopt::adoptions_at_once`]).
    pub(crate) adoptions_at_once: usize,
    /// Whether a place whose source said that what runs there changed is scanned again (spec
    /// 080): on by default. Off, the places keep their scheduled scans.
    pub(crate) scan_on_change: bool,
    /// Seconds a place's scans after a change keep apart at first: 1 to
    /// [`changes::LONGEST_CHANGE_INTERVAL`], default [`changes::CHANGE_INTERVAL`]. A storm of
    /// changes is at most one scan per window; the window doubles while the place keeps
    /// changing, up to the scan period.
    pub(crate) change_interval_seconds: u64,
}

impl Settings {
    /// How long an adoption may take.
    pub(crate) const fn adopt_deadline(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.adopt_deadline_seconds)
    }

    /// The window a place's scans after a change keep apart.
    pub(crate) const fn change_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.change_interval_seconds)
    }

    /// How long a scan's answer waits for its place.
    pub(crate) const fn scan_lock_wait(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.scan_lock_wait_seconds)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            scan_period_minutes: 15,
            on_demand_interval_seconds: 10,
            adopt_deadline_seconds: adopt::ADOPT_DEADLINE.as_secs(),
            scan_lock_wait_seconds: scan::SCAN_LOCK_WAIT.as_secs(),
            adoptions_per_workspace: adopt::ADOPTIONS_PER_WORKSPACE,
            adoptions_at_once: adopt::ADOPTIONS_AT_ONCE,
            scan_on_change: true,
            change_interval_seconds: changes::CHANGE_INTERVAL.as_secs(),
        }
    }
}

/// Listens on the changes slot with `listener` when `on` (`scan_on_change`). Off, nobody
/// listens, so a source does no work for a change. `false` when another
/// listener holds the slot; refused through a copy not bound to this plugin.
fn listen_for_changes(
    slot: &ever_one_discovery_api::Changes,
    on: bool,
    listener: impl FnOnce() -> Arc<dyn ever_one_discovery_api::ChangeListener>,
) -> Result<bool, ever_one_core::OneError> {
    if !on {
        return Ok(true);
    }
    slot.listen(listener())
}

fn settings(config: &Value) -> PluginResult<Settings> {
    let parsed: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if parsed.scan_period_minutes > 1_440
        || parsed.on_demand_interval_seconds > 3_600
        || !(1..=adopt::LONGEST_ADOPT_DEADLINE.as_secs()).contains(&parsed.adopt_deadline_seconds)
        || !(1..=scan::LONGEST_SCAN_LOCK_WAIT.as_secs()).contains(&parsed.scan_lock_wait_seconds)
        || !(1..=adopt::MOST_ADOPTIONS_PER_WORKSPACE).contains(&parsed.adoptions_per_workspace)
        || !(1..=adopt::MOST_ADOPTIONS_AT_ONCE).contains(&parsed.adoptions_at_once)
        || !(1..=changes::LONGEST_CHANGE_INTERVAL.as_secs())
            .contains(&parsed.change_interval_seconds)
    {
        return Err(PluginError::config(
            MANIFEST.id,
            format!(
                "scan_period_minutes is 0 (off) to 1440, on_demand_interval_seconds 0 to 3600, \
                 adopt_deadline_seconds 1 to {}, scan_lock_wait_seconds 1 to {}, \
                 adoptions_per_workspace 1 to {}, adoptions_at_once 1 to {}, and \
                 change_interval_seconds 1 to {}",
                adopt::LONGEST_ADOPT_DEADLINE.as_secs(),
                scan::LONGEST_SCAN_LOCK_WAIT.as_secs(),
                adopt::MOST_ADOPTIONS_PER_WORKSPACE,
                adopt::MOST_ADOPTIONS_AT_ONCE,
                changes::LONGEST_CHANGE_INTERVAL.as_secs()
            ),
        ));
    }
    Ok(parsed)
}

/// What the plugin's parts share.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) sources: Sources,
    pub(crate) kinds: ItemKinds,
    pub(crate) settings: Arc<Settings>,
    /// One lock per place: map hand-overs and acts at a place in order.
    pub(crate) locks: act::PlaceLocks,
    /// The adoptions under way in this process, per team and in all.
    pub(crate) in_flight: adopt::InFlight,
    /// The resource model's slot (spec 022 / H01; the `resources` plugin fills it): an adopted
    /// item becomes a resource of kind `adopted` (decision 22). Empty, adoptions are records only.
    pub(crate) resources: ever_one_resources_api::Resources,
    /// Where the project an adopted item goes to is found, or made ("Imported").
    pub(crate) projects: ProjectDirectory,
    /// The resource model's kinds: an adopted item's resource is checked against the `adopted`
    /// kind before anything is made. Empty without the resource model.
    pub(crate) resource_kinds: ResourceKinds,
    /// The resource model's read side: the environment an adoption names is checked before
    /// anything is made.
    pub(crate) catalog: ResourceCatalog,
}

/// The resource kind an adopted item becomes (spec 080 decision 22): the reference to what was
/// found, and no workload; the item keeps running where it is.
pub(crate) const ADOPTED_KIND: &str = "adopted";

/// The spec of an `adopted` resource: which item of which place it stands for.
const ADOPTED_SCHEMA: &str = r#"{
  "type": "object",
  "additionalProperties": false,
  "required": ["source_kind", "source_id", "item_key"],
  "properties": {
    "source_kind": { "type": "string", "minLength": 1, "maxLength": 64,
                     "description": "The kind of place it was found at (node, kubernetes, …)." },
    "source_id": { "type": "string", "minLength": 1, "maxLength": 200,
                   "description": "The place's id at its source." },
    "item_key": { "type": "string", "minLength": 1, "maxLength": 300,
                  "description": "The found item's key at that place (`<kind>:<name>`)." }
  }
}"#;

/// The `adopted` kind (decision 22), registered into the resource model when it is present.
pub(crate) const ADOPTED: KindRegistration = KindRegistration::new(
    ADOPTED_KIND,
    ADOPTED_SCHEMA,
    ever_one_resources_api::kinds::no_workload,
)
.with_console_component("discovery.adopted")
.managed_elsewhere(PLUGIN);

/// The plugin.
#[derive(Default)]
pub struct DiscoveryPlugin {
    deps: Arc<OnceLock<Deps>>,
}

impl DiscoveryPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for DiscoveryPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_discovery",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "scan_period_minutes": { "type": "integer", "minimum": 0, "maximum": 1440,
                    "description": "Minutes between scheduled scans of a place (default 15; 0 = off)." },
                "on_demand_interval_seconds": { "type": "integer", "minimum": 0, "maximum": 3600,
                    "description": "Seconds between two on-demand scans of one place (default 10)." },
                "adopt_deadline_seconds": { "type": "integer", "minimum": 1,
                    "maximum": adopt::LONGEST_ADOPT_DEADLINE.as_secs(),
                    "description": "Seconds an adoption may take before it gives up and removes \
                                    the resources it made (default 600)." },
                "scan_lock_wait_seconds": { "type": "integer", "minimum": 1,
                    "maximum": scan::LONGEST_SCAN_LOCK_WAIT.as_secs(),
                    "description": "Seconds a scan's answer waits for its place while the place \
                                    is being adopted, before the scan is closed as failed and \
                                    nothing is stored (default 10)." },
                "adoptions_per_workspace": { "type": "integer", "minimum": 1,
                    "maximum": adopt::MOST_ADOPTIONS_PER_WORKSPACE,
                    "description": "How many adoptions one team may have under way at once; one \
                                    more is refused at once and may be asked again (default 2)." },
                "adoptions_at_once": { "type": "integer", "minimum": 1,
                    "maximum": adopt::MOST_ADOPTIONS_AT_ONCE,
                    "description": "How many adoptions this server may have under way at once, \
                                    all teams together, and never more than a third of the \
                                    database pool; one more is refused at once and may be asked \
                                    again (default 4)." },
                "scan_on_change": { "type": "boolean",
                    "description": "Whether a place whose source says that what runs there \
                                    changed (a server's agent saw its container engine change) \
                                    is scanned again, whole (default true)." },
                "change_interval_seconds": { "type": "integer", "minimum": 1,
                    "maximum": changes::LONGEST_CHANGE_INTERVAL.as_secs(),
                    "description": "Seconds a place's scans after a change keep apart at \
                                    first: a storm of changes is at most one scan per window, \
                                    and the window doubles while the place keeps changing, up \
                                    to the scan period (default 30)." }
            },
            "additionalProperties": false
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        // The resource model is optional: without it (or without its slots), an adoption is a
        // record only.
        let resource_kinds = r.get::<ResourceKinds>();
        if let Some(kinds) = &resource_kinds {
            kinds
                .register(ADOPTED)
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // The workflow triggers `discovery.item.found` and `.gone` (spec 082), when the
        // server has the slot.
        if let Some(triggers) = r.get::<ever_one_flow_api::FlowTriggers>() {
            triggers::register(&triggers);
        }
        // The `discovery.*` events in the notification catalogue, when the server has the
        // slot.
        if let Some(events) = r.get::<ever_one_notify_api::NotifyEvents>() {
            notices::declare(&events).map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let pool = r.require::<PgPool>(MANIFEST.id)?;
        let settings = settings(cx.config())?;
        let pooled = pool.options().get_max_connections();
        let at_once = adopt::adoptions_at_once(settings.adoptions_at_once, pooled);
        if at_once < settings.adoptions_at_once {
            tracing::info!(
                set = settings.adoptions_at_once,
                at_once,
                "discovery: adoptions at once kept to a third of the database pool"
            );
        }
        let deps = Deps {
            in_flight: adopt::InFlight::new(settings.adoptions_per_workspace, at_once),
            pool,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            sources: r.require::<Sources>(MANIFEST.id)?,
            kinds: r.require::<ItemKinds>(MANIFEST.id)?,
            settings: Arc::new(settings),
            locks: act::PlaceLocks::default(),
            resources: r
                .get::<ever_one_resources_api::Resources>()
                .unwrap_or_default(),
            projects: r.get::<ProjectDirectory>().unwrap_or_default(),
            resource_kinds: resource_kinds.unwrap_or_default(),
            catalog: r.get::<ResourceCatalog>().unwrap_or_default(),
        };
        // A place whose source says it changed is scanned again, when the server has the
        // slot.
        if let Some(slot) = r.get::<ever_one_discovery_api::Changes>()
            && !listen_for_changes(&slot, deps.settings.scan_on_change, || {
                Arc::new(changes::Rescans::new(
                    deps.clone(),
                    changes::scans_at_once(pooled),
                ))
            })
            .map_err(|e| PluginError::init(MANIFEST.id, e))?
        {
            tracing::warn!("discovery: another listener holds the changes slot");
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

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(sweep::ScanDue(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(sweep::Retention(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(sweep::Orphans(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(online::ScanConnect(d.clone())) as Arc<dyn JobHandler>,
                ]
            })
            .unwrap_or_default()
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(online::PlacesOnline(d.clone())) as Arc<dyn EventConsumer>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        sweep::schedules()
    }
}

impl HttpSurface for DiscoveryPlugin {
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
        // Members of the workspace only (a viewer reads what was found; nobody else does).
        &[TopicRule {
            prefix: "discovery:",
            access: TopicAccess::Workspace {
                permission: "discovery:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("discovery.scan.finished", store::SCAN_FIELDS),
            ("discovery.item.found", store::ITEM_EVENT_FIELDS),
            ("discovery.item.changed", store::ITEM_EVENT_FIELDS),
            ("discovery.item.gone", store::ITEM_EVENT_FIELDS),
            ("discovery.item.back", store::ITEM_EVENT_FIELDS),
            ("discovery.item.noted", store::NOTED_EVENT_FIELDS),
            ("discovery.adopted", store::ADOPTION_FIELDS),
            ("discovery.released", store::ADOPTION_FIELDS),
            ("discovery.acted", store::ACTED_FIELDS),
            ("discovery.place_answered", store::PLACE_ANSWERED_FIELDS),
        ]
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        http::openapi(&actions::described())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    #[test]
    fn the_manifest_is_valid_and_owns_its_schema() {
        assert!(super::MANIFEST.id.is_valid());
        assert!(
            super::MIGRATIONS
                .iter()
                .all(|m| m.sql.contains("p_discovery."))
        );
        assert!(
            super::MANIFEST
                .permissions
                .iter()
                .all(|p| p.starts_with("discovery:"))
        );
    }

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
            assert!(action.name().starts_with("discovery."), "{}", action.name());
            assert!(
                super::MANIFEST.permissions.contains(&action.permission()),
                "{} needs an undeclared permission",
                action.name()
            );
        }
        let doc = serde_json::to_value(super::http::openapi(&actions).unwrap()).unwrap();
        for (method, path, name) in super::http::ROUTES {
            assert_eq!(
                doc["paths"][format!("/v1/discovery{path}")][*method]["operationId"],
                *name,
                "{method} {path}"
            );
        }
        for action in &actions {
            assert!(
                super::http::ROUTES
                    .iter()
                    .any(|(_, _, n)| *n == action.name()),
                "{} has no route",
                action.name()
            );
        }
    }

    #[test]
    fn reads_and_the_plan_are_read_only_and_only_a_release_is_destructive() {
        let actions = super::actions::described();
        let nature = |name: &str| {
            let action = actions.iter().find(|a| a.name() == name).unwrap();
            (action.read_only(), action.destructive())
        };
        for read in [
            "discovery.sources",
            "discovery.scans.list",
            "discovery.scans.get",
            "discovery.items.list",
            "discovery.items.get",
            "discovery.adoptions.list",
        ] {
            assert_eq!(nature(read), (true, false), "{read}");
        }
        // The plan needs `discovery:adopt` and still only reads (the MCP preset's hint).
        assert_eq!(nature("discovery.plan"), (true, false));
        // Controls: what records something is not read-only.
        assert_eq!(nature("discovery.scan"), (false, false));
        assert_eq!(nature("discovery.adopt"), (false, false));
        assert_eq!(nature("discovery.release"), (false, true));
        // Operating in place: reading is read-only, changing never is, on any surface.
        assert_eq!(nature("discovery.inspect"), (true, false));
        assert_eq!(nature("discovery.act"), (false, true));
        // Every action that needs only `discovery:read` is read-only.
        for action in &actions {
            if action.permission() == "discovery:read" {
                assert!(action.read_only(), "{}", action.name());
            }
        }
    }

    #[test]
    fn no_action_offers_a_change_behind_a_read_permission() {
        use ever_one_discovery_api::Verb;
        let actions = super::actions::described();
        let mut verbs_seen = 0;
        for action in &actions {
            let Some(verbs) = action.input_schema()["properties"]["verb"]["enum"]
                .as_array()
                .cloned()
            else {
                continue;
            };
            verbs_seen += 1;
            let changes = verbs
                .iter()
                .filter_map(|v| v.as_str().and_then(Verb::parse))
                .any(|v| !v.read_only());
            if action.permission().ends_with(":read") {
                assert!(
                    !changes && !action.destructive(),
                    "{} is a read and offers a change",
                    action.name()
                );
            } else {
                assert!(changes && action.destructive(), "{}", action.name());
                assert_eq!(
                    action.permission(),
                    "discovery:operate",
                    "{}",
                    action.name()
                );
            }
        }
        assert_eq!(
            verbs_seen, 2,
            "control: `discovery.inspect` and `discovery.act`"
        );
    }

    #[test]
    fn the_topic_carries_names_and_counts_never_facts() {
        use ever_one_http_api::HttpSurface;
        let plugin = super::DiscoveryPlugin::new();
        let fields = plugin.event_fields();
        assert_eq!(fields.len(), 10, "every event type has an allow-list");
        // A `noted` carries what is noted in words and the note's code and days, never the notes.
        assert!(
            fields
                .iter()
                .any(|(event, _)| *event == "discovery.item.noted")
        );
        for (event, allowed) in fields {
            for forbidden in ["attrs", "links", "notes", "fingerprint", "error", "probes"] {
                assert!(!allowed.contains(&forbidden), "{event} carries {forbidden}");
            }
        }
        // Control: the allow-list is what the topic shows, so it must name the event's id.
        assert!(fields.iter().all(|(_, allowed)| allowed.contains(&"id")));
    }

    /// The `adopted` kind registers (its schema compiles fail-closed), is managed
    /// elsewhere, and takes exactly the reference to what was found.
    #[test]
    fn the_adopted_kind_is_a_reference_with_no_workload() {
        let kinds = ever_one_resources_api::ResourceKinds::new();
        kinds.register(super::ADOPTED).unwrap();
        assert!(kinds.is_managed_elsewhere(super::ADOPTED_KIND));
        // Its owner is this plugin, by its manifest id: the resource model refuses any other.
        assert_eq!(kinds.owner_of(super::ADOPTED_KIND), Some(super::PLUGIN));
        assert_eq!(
            super::MANIFEST.id,
            ever_one_plugin_api::PluginId::new(super::PLUGIN)
        );
        let good = json!({ "source_kind": "node", "source_id": "tgt_1", "item_key": "unit:x" });
        assert_eq!(
            kinds.validate("adopted", &good),
            Some(Vec::new()),
            "control"
        );
        for bad in [
            json!({ "source_kind": "node", "source_id": "tgt_1" }),
            json!({ "source_kind": "node", "source_id": "tgt_1", "item_key": "unit:x", "image": "x" }),
            json!({ "source_kind": "", "source_id": "tgt_1", "item_key": "unit:x" }),
        ] {
            assert!(
                !kinds.validate("adopted", &bad).unwrap().is_empty(),
                "{bad}"
            );
        }
    }

    #[test]
    fn settings_are_checked_at_boot() {
        assert!(super::settings(&Value::Null).is_ok());
        assert_eq!(
            super::settings(&Value::Null).unwrap().scan_period_minutes,
            15
        );
        assert!(super::settings(&json!({ "scan_period_minutes": 0 })).is_ok());
        assert!(super::settings(&json!({ "scan_period_minutes": 1441 })).is_err());
        assert!(super::settings(&json!({ "on_demand_interval_seconds": 0 })).is_ok());
        assert!(super::settings(&json!({ "surprise": 1 })).is_err());
        // An adoption's deadline: 1 second to 15 minutes.
        assert_eq!(
            super::settings(&Value::Null).unwrap().adopt_deadline(),
            crate::adopt::ADOPT_DEADLINE
        );
        assert!(super::settings(&json!({ "adopt_deadline_seconds": 1 })).is_ok());
        assert!(super::settings(&json!({ "adopt_deadline_seconds": 900 })).is_ok());
        assert!(super::settings(&json!({ "adopt_deadline_seconds": 0 })).is_err());
        assert!(super::settings(&json!({ "adopt_deadline_seconds": 901 })).is_err());
        // How long a scan's answer waits for its place.
        assert_eq!(
            super::settings(&Value::Null).unwrap().scan_lock_wait(),
            crate::scan::SCAN_LOCK_WAIT
        );
        assert!(super::settings(&json!({ "scan_lock_wait_seconds": 1 })).is_ok());
        assert!(super::settings(&json!({ "scan_lock_wait_seconds": 60 })).is_ok());
        assert!(super::settings(&json!({ "scan_lock_wait_seconds": 0 })).is_err());
        assert!(super::settings(&json!({ "scan_lock_wait_seconds": 61 })).is_err());
        // How many adoptions may be under way at once.
        let defaults = super::settings(&Value::Null).unwrap();
        assert_eq!(
            (defaults.adoptions_per_workspace, defaults.adoptions_at_once),
            (2, 4)
        );
        for (name, most) in [
            (
                "adoptions_per_workspace",
                crate::adopt::MOST_ADOPTIONS_PER_WORKSPACE,
            ),
            ("adoptions_at_once", crate::adopt::MOST_ADOPTIONS_AT_ONCE),
        ] {
            assert!(super::settings(&json!({ name: 1 })).is_ok(), "{name}");
            assert!(super::settings(&json!({ name: most })).is_ok(), "{name}");
            assert!(super::settings(&json!({ name: 0 })).is_err(), "{name}");
            assert!(
                super::settings(&json!({ name: most + 1 })).is_err(),
                "{name}"
            );
        }
        // The scan after a change: on, 30 s apart, 1 s to an hour; off is a setting.
        assert!(defaults.scan_on_change);
        assert_eq!(defaults.change_interval(), crate::changes::CHANGE_INTERVAL);
        assert_eq!(crate::changes::CHANGE_INTERVAL.as_secs(), 30);
        assert!(
            !super::settings(&json!({ "scan_on_change": false }))
                .unwrap()
                .scan_on_change
        );
        assert!(super::settings(&json!({ "change_interval_seconds": 1 })).is_ok());
        assert!(super::settings(&json!({ "change_interval_seconds": 3600 })).is_ok());
        assert!(super::settings(&json!({ "change_interval_seconds": 0 })).is_err());
        assert!(super::settings(&json!({ "change_interval_seconds": 3601 })).is_err());
    }

    /// With `scan_on_change: false` the plugin does not listen, so a source
    /// that checks `Changes::listening` does no work for a change.
    #[test]
    fn changes_are_listened_to_only_when_they_are_scanned() {
        use std::sync::Arc;

        use ever_one_discovery_api::{ChangeListener, Changes, PlaceChanged};

        struct Deaf;
        impl ChangeListener for Deaf {
            fn changed(&self, _: PlaceChanged) {}
        }

        let slot = Changes::new();
        assert!(super::listen_for_changes(&slot, false, || Arc::new(Deaf)).unwrap());
        assert!(!slot.listening(), "off: nobody listens");
        assert!(super::listen_for_changes(&slot, true, || Arc::new(Deaf)).unwrap());
        assert!(slot.listening(), "on: the plugin listens");
        assert!(
            !super::listen_for_changes(&slot, true, || Arc::new(Deaf)).unwrap(),
            "a second listener is refused"
        );
    }

    /// What the settings say about themselves (the boot error
    /// and the schema's descriptions) reads as one sentence each, without a run of spaces left by
    /// a line break. Control: the error names every setting it bounds.
    #[test]
    fn the_settings_texts_have_no_runs_of_spaces() {
        use ever_one_plugin_api::Plugin as _;
        let error = super::settings(&json!({ "scan_period_minutes": 1441 }))
            .unwrap_err()
            .to_string();
        assert!(!error.contains("  "), "{error}");
        for name in [
            "scan_period_minutes",
            "on_demand_interval_seconds",
            "adopt_deadline_seconds",
            "scan_lock_wait_seconds",
            "adoptions_per_workspace",
            "adoptions_at_once",
            "change_interval_seconds",
        ] {
            assert!(error.contains(name), "{error}");
        }
        let schema = super::DiscoveryPlugin::new().config_schema().unwrap();
        let properties = schema["properties"].as_object().unwrap();
        assert!(!properties.is_empty());
        // The schema names the change-scan settings, as it names every other (its additional
        // properties are refused).
        for name in ["scan_on_change", "change_interval_seconds"] {
            assert!(properties.contains_key(name), "{name}");
        }
        for (name, property) in properties {
            let description = property["description"].as_str().unwrap();
            assert!(!description.contains("  "), "{name}: {description}");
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

    /// The kind check that allows `noted` is swapped `NOT VALID`, and the rows
    /// already there are validated by a later migration, in a transaction of its own (each
    /// migration is one), so the table's exclusive lock is never held through the read.
    #[test]
    fn the_noted_kind_check_is_validated_apart_from_its_swap() {
        let at = |name: &str| super::MIGRATIONS.iter().position(|m| m.name == name);
        let sql = |name: &str| at(name).map_or("", |i| super::MIGRATIONS[i].sql);
        let swap = sql("item_events_noted");
        assert!(swap.contains("ADD CONSTRAINT item_events_kind_check"));
        assert!(swap.contains("'noted')) NOT VALID;"), "{swap}");
        assert!(!swap.contains("VALIDATE CONSTRAINT"));
        assert!(
            sql("item_events_noted_valid").contains("VALIDATE CONSTRAINT item_events_kind_check;")
        );
        assert!(at("item_events_noted") < at("item_events_noted_valid"));
    }
}
