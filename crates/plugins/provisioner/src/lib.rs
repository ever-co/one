//! `provisioner` — the Provisioner API (spec 014; provisioning spec §2A).
//!
//! Callers (Ever Ops first, later Ever Apps hosting and Ever Zero agents) ask Ever One for machines
//! through the Provisioner API on the platform listener (mTLS, a client certificate per caller,
//! spec 014 decision 6); this plugin decides **where** a machine runs — the target allowed by the
//! tenant's and client's target policy — and drives that target's backend
//! through [`ever_one_provisioner_api::Provisioner`]. Backends are their own plugins
//! (`provisioner-k8s`, `provisioner-hetzner`, `provisioner-proxmox`) registered in the
//! [`ProvisionerBackends`] slot; this plugin never names one.
//!
//! **What is real (spec 015 machines v0):** caller registration, tenants, quotas and target policy
//! (Postgres, caller-scoped, versioned, audited; tenants named in the installation's static policy
//! file are config-managed), the targets a tenant may use, capacity and placement through the
//! shared policy engine, idempotency, and **machines v0**: `POST /v1/machines` and `/v1/batches`
//! create machines through the target's backend (an in-process driver; the enrollment token stays
//! in memory), `:start`, `:stop`, `:destroy` (never-enrolled machines; archive destroys and
//! `:hibernate` pass the export gate), machine and batch reads, jobs and the event stream.
//!
//! **Provisioner v1 (spec 018):** identity issuance (`:issue-identity` with the Instance CA,
//! the OpenBao role and volume key, a single-use Tailscale key; `:renew-identity`,
//! `:rotate-identity`, `:revoke`), `machine.ready` and batch readiness, `:hibernate` (behind the
//! export gate) and `:resume`, hibernate after 72 h, recovery that adopts a created server, the
//! reconciler, cost accrual, the cost report and the signed cost statement.
//!
//! **Export before destroy (spec 019):** exports into Ever One's archive bucket with Ever One's
//! own full verification, the real export gate (every backend), hand-over by re-encryption, legal
//! hold, the signed wipe and Ever One's own retention ([`exports`], [`wipe`], [`archive`]).
//! **What is not:** resize, snapshot, quarantine, egress, Hetzner rejoin and upgrade answer
//! `501 not_implemented` naming their epic (spec 018 §2.6); tenant-owned targets are not
//! offered.

#![allow(
    clippy::result_large_err,
    reason = "Problem is the platform API's one error body"
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod api;
pub(crate) mod archive;
pub mod bao;
pub mod cost;
pub(crate) mod exports;
pub(crate) mod identity;
pub(crate) mod jobs;
mod machines_api;
pub(crate) mod mstore;
pub(crate) mod reconcile;
mod static_policy;
mod store;
pub mod tailnet;
pub mod tailscale;
pub mod v1;
pub mod wipe;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use ever_one_db::PgPool;
use ever_one_http_api::HttpSurface;
use ever_one_platform_api::caller::valid_caller_name;
use ever_one_platform_api::policy::{
    PlatformTarget, known_residencies, platform_default, validate_policy,
};
use ever_one_platform_api::provisioner::TargetPolicy;
use ever_one_platform_api::server::json;
use ever_one_platform_api::{Code, Problem};
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration,
};
use ever_one_provisioner_api::{
    ExportGates, ProvisionError, Provisioner, ProvisionerBackends, TargetConfig,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;

pub use static_policy::StaticPolicy;
pub use store::QuotaDefaults;

/// A new id: `<prefix>_<ULID>` (PS §1: `mch_`, `pjob_`, `bat_`, `evt_`).
pub(crate) fn mint(prefix: &str) -> String {
    format!("{prefix}_{}", ulid::Ulid::new())
}

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("provisioner"),
    name: "Provisioner",
    version: "0.1.0",
    description: "The Provisioner API: tenants, quotas, target policy and machines on pluggable targets.",
    capabilities: &[Capability::DbOwnSchema, Capability::PlatformApi],
    permissions: &[],
    outbound_hosts: &["api.tailscale.com"],
    env: &["ONE_PROVISIONER_STATEMENT_KEY"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_024_100_000,
        name: "platform_tenants",
        sql: include_str!("../migrations/20261024100000_platform_tenants.sql"),
    },
    Migration {
        version: 20_261_025_100_000,
        name: "machines",
        sql: include_str!("../migrations/20261025100000_machines.sql"),
    },
    Migration {
        version: 20_261_025_300_000,
        name: "provisioner_v1",
        sql: include_str!("../migrations/20261025300000_provisioner_v1.sql"),
    },
    Migration {
        version: 20_261_026_100_000,
        name: "exports",
        sql: include_str!("../migrations/20261026100000_exports.sql"),
    },
];

