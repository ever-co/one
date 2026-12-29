//! `accounts` — connected accounts (spec 081 / H60): the platform's side.
//!
//! A person connects an account they already have at a cloud provider or at another platform.
//! Providers are plugins (`account-fake`, cloud plugins with the `inventory` capability, platform
//! account plugins) that register into [`ever_one_account_api::AccountProviders`]; this plugin
//! knows none by name and owns everything else:
//!
//! - **Connections** (`p_accounts.connections`, ids `acc_…`): `accounts.connect` verifies the
//!   credential and probes what it can read **before anything is saved** (a refused credential
//!   writes nothing), keeps the credential in the configured secrets backend at the connection's
//!   own address (`<workspace>/acc_…/_/<field>`: setting `credential_backend`, default `ever`,
//!   checked at boot), and asks discovery for the first scan. No row, event, audit entry, log
//!   line or answer holds a credential value: they name the backend and the field names.
//! - **Verification**: `accounts.verify` and the nightly `accounts.verify_all` mark a connection
//!   `ok`, `degraded` (it reads less than before) or `revoked` (the provider refused it; scans
//!   stop and the person who connected it is told).
//! - **Scans** ([`scan`]): each provider's accounts are a discovery source `account.<provider>`;
//!   this plugin installs the scan itself into [`ever_one_account_api::AccountScans`]: read calls
//!   only, paged, within half the provider's hourly budget per connection, honouring
//!   `Retry-After`; objects become items through each kind's fact allow-list. `accounts.scan`
//!   scans now (through `discovery.scan`, as the person).
//! - **Disconnect**: `accounts.disconnect` erases the credential (every version) and stops scans;
//!   what was found, adopted or imported stays.
//! - **Adopting a server** ([`adopt`]): `accounts.adopt_server` makes a `cloud.server` the account
//!   holds a `byo` server of the workspace through `compute.servers.create` (removing it never
//!   calls the provider), links the two (`p_accounts.server_links`, `asl_…`), and the program
//!   `accounts.adopt_watch` follows it until its agent links (`joined`) or 24 hours pass
//!   (`expired`). A joined server's item carries `one_node` from the next scan. Removing the
//!   server releases its link (`released`: when `compute` announces it, at the next scan, or when
//!   the machine is adopted again).
//! - **Imports** ([`imports`], `p_accounts.imports`, `aim_…`): `accounts.imports.plan` maps a
//!   project a connected account holds, or a platform's project file, through its importer
//!   ([`ever_one_importer_api::Importers`]) to the Git deploy flow's input and previews it with
//!   `deploy-flow.plan`; `accounts.imports.apply` plans again and has `deploy-flow.create` make it,
//!   as the person, with the variables' values held in memory only; a try that stopped before it
//!   recorded its flow is finished by the account that started it, from what the import kept. The
//!   flow's end settles the import (`applied`, `failed`). The source is only read.
//! - **Events** on topic `accounts:<workspace>` through the outbox, in the transaction of the
//!   write they announce, with an audit row: `accounts.connected`, `.verified`, `.degraded`,
//!   `.revoked`, `.disconnected`, `.server_adoption_started`, `.server_adopted`,
//!   `.server_adoption_expired`, `.server_released`, `.import_planned`, `.import_started`,
//!   `.import_applied`, `.import_failed`, `.import_discarded` (`id`, `provider`, `name`, `state`,
//!   `at`).
//! - **Lending a credential** ([`lend`]): this plugin installs the lender into
//!   [`ever_one_account_api::CredentialLender`]. The plugin a purpose names borrows a
//!   connection's credential for it (`compute` for `compute.cloud_account`), in its own workspace
//!   only, on behalf of the platform or of a principal that may read the workspace's connected
//!   accounts, from a connection that is `ok` or `degraded` and of the purpose's family; each lend
//!   writes one `accounts.lend` audit row (the borrower, the purpose, the provider, the field
//!   names) before the credential is handed over.
//!
//! Every action is on every surface: `/v1/actions` and MCP through the action registry, and the
//! routes under `/v1/accounts`. Permission tokens: `accounts:read` (viewers and up),
//! `accounts:connect` and `accounts:import` (admins and owners by default).
//!
//! Not in this build yet: OAuth connections.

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
mod adopt;
mod connect;
mod errors;
mod http;
mod ids;
mod imports;
mod jobs;
mod lend;
mod lookup;
mod preview;
mod scan;
mod store;

/// Tests only: the statements that change a connection's state, for the lend's e2e. It runs the
/// real ones, so a change here changes what the test holds.
#[cfg(feature = "testing")]
pub mod statements {
    /// `connect::revoke`'s `UPDATE` (`$1` the workspace, `$2` the connection).
    pub const REVOKE: &str = crate::connect::REVOKE;
    /// `accounts.disconnect`'s `UPDATE` (`$3` the account that disconnects).
    pub const DISCONNECT: &str = crate::connect::DISCONNECT;
}

