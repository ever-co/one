//! `ever-one-plugin-api` — the plugin contract.
//!
//! This is the crate every plugin implements and the host consumes, so it is deliberately the
//! smallest and most stable crate in the workspace. It depends on no other Ever crate except the
//! foundation (`ever-one-core`), and on no database, HTTP or runtime crate at all — which is what
//! lets a plugin's logic be unit-tested with no I/O in the build graph.
//!
//! # The shape of a plugin
//!
//! ```text
//! configure  → validate operator config      (sync, runs for every plugin before anything starts)
//! migrations → declare owned schema + SQL    (data; the db tier applies it)
//! init       → build clients, resolve deps   (async, fallible — everything risky happens here)
//! register   → contribute routes/pages/jobs  (sync bookkeeping, never I/O)
//! stop       → release                       (async; contributions are revoked by the host)
//! ```
//!
//! Two properties are enforced rather than documented:
//!
//! - **A plugin cannot contribute a surface it did not declare a capability for.** The registrar
//!   checks every contribution against the manifest.
//! - **A contribution disappears when its token is dropped.** That is what makes disabling a
//!   plugin a real operation instead of a restart.
//!
//! # How a plugin reaches the rest of the system
//!
//! Never through another plugin. It declares the **services** it requires and provides (resolved
//! by the host into an activation order), takes shared handles (pool, hub, clock) out of the
//! [`Resources`] map at `init`, and contributes HTTP routes through `ever-one-http-api`. Effects it
//! wants applied (events, jobs) are checked against its manifest before the core applies them.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod actions;
pub mod consumers;
pub mod database;
pub mod effect;
pub mod env;
pub mod error;
pub mod jobs;
pub mod manifest;
pub mod migration;
pub mod programs;
pub mod registry;
pub mod request;
pub mod resources;
pub mod schema;
pub mod sealed;

use std::sync::Arc;

use async_trait::async_trait;

pub use actions::{Action, ActionContext, ActionInfo, ActionRegistry, Scoping, invoke};
pub use consumers::{BatchFailure, EventConsumer};
pub use database::CoreAccess;
pub use effect::{Effect, Effects};
pub use error::{PluginError, PluginResult};
pub use jobs::{CRON_STARTING_DEADLINE, CronSchedule, JobHandler, JobOutcome, Schedule};
pub use manifest::{Capability, PluginId, PluginManifest, ServiceId};
pub use migration::{Migration, MigrationSet};
pub use programs::ProgramDefinition;
pub use registry::{Contribution, PluginState, Registrar, Registration, Registry};
pub use resources::Resources;
pub use sealed::SealedColumn;

/// What the host gives a plugin at initialisation.
///
/// Identity, configuration, and the shared [`Resources`] the composition root provided.
///
/// Adding a field here is an architectural act — it widens what every plugin can reach — so the
/// type is deliberately awkward to extend casually.
#[derive(Debug, Clone)]
pub struct PluginContext {
    plugin: PluginId,
    config: serde_json::Value,
    resources: Resources,
}

impl PluginContext {
    /// Builds a context for one plugin with no shared resources.
    #[must_use]
    pub fn new(plugin: PluginId, config: serde_json::Value) -> Self {
        Self {
            plugin,
            config,
            resources: Resources::new(),
        }
    }

    /// Builds a context carrying the shared resources.
    #[must_use]
    pub fn with_resources(
        plugin: PluginId,
        config: serde_json::Value,
        resources: Resources,
    ) -> Self {
        Self {
            plugin,
            config,
            resources,
        }
    }

    /// The shared handles the composition root provided.
    #[must_use]
    pub const fn resources(&self) -> &Resources {
        &self.resources
    }

    /// Which plugin this context belongs to.
    #[must_use]
    pub const fn plugin(&self) -> PluginId {
        self.plugin
    }

    /// The operator-supplied configuration for this plugin.
    #[must_use]
    pub const fn config(&self) -> &serde_json::Value {
        &self.config
    }
}