/// A registered caller's settings (`provisioner.callers.<caller>`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallerSettings {
    /// Labels a `production` or `trial` machine must carry (Ever Ops: `["engagement"]`, PS §2B rule 1).
    #[serde(default)]
    pub required_labels: Vec<String>,
    /// The caller's public enrollment base its machines enroll at (PS §2A.1, §5.1; Ever Ops:
    /// `https://ops-instance.ever.co`, the default).
    #[serde(default)]
    pub runtime_api_public_url: Option<String>,
}

/// The machine driver's timings (`provisioner.driver`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DriverSettings {
    /// How often the driver polls a backend for a state (PS §3.5: 2 s).
    pub poll_ms: u64,
    /// How long a machine may take to run after `create` (PS §7.3 P4: 180 s; 300 with slack).
    pub running_timeout_s: u64,
}

impl Default for DriverSettings {
    fn default() -> Self {
        Self {
            poll_ms: 2000,
            running_timeout_s: 300,
        }
    }
}

impl DriverSettings {
    pub(crate) const fn poll(self) -> Duration {
        Duration::from_millis(self.poll_ms)
    }

    pub(crate) const fn running_timeout(self) -> Duration {
        Duration::from_secs(self.running_timeout_s)
    }
}

/// The plugin's settings (`ONE_PLUGIN_CONFIG["provisioner"]`, spec 014 decision 3).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The callers Ever One staff registered; any other caller gets `403`.
    #[serde(default)]
    pub callers: BTreeMap<String, CallerSettings>,
    /// The installation's platform targets.
    #[serde(default)]
    pub platform_targets: Vec<PlatformTarget>,
    /// The platform default policy (PS §2C).
    #[serde(default = "platform_default")]
    pub default_policy: TargetPolicy,
    /// A new tenant's quota.
    #[serde(default)]
    pub default_quota: QuotaDefaults,
    /// The installation-wide machine cap (`429 {scope: global}`).
    #[serde(default = "five_hundred")]
    pub global_max_machines: u32,
    /// `dev`, `stage` or `prod`: labels every resource (PS §1) and decides the PS §3.2 approval rule.
    #[serde(default = "dev")]
    pub env: String,
    /// Keep a machine whose provisioning failed (PS §7.3 `KEEP_FAILED_MACHINES`; `false` in prod).
    #[serde(default)]
    pub keep_failed_machines: bool,
    /// The driver's timings.
    #[serde(default)]
    pub driver: DriverSettings,
    /// A JSON file of static per-tenant policies (spec 015 decision 23).
    #[serde(default)]
    pub static_policy_file: Option<String>,
    /// The same, inline.
    #[serde(default)]
    pub static_policies: Vec<StaticPolicy>,
    /// The Instance CA (spec 018 decision 2).
    #[serde(default)]
    pub instance_ca: Option<v1::InstanceCaSettings>,
    /// The secrets backend (decision 4).
    #[serde(default)]
    pub bao: Option<v1::BaoSettings>,
    /// The tailnet (decision 5).
    #[serde(default)]
    pub tailnet: Option<v1::TailnetSettings>,
    /// Permits the `memory` bao and tailnet (tests, the local stack).
    #[serde(default)]
    pub allow_memory_identity: bool,
    /// The endpoints `:issue-identity` names.
    #[serde(default)]
    pub endpoints: v1::EndpointSettings,
    /// A stopped machine hibernates after this long (decision 11; 72 h).
    #[serde(default = "v1::hibernate_after")]
    pub hibernate_after_s: u64,
    /// How often the reconciler runs (decision 14; 5 min).
    #[serde(default = "v1::five_minutes")]
    pub reconcile_interval_s: u64,
    /// A provider resource with no row is an orphan after this long (decision 14; 30 min).
    #[serde(default = "v1::thirty_minutes")]
    pub orphan_grace_s: u64,
    /// How long the ready watcher waits after `:issue-identity` (decision 6; 5 min).
    #[serde(default = "v1::five_minutes")]
    pub ready_timeout_s: u64,
    /// How often cost is accrued (decision 15; 5 min).
    #[serde(default = "v1::five_minutes")]
    pub cost_accrue_interval_s: u64,
    /// How often jobs a dead process left are recovered (spec 015 decision 18; 1 min).
    #[serde(default = "v1::one_minute")]
    pub recover_interval_s: u64,
    /// EUR → USD for the cost report and statements (decision 16).
    #[serde(default)]
    pub fx_eur_usd: Option<rust_decimal::Decimal>,
    /// The variable holding the cost-statement key (base64 of a 32-byte seed); it signs wipe
    /// reports too (spec 019).
    #[serde(default = "v1::statement_key_env")]
    pub statement_key_env: String,
    /// The archive for workspace exports (spec 019); without it exports answer `501` and the export
    /// gate refuses everything.
    #[serde(default)]
    pub archive: Option<archive::ArchiveSettings>,
}