/// Tests only: stop the next adoption of a machine of a connection after one of its steps
/// (`described`, `created`, `linked`, `ssh_set`), as if the process died there.
#[cfg(feature = "testing")]
pub mod crash {
    /// The next adoption of a machine of `connection` stops after the step named `step`.
    pub fn arm(connection: &str, step: &str) {
        crate::adopt::arm(connection, step);
    }
}

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use ever_one_account_api::{AccountProviders, AccountScans, CredentialLender};
use ever_one_db::PgPool;
use ever_one_http_api::{HttpSurface, TopicAccess, TopicRule};
use ever_one_plugin_api::{
    Action, ActionRegistry, Capability, CoreAccess, JobHandler, Migration, MigrationSet, Plugin,
    PluginContext, PluginError, PluginId, PluginManifest, PluginResult, ProgramDefinition,
    Registrar, Registration, Schedule,
};
use ever_one_resources_api::ObjectResolvers;
use ever_one_secrets_api::SecretsBackends;
use ever_one_tenancy::TenancyAuthorizer;
use serde::Deserialize;
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("accounts"),
    name: "Connected accounts",
    version: "0.1.0",
    description: "Connect an account you already have at a cloud provider or another platform, see what it holds, and keep its credential in a secrets backend.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::AssistantTool,
        Capability::McpTool,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::NotifySend,
        // A connection's credential is opened from its backend for each provider call.
        Capability::SecretsRead,
        // An adopted server's watch (`accounts.adopt_watch`).
        Capability::ProgramsRun,
    ],
    permissions: &["accounts:read", "accounts:connect", "accounts:import"],
    // The providers make the calls, each through its own allow-list.
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_113_210_000,
        name: "accounts",
        sql: include_str!("../migrations/20261113210000_accounts.sql"),
    },
    Migration {
        version: 20_261_114_100_000,
        name: "verify_claims",
        sql: include_str!("../migrations/20261114100000_verify_claims.sql"),
    },
    Migration {
        version: 20_261_114_200_000,
        name: "erase_tries",
        sql: include_str!("../migrations/20261114200000_erase_tries.sql"),
    },
    Migration {
        version: 20_261_114_210_000,
        name: "erase_failures",
        sql: include_str!("../migrations/20261114210000_erase_failures.sql"),
    },
    Migration {
        version: 20_261_122_100_000,
        name: "import_flows",
        sql: include_str!("../migrations/20261122100000_import_flows.sql"),
    },
    Migration {
        version: 20_261_122_110_000,
        name: "import_claims",
        sql: include_str!("../migrations/20261122110000_import_claims.sql"),
    },
];

/// The plugin's settings (`ONE_PLUGIN_CONFIG`, key `accounts`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Settings {
    /// The secrets backend credentials are kept in: one that reads back and addresses a slot
    /// (`ever`, `openbao`); checked when every plugin has started.
    pub(crate) credential_backend: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            credential_backend: ever_one_secrets_api::DEFAULT_BACKEND.to_owned(),
        }
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    let parsed: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if parsed.credential_backend.is_empty() || parsed.credential_backend.len() > 40 {
        return Err(PluginError::config(
            MANIFEST.id,
            "credential_backend names a secrets backend",
        ));
    }
    Ok(parsed)
}

/// Whether `backend` can hold connected accounts' credentials: it reads values back (a provider
/// call opens the credential), addresses a slot (each connection has its own address) and erases
/// a value with every version it kept (a disconnect leaves nothing behind; one that answers
/// `Unsupported` would leave versions, so it is refused here rather than found out at the first
/// disconnect).
///
/// # Errors
/// Why it cannot, as the boot error says it.
pub(crate) fn holds_credentials(
    backend: &dyn ever_one_secrets_api::SecretsBackend,
) -> Result<(), String> {
    if backend.readable() && backend.addresses_slots() && backend.erases_versions() {
        return Ok(());
    }
    Err(format!(
        "credential_backend `{}` cannot hold credentials: it must read values back, address a \
         slot and erase every version of a value (`ever` or `openbao` do)",
        backend.id()
    ))
}

/// What the plugin's parts share.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) providers: AccountProviders,
    pub(crate) previews: ever_one_account_api::InventoryPreviews,
    pub(crate) backends: SecretsBackends,
    pub(crate) actions: ActionRegistry,
    pub(crate) settings: Arc<Settings>,
    /// Starts the adoption watch (`None` where programs do not run: adopting is refused).
    pub(crate) starter: Option<ever_one_programs::Starter>,
    /// Whether an adopted server's agent is linked (`None`: never seen linked).
    pub(crate) targets: Option<ever_one_deploy_api::workload_target::TargetDirectory>,
    /// The importers (an installation without any refuses every import with `no_importer`).
    pub(crate) importers: ever_one_importer_api::Importers,
}