/// An Ever One plugin.
///
/// Object-safe by construction: the host holds `Arc<dyn Plugin>`, which is what allows the plugin
/// set to be assembled at the composition root and varied by feature flag. A test in this crate
/// pins that property, because losing it would be a compile error a long way from its cause.
#[async_trait]
pub trait Plugin: Send + Sync + 'static {
    /// Compile-time identity and declared capabilities.
    fn manifest(&self) -> &'static PluginManifest;

    /// Services this plugin provides to others, e.g. `payments`.
    fn provides(&self) -> &'static [ServiceId] {
        &[]
    }

    /// Services this plugin needs before it can start.
    ///
    /// The host resolves these into an activation order and fails the boot — naming the missing
    /// service, or printing the cycle — rather than starting a plugin whose dependency is absent.
    /// Note that a plugin never names another *plugin* here: that is what keeps providers
    /// swappable.
    fn requires(&self) -> &'static [ServiceId] {
        &[]
    }

    /// The schema and migrations this plugin owns. `None` means it stores nothing.
    fn migrations(&self) -> Option<MigrationSet> {
        None
    }

    /// Validates operator configuration.
    ///
    /// Runs for **every** plugin before **any** plugin starts, so a misconfiguration fails the
    /// boot before half the system is running.
    ///
    /// # Errors
    /// [`PluginError::Config`] when the configuration is missing or invalid.
    fn configure(&self, config: &serde_json::Value) -> PluginResult<()> {
        let _ = config;
        Ok(())
    }

    /// JSON Schema for [`Plugin::configure`], surfaced by `ever-one plugins` and the admin app.
    ///
    /// Optional, but a plugin with configuration and no schema is undocumented configuration —
    /// the operator finds out what is valid by restarting until it boots.
    fn config_schema(&self) -> Option<serde_json::Value> {
        None
    }

    /// One-time asynchronous initialisation: build clients, warm caches, resolve services.
    ///
    /// Everything fallible belongs here rather than in [`Plugin::register`], so that a failure
    /// happens before any surface is exposed.
    ///
    /// # Errors
    /// [`PluginError::Init`] if the plugin cannot start.
    async fn init(&self, cx: &PluginContext) -> PluginResult<()>;

    /// Called once **every** plugin has initialised and registered, in activation order, with
    /// the same context as [`Plugin::init`]. A check that needs another plugin's registration in a
    /// shared slot (a secrets backend a setting names) belongs here: plugins without a service
    /// dependency start in id order, so at `init` the other plugin may not have registered yet. Does
    /// nothing by default.
    ///
    /// # Errors
    /// [`PluginError::Init`] or [`PluginError::Config`]: the boot fails.
    async fn started(&self, cx: &PluginContext) -> PluginResult<()> {
        let _ = cx;
        Ok(())
    }

    /// Contributes routes, pages, subscriptions, jobs and gates.
    ///
    /// Synchronous and I/O-free by design: registration is bookkeeping. Each call returns a
    /// [`Registration`] the plugin must hold — dropping it withdraws the contribution.
    ///
    /// # Errors
    /// [`PluginError::Forbidden`] if a contribution exceeds the declared capabilities.
    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>>;

    /// The background job handlers this plugin contributes (needs [`Capability::JobsEnqueue`]).
    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        Vec::new()
    }

    /// The durable event consumers this plugin contributes.
    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        Vec::new()
    }

    /// The recurring jobs this plugin wants enqueued (needs [`Capability::ScheduleCron`]).
    fn schedules(&self) -> Vec<Schedule> {
        Vec::new()
    }

    /// The jobs this plugin wants enqueued on a cron schedule, each occurrence once across every
    /// worker (spec 040 decision 6; needs [`Capability::ScheduleCron`]).
    fn cron_schedules(&self) -> Vec<CronSchedule> {
        Vec::new()
    }

    /// The columns where this plugin keeps values sealed with the installation's key ring, so
    /// `ever-one reseal` can re-seal them under the current key. A plugin that seals anything
    /// must list it here: a column left out is never re-sealed, and retiring the old key loses
    /// its values (an e2e sweep looks for sealed values in undeclared columns).
    fn sealed_columns(&self) -> &'static [SealedColumn] {
        &[]
    }

    /// The core tables this plugin's SQL reaches beyond the base every plugin gets (resolving
    /// the active workspace, the outbox, the audit log, the job queue). With per-plugin database
    /// roles (`ONE_DB_ROLES=isolated`) its queries reach exactly its own schema, the base and
    /// these groups; anything else fails with `42501`. Listed by `ever-one plugins`.
    fn core_access(&self) -> &'static [CoreAccess] {
        &[]
    }

    /// The actions this plugin contributes to the registry (assistant tools, `/v1/actions`, MCP,
    /// CLI). Called once the plugin has started, so an action may hold handles built in `init`.
    fn actions(&self) -> Vec<Arc<dyn Action>> {
        Vec::new()
    }

    /// The durable programs this plugin defines (spec 023; needs [`Capability::ProgramsRun`]).
    /// Called once the plugin has started, like [`Plugin::actions`]; each kind is
    /// `<plugin id>.<name>` and unique in the installation, or the boot fails.
    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        Vec::new()
    }

    /// Short prefixes the plugin's permission tokens and action ids may use besides its own id
    /// (the hosting program's `token_prefixes`, spec H23 decision 4): `secrets` declares
    /// `variables`, so `variables.set` is one of its actions. Each prefix follows the plugin-id
    /// rule, and the host refuses at boot a prefix another plugin declares or that equals
    /// another plugin's id. None by default.
    ///
    /// A method rather than a [`PluginManifest`] field: a new field would have to be written
    /// into every plugin's static manifest, and a defaulted method keeps every plugin unchanged.
    fn token_prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    /// Whether this is a **hosting** plugin (spec 044 / H23 decision 4): its tokens use only the
    /// hosting verbs ([`ever_one_core::access::HOSTING_VERBS`]) or its [`Plugin::extra_verbs`], and
    /// role bindings at a project, environment, resource or target grant them. A boot check
    /// refuses any other verb. Workspace-level plugins (teams, billing, sign-in) answer `false`:
    /// a binding never grants their tokens.
    fn hosting_verbs(&self) -> bool {
        false
    }

    /// The plugin's `read` tokens that show sensitive data (logs, terminals, audit rows): granted
    /// from level `view-sensitive`, not `view` (decision 4). Each must be one of the plugin's own
    /// `…:read` tokens.
    fn sensitive_reads(&self) -> &'static [&'static str] {
        &[]
    }

    /// Verbs finer than the hosting verbs, each with the level that grants it (decision 4):
    /// `[("files-read", "view-sensitive"), ("restore", "deploy")]`. The level is one of
    /// [`ever_one_core::access::LEVELS`]; a boot check refuses any other.
    fn extra_verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }

    /// Releases resources. The host revokes the plugin's registrations separately.
    ///
    /// # Errors
    /// [`PluginError::Init`] if shutdown fails in a way the operator must know about.
    async fn stop(&self) -> PluginResult<()> {
        Ok(())
    }
}