fn dev() -> String {
    "dev".to_owned()
}

const fn five_hundred() -> u32 {
    500
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            callers: BTreeMap::new(),
            platform_targets: Vec::new(),
            default_policy: platform_default(),
            default_quota: QuotaDefaults::default(),
            global_max_machines: five_hundred(),
            env: dev(),
            keep_failed_machines: false,
            driver: DriverSettings::default(),
            static_policy_file: None,
            static_policies: Vec::new(),
            instance_ca: None,
            bao: None,
            tailnet: None,
            allow_memory_identity: false,
            endpoints: v1::EndpointSettings::default(),
            hibernate_after_s: v1::hibernate_after(),
            reconcile_interval_s: v1::five_minutes(),
            orphan_grace_s: v1::thirty_minutes(),
            ready_timeout_s: v1::five_minutes(),
            cost_accrue_interval_s: v1::five_minutes(),
            recover_interval_s: v1::one_minute(),
            fx_eur_usd: None,
            statement_key_env: v1::statement_key_env(),
            archive: None,
        }
    }
}

impl Settings {
    /// Parses and checks the settings (`null` = the defaults).
    ///
    /// # Errors
    /// [`PluginError::Config`] naming what is wrong.
    pub fn parse(config: &Value) -> PluginResult<Self> {
        let settings: Self = if config.is_null() {
            Self::default()
        } else {
            serde_json::from_value(config.clone())
                .map_err(|e| PluginError::config(MANIFEST.id, e))?
        };
        for caller in settings.callers.keys() {
            if !valid_caller_name(caller) {
                return Err(PluginError::config(
                    MANIFEST.id,
                    format!("caller `{caller}` must match [a-z][a-z0-9-]{{0,31}}"),
                ));
            }
        }
        let mut ids = BTreeSet::new();
        for target in &settings.platform_targets {
            target
                .validate()
                .map_err(|e| PluginError::config(MANIFEST.id, e))?;
            if !ids.insert(target.target_id.clone()) {
                return Err(PluginError::config(
                    MANIFEST.id,
                    format!("target `{}` is listed twice", target.target_id),
                ));
            }
            if target.owner_tenant.is_some() {
                return Err(PluginError::config(
                    MANIFEST.id,
                    format!(
                        "platform target `{}` cannot have an owner tenant",
                        target.target_id
                    ),
                ));
            }
        }
        if settings.default_policy.layer.allowed_backends.is_none() {
            return Err(PluginError::config(
                MANIFEST.id,
                "default_policy.allowed_backends is required",
            ));
        }
        validate_policy(
            &settings.default_policy,
            &known_residencies(&settings.platform_targets),
        )
        .map_err(|e| PluginError::config(MANIFEST.id, format!("default_policy: {e}")))?;
        if !matches!(settings.env.as_str(), "dev" | "stage" | "prod") {
            return Err(PluginError::config(
                MANIFEST.id,
                "env must be dev, stage or prod",
            ));
        }
        if settings.driver.poll_ms == 0 || settings.driver.running_timeout_s == 0 {
            return Err(PluginError::config(
                MANIFEST.id,
                "driver.poll_ms and driver.running_timeout_s must be positive",
            ));
        }
        for (caller, c) in &settings.callers {
            if let Some(url) = &c.runtime_api_public_url
                && !url.starts_with("https://")
            {
                return Err(PluginError::config(
                    MANIFEST.id,
                    format!("callers.{caller}.runtime_api_public_url must be https"),
                ));
            }
        }
        v1::check(&settings).map_err(|e| PluginError::config(MANIFEST.id, e))?;
        if let Some(archive) = &settings.archive {
            archive
                .check()
                .map_err(|e| PluginError::config(MANIFEST.id, e))?;
        }
        // A bad static policy file fails the boot by name (spec 015 decision 23).
        static_policy::load(&settings)
            .and_then(|entries| static_policy::validate(&settings, &entries))
            .map_err(|e| PluginError::config(MANIFEST.id, e))?;
        Ok(settings)
    }
}