/// The plugin.
#[derive(Default)]
pub struct AccountsPlugin {
    deps: Arc<OnceLock<Deps>>,
}

impl AccountsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for AccountsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_accounts",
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
                "credential_backend": { "type": "string", "minLength": 1, "maxLength": 40,
                    "description": "The secrets backend connected accounts' credentials are kept in (default `ever`); it must read values back and address slots." }
            },
            "additionalProperties": false
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            providers: r.require::<AccountProviders>(MANIFEST.id)?,
            previews: r.require::<ever_one_account_api::InventoryPreviews>(MANIFEST.id)?,
            backends: r.require::<SecretsBackends>(MANIFEST.id)?,
            actions: r.require::<ActionRegistry>(MANIFEST.id)?,
            settings: Arc::new(settings(cx.config())?),
            starter: r.get::<ever_one_programs::Starter>(),
            targets: r.get::<ever_one_deploy_api::workload_target::TargetDirectory>(),
            importers: r
                .get::<ever_one_importer_api::Importers>()
                .unwrap_or_default(),
        };
        r.require::<AccountScans>(MANIFEST.id)?
            .install(Arc::new(scan::Scanner(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        r.require::<CredentialLender>(MANIFEST.id)?
            .install(Arc::new(lend::Lender(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let lookups = r.require::<ObjectResolvers>(MANIFEST.id)?;
        for prefix in [ids::CONNECTION, ids::SERVER_LINK, ids::IMPORT] {
            lookups
                .register(
                    prefix,
                    Arc::new(lookup::Lookup {
                        deps: deps.clone(),
                        prefix,
                    }),
                )
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    /// The credential backend must exist, read values back, address slots and erase every version
    /// of a value: checked once every plugin has started (the backends register at their own
    /// `init`, after this one's).
    async fn started(&self, cx: &PluginContext) -> PluginResult<()> {
        let wanted = settings(cx.config())?.credential_backend;
        let backends = cx.resources().require::<SecretsBackends>(MANIFEST.id)?;
        let Some(backend) = backends.get(&wanted) else {
            return Err(PluginError::config(
                MANIFEST.id,
                format!(
                    "credential_backend `{wanted}` is not a configured secrets backend (have: {})",
                    backends.ids().join(", ")
                ),
            ));
        };
        holds_credentials(backend.as_ref()).map_err(|why| PluginError::config(MANIFEST.id, why))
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
                    Arc::new(jobs::VerifyAll(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(jobs::Prune(d.clone())) as Arc<dyn JobHandler>,
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        jobs::schedules()
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        &[CoreAccess::RateLimits, CoreAccess::Programs]
    }

    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        vec![ever_one_programs::contribute(adopt::AdoptWatch(Arc::new(
            adopt::Live(self.deps.clone()),
        )))]
    }

    /// `compute`'s target announcements (a removed adopted server's link is released) and the
    /// deploy flow's ends (an import is `applied` or `failed`).
    fn event_consumers(&self) -> Vec<Arc<dyn ever_one_plugin_api::EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(adopt::TargetsChanged(d.clone()))
                        as Arc<dyn ever_one_plugin_api::EventConsumer>,
                    Arc::new(imports::FlowEnded(d.clone()))
                        as Arc<dyn ever_one_plugin_api::EventConsumer>,
                ]
            })
            .unwrap_or_default()
    }
}

impl HttpSurface for AccountsPlugin {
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
            prefix: "accounts:",
            access: TopicAccess::Workspace {
                permission: "accounts:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("accounts.connected", store::EVENT_FIELDS),
            ("accounts.verified", store::EVENT_FIELDS),
            ("accounts.degraded", store::EVENT_FIELDS),
            ("accounts.revoked", store::EVENT_FIELDS),
            ("accounts.disconnected", store::EVENT_FIELDS),
            ("accounts.erase_failing", store::EVENT_FIELDS),
            ("accounts.server_adoption_started", store::EVENT_FIELDS),
            ("accounts.server_adopted", store::EVENT_FIELDS),
            ("accounts.server_adoption_expired", store::EVENT_FIELDS),
            ("accounts.server_released", store::EVENT_FIELDS),
            ("accounts.import_planned", store::EVENT_FIELDS),
            ("accounts.import_started", store::EVENT_FIELDS),
            ("accounts.import_applied", store::EVENT_FIELDS),
            ("accounts.import_failed", store::EVENT_FIELDS),
            ("accounts.import_discarded", store::EVENT_FIELDS),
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
                .all(|m| m.sql.contains("p_accounts."))
        );
        assert!(
            super::MANIFEST
                .permissions
                .iter()
                .all(|p| p.starts_with("accounts:"))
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
            assert!(action.name().starts_with("accounts."), "{}", action.name());
            assert!(
                super::MANIFEST.permissions.contains(&action.permission()),
                "{} needs an undeclared permission",
                action.name()
            );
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
            let full = if *path == "/" {
                "/v1/accounts".to_owned()
            } else {
                format!("/v1/accounts{path}")
            };
            assert_eq!(
                doc["paths"][full][*method]["operationId"], *name,
                "{method} {path}"
            );
        }
        // Reads never change anything; changes need `accounts:connect`.
        for action in &actions {
            if action.permission() == "accounts:read" {
                assert!(!action.destructive(), "{}", action.name());
            }
        }
    }

    #[test]
    fn the_topic_carries_names_and_states_never_a_credential() {
        use ever_one_http_api::HttpSurface;
        let plugin = super::AccountsPlugin::new();
        let fields = plugin.event_fields();
        assert_eq!(fields.len(), super::store::EVENTS.len());
        for (event, allowed) in fields {
            assert!(super::store::EVENTS.contains(event));
            for forbidden in ["fields", "credential", "token", "value", "last_error"] {
                assert!(!allowed.contains(&forbidden), "{event} carries {forbidden}");
            }
            assert!(allowed.contains(&"id"), "control: the id is shown");
        }
    }

    #[test]
    fn settings_are_checked_at_boot() {
        assert_eq!(
            super::settings(&Value::Null).unwrap().credential_backend,
            "ever"
        );
        assert!(super::settings(&json!({ "credential_backend": "openbao" })).is_ok());
        assert!(super::settings(&json!({ "credential_backend": "" })).is_err());
        assert!(super::settings(&json!({ "surprise": 1 })).is_err());
    }

    /// A backend with the abilities a test gives it; it holds nothing.
    struct Shaped {
        readable: bool,
        slots: bool,
        erases: bool,
    }

    #[async_trait::async_trait]
    impl ever_one_secrets_api::SecretsBackend for Shaped {
        fn id(&self) -> &'static str {
            "shaped"
        }
        fn readable(&self) -> bool {
            self.readable
        }
        fn addresses_slots(&self) -> bool {
            self.slots
        }
        fn erases_versions(&self) -> bool {
            self.erases
        }
        async fn list(
            &self,
            _target: &ever_one_secrets_api::SecretTarget,
            _environment: Option<&str>,
        ) -> Result<Vec<ever_one_secrets_api::SecretMeta>, ever_one_secrets_api::SecretsError>
        {
            Ok(Vec::new())
        }
        async fn set(
            &self,
            _target: &ever_one_secrets_api::SecretTarget,
            _environment: &str,
            _name: &str,
            _value: &ever_one_secrets_api::SecretValue,
        ) -> Result<(), ever_one_secrets_api::SecretsError> {
            Ok(())
        }
        async fn delete(
            &self,
            _target: &ever_one_secrets_api::SecretTarget,
            _environment: &str,
            _name: &str,
        ) -> Result<bool, ever_one_secrets_api::SecretsError> {
            Ok(false)
        }
        async fn resolve(
            &self,
            _target: &ever_one_secrets_api::SecretTarget,
            _environment: &str,
            _names: &[String],
        ) -> Result<
            std::collections::BTreeMap<String, ever_one_secrets_api::SecretValue>,
            ever_one_secrets_api::SecretsError,
        > {
            Ok(std::collections::BTreeMap::new())
        }
    }

    /// A backend that cannot erase every version of a value (the contract's
    /// default `erase` answers `Unsupported`) is refused as the credential backend at boot, as one
    /// that cannot read back or address a slot is (control: one that does all three is taken).
    #[test]
    fn a_credential_backend_must_read_back_address_slots_and_erase_versions() {
        let shaped = |readable, slots, erases| Shaped {
            readable,
            slots,
            erases,
        };
        assert!(super::holds_credentials(&shaped(true, true, true)).is_ok());
        for (backend, missing) in [
            (shaped(true, true, false), "erase"),
            (shaped(false, true, true), "read back"),
            (shaped(true, false, true), "slots"),
        ] {
            let why = super::holds_credentials(&backend).unwrap_err();
            assert!(
                why.contains("credential_backend `shaped` cannot hold credentials"),
                "{missing}: {why}"
            );
        }
        // The contract's default `erase` is what such a backend answers.
        let unsupported =
            futures_util::FutureExt::now_or_never(ever_one_secrets_api::SecretsBackend::erase(
                &shaped(true, true, false),
                &super::connect::target(ever_one_core::WorkspaceId::new(), "acc_x"),
                ever_one_secrets_api::SLOT_ENVIRONMENT,
                "token",
            ))
            .unwrap();
        assert!(matches!(
            unsupported,
            Err(ever_one_secrets_api::SecretsError::Unsupported(_))
        ));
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