/// A boxed plugin, as the host stores it.
pub type BoxedPlugin = Arc<dyn Plugin>;

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::json;

    use super::{
        BoxedPlugin, Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest,
        PluginResult, PluginState, Registrar, Registration, Registry,
    };

    static MANIFEST: PluginManifest = PluginManifest {
        id: PluginId::new("hello"),
        name: "Hello",
        version: "0.1.0",
        description: "The reference plugin.",
        capabilities: &[Capability::Page],
        permissions: &[],
        outbound_hosts: &[],
        env: &[],
        storage: &[],
    };

    struct Hello;

    #[async_trait]
    impl Plugin for Hello {
        fn manifest(&self) -> &'static PluginManifest {
            &MANIFEST
        }

        async fn init(&self, _cx: &PluginContext) -> PluginResult<()> {
            Ok(())
        }

        fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
            Ok(vec![registrar.page("/hello")?])
        }
    }

    /// The host stores plugins as trait objects so the composition root can vary the set by
    /// feature flag. If this stops compiling, the failure surfaces far from its cause — hence a
    /// dedicated test.
    #[test]
    fn a_plugin_is_dyn_compatible() {
        let plugin: BoxedPlugin = std::sync::Arc::new(Hello);
        assert_eq!(plugin.manifest().id.as_str(), "hello");
        assert!(
            plugin.migrations().is_none(),
            "the default is to own no storage"
        );
    }

    #[tokio::test]
    async fn a_plugin_registers_what_it_declared_and_withdraws_it_on_drop() {
        let registry = Registry::new();
        let plugin = Hello;
        let cx = PluginContext::new(MANIFEST.id, json!({}));

        plugin
            .configure(cx.config())
            .expect("default configure accepts anything");
        plugin.init(&cx).await.expect("init");

        {
            let mut registrar = Registrar::new(
                MANIFEST.id,
                MANIFEST.capabilities,
                &registry,
                PluginState::Initialised,
            );
            let _tokens = plugin.register(&mut registrar).expect("register");
            assert_eq!(
                registry.len(),
                1,
                "the page is live while the token is held"
            );
        }
        assert!(
            registry.is_empty(),
            "dropping the tokens withdraws the page"
        );

        plugin.stop().await.expect("stop");
    }

    #[test]
    fn a_plugin_cannot_contribute_beyond_its_manifest() {
        // Hello declares Page only. Asking for a Gate must be refused by the registrar,
        // not by review.
        let registry = Registry::new();
        let mut registrar = Registrar::new(
            MANIFEST.id,
            MANIFEST.capabilities,
            &registry,
            PluginState::Initialised,
        );
        let error = registrar
            .add(super::Contribution::Gate {
                action: "projects.create".into(),
            })
            .expect_err("undeclared capability");
        assert!(
            matches!(error, PluginError::Forbidden { .. }),
            "got {error:?}"
        );
    }
}