/// What a write answers: a status and a JSON body, or a problem.
pub(crate) type Outcome = Result<(StatusCode, Value), Problem>;

/// An operation run inside the idempotency transaction.
pub(crate) type Op = Box<
    dyn for<'c> FnOnce(&'c mut PgConnection) -> Pin<Box<dyn Future<Output = Outcome> + Send + 'c>>
        + Send,
>;

/// The running service.
pub(crate) struct Service {
    pub(crate) pool: PgPool,
    pub(crate) settings: Settings,
    pub(crate) backends: ProvisionerBackends,
    pub(crate) gates: ExportGates,
    pub(crate) residencies: BTreeSet<String>,
    last_prune: AtomicI64,
    built: Mutex<HashMap<String, Arc<dyn Provisioner>>>,
    slots: tokio::sync::Mutex<HashMap<(String, String), Arc<tokio::sync::Semaphore>>>,
    /// Work a request handed to the driver, released only once its transaction committed.
    pub(crate) handoff: Mutex<HashMap<String, Vec<jobs::Work>>>,
    /// The Instance CA, OpenBao and the tailnet (spec 018 §2.1).
    pub(crate) identity: v1::Identity,
    /// The gateway's inference cost (spec 018 decision 17).
    pub(crate) inference_costs: ever_one_provisioner_api::InferenceCostSources,
    /// The cost-statement key (decision 16).
    pub(crate) statement_key: cost::StatementKey,
    /// The archive for exports (spec 019).
    pub(crate) archive: Option<Arc<archive::Archive>>,
}

impl Service {
    /// A platform target by id.
    pub(crate) fn target(&self, id: &str) -> Option<&PlatformTarget> {
        self.settings
            .platform_targets
            .iter()
            .find(|t| t.target_id == id)
    }

    /// The backend of one target, built once per process through its plugin's factory (PS §3.1).
    pub(crate) fn backend_for(
        &self,
        target_id: &str,
    ) -> Result<Arc<dyn Provisioner>, ProvisionError> {
        if let Some(b) = self
            .built
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(target_id)
        {
            return Ok(b.clone());
        }
        let target = self
            .target(target_id)
            .ok_or_else(|| ProvisionError::NotFound(format!("target {target_id}")))?;
        let registration = self.backends.get(&target.backend).ok_or_else(|| {
            ProvisionError::NotImplemented(format!("the {} backend is not enabled", target.backend))
        })?;
        let mut config = match &target.config {
            serde_json::Value::Object(o) => o.clone(),
            _ => serde_json::Map::new(),
        };
        config
            .entry("env")
            .or_insert_with(|| json!(self.settings.env));
        config
            .entry("locations")
            .or_insert_with(|| json!(target.locations));
        config
            .entry("cost_model")
            .or_insert_with(|| json!(target.cost_model));
        let backend = registration.factory.for_target(&TargetConfig {
            target_id: target.target_id.clone(),
            config: serde_json::Value::Object(config),
            credentials: None,
        })?;
        self.built
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(target_id.to_owned(), backend.clone());
        Ok(backend)
    }

    /// The caller's public enrollment base (PS §5.1 `platform_url`).
    pub(crate) fn runtime_api_url(&self, caller: &str) -> String {
        self.caller(caller)
            .and_then(|c| c.runtime_api_public_url.clone())
            .unwrap_or_else(|| "https://ops-instance.ever.co".to_owned())
    }

    /// A permit of the tenant's `max_concurrent_provisioning` (PS §9.2): a batch runs in waves.
    pub(crate) async fn slot(
        &self,
        caller: &str,
        tenant: &str,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let limit = match self.pool.acquire().await {
            Ok(mut c) => store::quota(&mut c, caller, tenant)
                .await
                .ok()
                .flatten()
                .map_or(3, |q| q.max_concurrent_provisioning.max(1)),
            Err(_) => 3,
        };
        let semaphore = {
            let mut slots = self.slots.lock().await;
            slots
                .entry((caller.to_owned(), tenant.to_owned()))
                .or_insert_with(|| {
                    Arc::new(tokio::sync::Semaphore::new(
                        usize::try_from(limit).unwrap_or(3),
                    ))
                })
                .clone()
        };
        semaphore.acquire_owned().await.ok()
    }

    /// Queues work under a request's nonce; [`Self::release`] starts it after the commit.
    pub(crate) fn hand_off(&self, nonce: &str, work: jobs::Work) {
        self.handoff
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(nonce.to_owned())
            .or_default()
            .push(work);
    }

    /// Hands work to the driver once the request that queued it has committed.
    pub(crate) fn release(self: &Arc<Self>, nonce: &str, committed: bool) {
        let work = self
            .handoff
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(nonce)
            .unwrap_or_default();
        if committed {
            for w in work {
                jobs::spawn(self, w);
            }
        }
    }

    /// The caller's registration with the provisioner, if any.
    pub(crate) fn caller(&self, caller: &str) -> Option<&CallerSettings> {
        self.settings.callers.get(caller)
    }

    /// Logs a database error and answers `500`.
    pub(crate) fn db(error: &sqlx::Error) -> Problem {
        tracing::error!(%error, "provisioner: database");
        Problem::internal()
    }

    /// Runs a mutating request once per `(caller, Idempotency-Key)` (PS §2A.2): the same key and
    /// request replay the stored answer, the same key with another request answers
    /// `409 idempotency_mismatch`, and only non-retryable outcomes are stored.
    pub(crate) async fn idempotent(
        &self,
        caller: &str,
        key: &str,
        request_hash: &str,
        op: Op,
    ) -> Response {
        match self.run_idempotent(caller, key, request_hash, op).await {
            Ok(response) => response,
            Err(problem) => problem.into_response(),
        }
    }

    async fn run_idempotent(
        &self,
        caller: &str,
        key: &str,
        request_hash: &str,
        op: Op,
    ) -> Result<Response, Problem> {
        self.prune_now_and_then().await;
        let mut tx = self.pool.begin().await.map_err(|e| Self::db(&e))?;
        // Serialises requests with the same key; an advisory lock takes no transaction id.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 14))")
            .bind(format!("provisioner\n{caller}\n{key}"))
            .execute(&mut *tx)
            .await
            .map_err(|e| Self::db(&e))?;
        if let Some(stored) = store::idempotency(&mut tx, caller, key)
            .await
            .map_err(|e| Self::db(&e))?
        {
            if stored.request_hash != request_hash {
                return Err(Problem::new(
                    Code::IdempotencyMismatch,
                    "this Idempotency-Key was used for another request",
                ));
            }
            return Ok(replay(stored.status, &stored.response));
        }
        let mut savepoint = sqlx::Connection::begin(&mut *tx)
            .await
            .map_err(|e| Self::db(&e))?;
        let outcome = op(&mut savepoint).await;
        let (status, body) = match outcome {
            Ok((status, body)) => {
                savepoint.commit().await.map_err(|e| Self::db(&e))?;
                (status.as_u16(), body)
            }
            Err(problem) if problem.retryable => return Err(problem),
            Err(problem) => {
                savepoint.rollback().await.map_err(|e| Self::db(&e))?;
                (
                    problem.status,
                    serde_json::to_value(&problem).unwrap_or_default(),
                )
            }
        };
        store::remember(&mut tx, caller, key, request_hash, status, &body)
            .await
            .map_err(|e| Self::db(&e))?;
        tx.commit().await.map_err(|e| Self::db(&e))?;
        Ok(replay(status, &body))
    }

    /// Deletes idempotency rows older than 30 days, at most once an hour per process.
    async fn prune_now_and_then(&self) {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let last = self.last_prune.load(Ordering::Relaxed);
        if now - last < 3600
            || self
                .last_prune
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        if let Ok(mut conn) = self.pool.acquire().await
            && let Err(error) = store::prune(&mut conn).await
        {
            tracing::warn!(%error, "provisioner: idempotency prune");
        }
    }
}

/// A stored answer, as a response (problems keep their media type).
fn replay(status: u16, body: &Value) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if (status.is_client_error() || status.is_server_error())
        && let Ok(problem) = serde_json::from_value::<Problem>(body.clone())
    {
        return problem.into_response();
    }
    json(status, body)
}

/// The plugin.
#[derive(Default)]
pub struct ProvisionerPlugin {
    service: OnceLock<Arc<Service>>,
}

impl std::fmt::Debug for ProvisionerPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvisionerPlugin")
            .field("started", &self.service.get().is_some())
            .finish()
    }
}

impl ProvisionerPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for ProvisionerPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_provisioner",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        Settings::parse(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "callers": { "type": "object", "description": "registered callers: { \"<caller>\": { \"required_labels\": [..] } }" },
                "platform_targets": { "type": "array", "description": "platform targets (PS §2C TargetSpec without credentials, plus target_id, admits, regions)" },
                "default_policy": { "type": "object", "description": "the platform default target policy (PS §2C)" },
                "default_quota": { "type": "object", "description": "a new tenant's quota: max_machines 10, max_running 8, max_vcpu 40, max_concurrent_provisioning 3" },
                "global_max_machines": { "type": "integer", "default": 500 },
                "env": { "type": "string", "enum": ["dev", "stage", "prod"], "default": "dev" },
                "keep_failed_machines": { "type": "boolean", "default": false },
                "driver": { "type": "object", "description": "poll_ms (2000), running_timeout_s (300)" },
                "static_policy_file": { "type": "string", "description": "a JSON file of static per-tenant target policies (spec 015 decision 23)" },
                "static_policies": { "type": "array", "description": "the same, inline" },
                "archive": { "type": "object", "description": "the archive for workspace exports (spec 019): stores[] {name, residency_codes, endpoint, region, bucket, access_key_env, secret_key_env, path_style}, part_size_mb (128, at most 256), max_parts (256), upload_ttl_s (21600), verify_timeout_s (600), verify_per_gb_s (120), retention_interval_s (86400), retention_grace_days (7)" }
            }
        }))
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the composition of the service: settings, seams, timers"
    )]
    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = Settings::parse(cx.config())?;
        let backends = cx.resources().require::<ProvisionerBackends>(MANIFEST.id)?;
        let gates = cx.resources().get::<ExportGates>().unwrap_or_default();
        let pool = cx.resources().require::<PgPool>(MANIFEST.id)?;
        let inference_costs = cx
            .resources()
            .get::<ever_one_provisioner_api::InferenceCostSources>()
            .unwrap_or_default();
        let endpoints: Vec<String> = [
            match &settings.bao {
                Some(v1::BaoSettings::Openbao { addr, .. }) => Some(addr.clone()),
                _ => None,
            },
            match &settings.tailnet {
                Some(v1::TailnetSettings::Tailscale { api_url, .. }) => Some(api_url.clone()),
                _ => None,
            },
        ]
        .into_iter()
        .flatten()
        .collect();
        let http = ever_one_outbound::builder(&MANIFEST, endpoints)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, format!("http client: {e}")))?;
        let identity = v1::Identity::build(&settings, &http)
            .map_err(|e| PluginError::config(MANIFEST.id, e))?;
        // Exports stream for minutes: their client has a connect and a read timeout, no total one.
        let archive = match &settings.archive {
            Some(a) => {
                let http = ever_one_outbound::builder(&MANIFEST, archive::Archive::endpoints(a))
                    .connect_timeout(Duration::from_secs(10))
                    .read_timeout(Duration::from_secs(120))
                    .build()
                    .map_err(|e| PluginError::init(MANIFEST.id, format!("archive client: {e}")))?;
                Some(Arc::new(
                    archive::Archive::build(a, &http)
                        .map_err(|e| PluginError::config(MANIFEST.id, e))?,
                ))
            }
            None => None,
        };
        let seed = ever_one_plugin_api::env::operator_named(&MANIFEST, &settings.statement_key_env)
            .ok()
            .filter(|s| !s.trim().is_empty());
        let statement_key = cost::StatementKey::new(seed.as_deref()).map_err(|e| {
            PluginError::config(MANIFEST.id, format!("{}: {e}", settings.statement_key_env))
        })?;
        if statement_key.ephemeral {
            tracing::warn!(
                "provisioner: cost statements are signed with an ephemeral key ({} unset; development only)",
                settings.statement_key_env
            );
        }
        let residencies = known_residencies(&settings.platform_targets);
        let entries =
            static_policy::load(&settings).map_err(|e| PluginError::config(MANIFEST.id, e))?;
        static_policy::reconcile(&pool, &settings, &entries)
            .await
            .map_err(|e| PluginError::init(MANIFEST.id, format!("static policy file: {e}")))?;
        tracing::info!(
            callers = settings.callers.len(),
            platform_targets = settings.platform_targets.len(),
            static_tenants = entries.len(),
            env = %settings.env,
            identity = ?identity,
            archive = ?archive,
            "provisioner: started (provisioner v1, spec 018; export before destroy, spec 019)"
        );
        // Spec 019 decision 10: with an archive the real export gate replaces the refusing default.
        if archive.is_some() {
            gates
                .set(Arc::new(exports::ArchiveGate { pool: pool.clone() }))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
            tracing::info!("provisioner: export gate registered (verified exports only, spec 019)");
        } else {
            tracing::warn!(
                "provisioner: no archive store; the export gate refuses every hibernation and archive destroy"
            );
        }
        let service = Arc::new(Service {
            pool,
            settings,
            backends,
            gates,
            residencies,
            last_prune: AtomicI64::new(0),
            built: Mutex::new(HashMap::new()),
            slots: tokio::sync::Mutex::new(HashMap::new()),
            handoff: Mutex::new(HashMap::new()),
            identity,
            inference_costs,
            statement_key,
            archive,
        });
        let _ = self.service.set(service.clone());
        // The reconciler and the cost accrual (spec 018 decisions 14, 15) and Ever One's own export
        // retention (spec 019 decision 15); they stop with the service.
        reconcile::spawn(&service);
        wipe::spawn_retention(&service);
        // Jobs a dead process left behind (spec 015 decision 18), once the backends have registered,
        // then every minute: a live job renews its lease every 30 s, so only a job whose process
        // (or request) is gone is ever claimed.
        let weak = Arc::downgrade(&service);
        drop(service);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            loop {
                let Some(service) = weak.upgrade() else { break };
                jobs::recover(&service).await;
                exports::recover(&service).await;
                wipe::recover(&service);
                let pause = Duration::from_secs(service.settings.recover_interval_s.max(1));
                drop(service);
                tokio::time::sleep(pause).await;
            }
        });
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for ProvisionerPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> axum::Router {
        axum::Router::new()
    }

    fn platform_router(&self) -> Option<axum::Router> {
        self.service.get().cloned().map(api::router)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_plugin_api::Plugin;
    use serde_json::{Value, json};

    use super::{MANIFEST, ProvisionerPlugin, Settings};

    #[test]
    fn settings_are_checked() {
        assert!(MANIFEST.id.is_valid());
        let plugin = ProvisionerPlugin::new();
        assert!(plugin.configure(&Value::Null).is_ok());
        assert!(plugin.configure(&json!({ "nope": 1 })).is_err());
        assert!(
            plugin
                .configure(&json!({ "callers": { "Ever Ops": {} } }))
                .is_err()
        );
        let two = json!({ "platform_targets": [
            { "target_id": "hetzner-eu", "backend": "hetzner", "residency_codes": ["eu"], "cost_model": { "kind": "provider_pricing" } },
            { "target_id": "hetzner-eu", "backend": "hetzner", "residency_codes": ["eu"], "cost_model": { "kind": "provider_pricing" } }
        ] });
        assert!(plugin.configure(&two).is_err(), "a target listed twice");
        let nodes = json!({ "default_policy": { "allowed_backends": ["nodes"] } });
        assert!(plugin.configure(&nodes).is_err(), "Q-NEW-P17");
        let settings = Settings::parse(
            &json!({ "callers": { "ever-ops": { "required_labels": ["engagement"] } } }),
        )
        .expect("ok");
        assert_eq!(
            settings.callers["ever-ops"].required_labels,
            vec!["engagement"]
        );
        assert_eq!(settings.default_quota.max_machines, 10, "Q-NEW-P14");
    }

    /// `deploy/provisioner/` stays valid: the example installation parses with the example static
    /// policy file's entries (spec 015 decision 23).
    #[test]
    fn the_deploy_examples_are_valid() {
        let mut config: Value = serde_json::from_str(include_str!(
            "../../../../deploy/provisioner/targets.example.json"
        ))
        .expect("targets.example.json");
        let entries: Value = serde_json::from_str(include_str!(
            "../../../../deploy/provisioner/tenant-policies.example.json"
        ))
        .expect("tenant-policies.example.json");
        let provisioner = &mut config["provisioner"];
        assert!(provisioner["static_policy_file"].is_string());
        provisioner
            .as_object_mut()
            .expect("an object")
            .remove("static_policy_file");
        provisioner["static_policies"] = entries;
        let settings = Settings::parse(provisioner).expect("the example settings");
        assert_eq!(settings.platform_targets.len(), 3);
        assert_eq!(settings.static_policies.len(), 2);
        assert_eq!(settings.env, "prod");
    }
}
