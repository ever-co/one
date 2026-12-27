//! `ever-one-plugin-host` — the registry, lifecycle and activation order.
//!
//! The host owns the set of plugins, drives them through their lifecycle, and resolves the order
//! in which they start. It is the only place that knows a plugin set exists; the composition root
//! decides *which* plugins, and everything else in the system sees only the surfaces they
//! contributed.
//!
//! # Ordering
//!
//! Plugins declare **services**, never each other. The host builds an activation order from those
//! declarations, so `auction` (which requires `payments`) starts after whichever plugin provides
//! `payments` — Stripe in production, the fake in tests, with no code change anywhere else.
//!
//! # Failure posture
//!
//! Boot is all-or-nothing. Configuration is validated for **every** plugin before **any** plugin
//! initialises, a missing service is a boot error naming the service, and a dependency cycle is a
//! boot error printing the cycle. A system that starts half-configured is harder to diagnose than
//! one that refuses to start.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::collections::{BTreeMap, BTreeSet};

use std::sync::Arc;

use ever_one_plugin_api::{
    BoxedPlugin, Capability, CoreAccess, PluginContext, PluginError, PluginId, PluginResult,
    PluginState, ProgramDefinition, Registrar, Registration, Registry, Resources, ServiceId,
};
use tracing::{debug, info, warn};

/// Spec 044 / H23 decision 4: a hosting plugin's tokens use the hosting verbs or its declared
/// extra verbs; each extra verb names a level and does not shadow a hosting verb; a sensitive read
/// is one of the plugin's own `read` tokens. A plugin that declares none of it is unchecked.
fn check_rights(plugin: &dyn ever_one_plugin_api::Plugin) -> PluginResult<()> {
    use ever_one_core::access::{HOSTING_VERBS, LEVELS, verb_of};
    let manifest = plugin.manifest();
    let id = manifest.id;
    let extra = plugin.extra_verbs();
    for (verb, level) in extra {
        if HOSTING_VERBS.contains(verb) || verb.is_empty() || verb.contains(':') {
            return Err(PluginError::config(
                id,
                format!("extra verb `{verb}` is a hosting verb, or not a verb"),
            ));
        }
        if !LEVELS.contains(level) {
            return Err(PluginError::config(
                id,
                format!(
                    "extra verb `{verb}` names level `{level}`; the levels are {}",
                    LEVELS.join(", ")
                ),
            ));
        }
    }
    if !plugin.hosting_verbs() && !extra.is_empty() {
        return Err(PluginError::config(
            id,
            "extra verbs are for hosting plugins (`hosting_verbs` is false)",
        ));
    }
    for token in plugin.sensitive_reads() {
        if verb_of(token) != "read" || !manifest.permissions.contains(token) {
            return Err(PluginError::config(
                id,
                format!("sensitive read `{token}` is not one of the plugin's own `…:read` tokens"),
            ));
        }
    }
    if plugin.hosting_verbs()
        && let Some(token) = manifest.permissions.iter().find(|token| {
            let verb = verb_of(token);
            !HOSTING_VERBS.contains(&verb) && !extra.iter().any(|(v, _)| *v == verb)
        })
    {
        return Err(PluginError::config(
            id,
            format!(
                "`{token}`: a hosting plugin's verbs are {} or a declared extra verb",
                HOSTING_VERBS.join(", ")
            ),
        ));
    }
    Ok(())
}

/// One plugin as the host tracks it.
struct Hosted {
    plugin: BoxedPlugin,
    state: PluginState,
    /// Held for as long as the plugin is active. Dropping these withdraws its surfaces.
    registrations: Vec<Registration>,
}

/// Owns the plugin set and drives it.
pub struct PluginHost {
    hosted: Vec<Hosted>,
    registry: Registry,
    config: BTreeMap<String, serde_json::Value>,
    resources: Resources,
    /// A plugin's own view of the resources, in place of the shared one (its own database pool
    /// under per-plugin roles, spec 010).
    overrides: BTreeMap<PluginId, Resources>,
    /// Every plugin must have its own view: `start` refuses one that would get the shared map.
    own_resources_only: bool,
}

impl PluginHost {
    /// An empty host.
    #[must_use]
    pub fn new() -> Self {
        Self {
            hosted: Vec::new(),
            registry: Registry::new(),
            config: BTreeMap::new(),
            resources: Resources::new(),
            overrides: BTreeMap::new(),
            own_resources_only: false,
        }
    }

    /// Supplies the shared handles (pool, hub, clock, …) every plugin's context will carry.
    pub fn set_resources(&mut self, resources: Resources) {
        self.resources = resources;
    }

    /// Gives one plugin its own resources in place of the shared ones. The root builds them from
    /// the shared map (`shared.with(its_pool)`), so the registries plugins fill stay shared.
    pub fn set_resources_for(&mut self, id: PluginId, resources: Resources) {
        self.overrides.insert(id, resources);
    }

    /// Requires every plugin to have its own resources ([`Self::set_resources_for`]): from now on
    /// `start` refuses a plugin that has none, before any plugin starts, instead of handing it the
    /// shared map. The server's composition binds each plugin's copy of every shared slot in that
    /// plugin's own map; the shared map holds the root's copies, which install and replace any
    /// provider, so no plugin may start with it.
    pub fn require_own_resources(&mut self) {
        self.own_resources_only = true;
    }

    /// Whether this host [requires each plugin's own resources](Self::require_own_resources).
    #[must_use]
    pub const fn requires_own_resources(&self) -> bool {
        self.own_resources_only
    }

    /// The shared handles plugins were given (slots and registries they fill).
    #[must_use]
    pub const fn resources(&self) -> &Resources {
        &self.resources
    }

    /// The handles one plugin was given: its own, or the shared ones (a host that
    /// [requires its own](Self::require_own_resources) never starts a plugin with those).
    #[must_use]
    pub fn resources_for(&self, id: PluginId) -> &Resources {
        self.overrides.get(&id).unwrap_or(&self.resources)
    }

    /// Adds a plugin. Order of addition does not matter; activation order is computed.
    ///
    /// # Errors
    /// [`PluginError::Config`] if the id is malformed or already present — a duplicate id would
    /// make schema names, route prefixes and topics ambiguous.
    pub fn add(&mut self, plugin: BoxedPlugin) -> PluginResult<()> {
        let id = plugin.manifest().id;
        if !id.is_valid() {
            return Err(PluginError::config(
                id,
                "id must match [a-z][a-z0-9-]* and be ≤ 32 bytes",
            ));
        }
        if self.hosted.iter().any(|h| h.plugin.manifest().id == id) {
            return Err(PluginError::config(
                id,
                "a plugin with this id is already installed",
            ));
        }
        let prefixes = plugin.token_prefixes();
        if !plugin.manifest().permissions_are_namespaced_with(prefixes) {
            return Err(PluginError::config(
                id,
                "every permission token must be `{id}:{verb}` (or `{prefix}:{verb}` for a declared token prefix)",
            ));
        }
        // Token prefixes (spec H23 decision 4) are unique across the installation, and never
        // another plugin's id, either way round.
        for prefix in prefixes {
            if !PluginId::new(prefix).is_valid() || *prefix == id.as_str() {
                return Err(PluginError::config(
                    id,
                    format!(
                        "`{prefix}` is not a token prefix (the plugin-id rule, not the plugin's own id)"
                    ),
                ));
            }
            if let Some(other) = self.hosted.iter().find(|h| {
                h.plugin.manifest().id.as_str() == *prefix
                    || h.plugin.token_prefixes().contains(prefix)
            }) {
                return Err(PluginError::config(
                    id,
                    format!(
                        "token prefix `{prefix}` is already taken by `{}`",
                        other.plugin.manifest().id
                    ),
                ));
            }
        }
        check_rights(plugin.as_ref())?;
        if let Some(other) = self
            .hosted
            .iter()
            .find(|h| h.plugin.token_prefixes().contains(&id.as_str()))
        {
            return Err(PluginError::config(
                id,
                format!(
                    "`{id}` is a token prefix of `{}`",
                    other.plugin.manifest().id
                ),
            ));
        }
        self.hosted.push(Hosted {
            plugin,
            state: PluginState::Installed,
            registrations: Vec::new(),
        });
        Ok(())
    }

    /// Supplies operator configuration for one plugin.
    pub fn configure(&mut self, id: PluginId, config: serde_json::Value) {
        self.config.insert(id.as_str().to_owned(), config);
    }

    /// The hosted plugins, in registration order.
    pub fn plugins(&self) -> impl Iterator<Item = &BoxedPlugin> {
        self.hosted.iter().map(|hosted| &hosted.plugin)
    }

    /// Every plugin's actions, for the action registry.
    ///
    /// # Errors
    /// [`PluginError::Config`] naming an action whose id is outside its plugin's namespace
    /// (`{id}.{verb}`, or `{prefix}.{verb}` for a declared token prefix): a plugin naming its
    /// action in another's namespace could shadow that plugin's action in the registry.
    pub fn actions(&self) -> PluginResult<Vec<std::sync::Arc<dyn ever_one_plugin_api::Action>>> {
        let mut out = Vec::new();
        for hosted in &self.hosted {
            let manifest = hosted.plugin.manifest();
            let prefixes = hosted.plugin.token_prefixes();
            for action in hosted.plugin.actions() {
                if !ever_one_plugin_api::manifest::in_namespace(
                    manifest.id.as_str(),
                    prefixes,
                    action.name(),
                    '.',
                ) {
                    return Err(PluginError::config(
                        manifest.id,
                        format!(
                            "action `{}` is outside the plugin's namespace (`{}.…` or a declared token prefix)",
                            action.name(),
                            manifest.id
                        ),
                    ));
                }
                out.push(action);
            }
        }
        Ok(out)
    }

    /// The shared registry of everything plugins have contributed.
    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// The current state of a plugin, if it is installed.
    #[must_use]
    pub fn state(&self, id: PluginId) -> Option<PluginState> {
        self.hosted
            .iter()
            .find(|h| h.plugin.manifest().id == id)
            .map(|h| h.state)
    }

    /// The activation order the host will use.
    ///
    /// Exposed so a test — and `ever-one plugins` — can assert the order rather than infer it
    /// from behaviour.
    ///
    /// # Errors
    /// [`PluginError::MissingService`] if a required service has no provider, or
    /// [`PluginError::Config`] naming the cycle if the dependency graph has one.
    pub fn activation_order(&self) -> PluginResult<Vec<PluginId>> {
        let mut providers: BTreeMap<ServiceId, PluginId> = BTreeMap::new();
        for hosted in &self.hosted {
            let id = hosted.plugin.manifest().id;
            for service in hosted.plugin.provides() {
                if let Some(existing) = providers.insert(*service, id) {
                    return Err(PluginError::config(
                        id,
                        format!("service `{service}` is already provided by `{existing}`"),
                    ));
                }
            }
        }

        // Edges: dependency → dependant. Kahn's algorithm, iterating in id order so the result is
        // deterministic — a boot order that varies run to run is a debugging nightmare.
        let mut dependencies: BTreeMap<PluginId, BTreeSet<PluginId>> = BTreeMap::new();
        for hosted in &self.hosted {
            let id = hosted.plugin.manifest().id;
            let entry = dependencies.entry(id).or_default();
            for service in hosted.plugin.requires() {
                let provider =
                    providers
                        .get(service)
                        .ok_or_else(|| PluginError::MissingService {
                            plugin: id.to_string(),
                            service: service.to_string(),
                        })?;
                if *provider != id {
                    entry.insert(*provider);
                }
            }
        }

        let mut ordered: Vec<PluginId> = Vec::with_capacity(dependencies.len());
        let mut remaining = dependencies.clone();
        while !remaining.is_empty() {
            let ready: Vec<PluginId> = remaining
                .iter()
                .filter(|(_, deps)| deps.iter().all(|d| ordered.contains(d)))
                .map(|(id, _)| *id)
                .collect();

            if ready.is_empty() {
                let cycle: Vec<String> = remaining
                    .keys()
                    .map(std::string::ToString::to_string)
                    .collect();
                return Err(PluginError::config(
                    "plugin-host",
                    format!("dependency cycle among: {}", cycle.join(" → ")),
                ));
            }

            for id in ready {
                remaining.remove(&id);
                ordered.push(id);
            }
        }

        Ok(ordered)
    }

    /// Starts every plugin: configure all, then initialise and register in dependency order, then
    /// run each plugin's `started` check once all of them are registered.
    ///
    /// # Errors
    /// The first failure, after which nothing is left running — see [`PluginHost::stop`].
    pub async fn start(&mut self) -> PluginResult<()> {
        // Phase 1 — validate all configuration before anything starts. A misconfiguration must
        // fail the boot, not half of it.
        for hosted in &self.hosted {
            let id = hosted.plugin.manifest().id;
            if self.own_resources_only && !self.overrides.contains_key(&id) {
                return Err(PluginError::config(
                    id,
                    "has no resources of its own; the shared ones hold every slot's root copy, \
                     which no plugin may start with",
                ));
            }
            let config = self
                .config
                .get(id.as_str())
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            hosted.plugin.configure(&config)?;
        }

        let order = self.activation_order()?;
        debug!(order = ?order.iter().copied().map(PluginId::as_str).collect::<Vec<_>>(), "plugin activation order");

        // Phase 2 — initialise and register, in order.
        for id in order.iter().copied() {
            let Some(index) = self
                .hosted
                .iter()
                .position(|h| h.plugin.manifest().id == id)
            else {
                continue;
            };
            let config = self
                .config
                .get(id.as_str())
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let plugin = self.hosted[index].plugin.clone();
            let cx = PluginContext::with_resources(id, config, self.resources_for(id).clone());

            if let Err(error) = plugin.init(&cx).await {
                self.hosted[index].state = PluginState::Errored;
                return Err(error);
            }
            self.hosted[index].state = PluginState::Initialised;

            let registrations = {
                let manifest = plugin.manifest();
                let mut registrar = Registrar::new(
                    manifest.id,
                    manifest.capabilities,
                    &self.registry,
                    PluginState::Initialised,
                );
                match plugin.register(&mut registrar) {
                    Ok(registrations) => registrations,
                    Err(error) => {
                        self.hosted[index].state = PluginState::Errored;
                        return Err(error);
                    }
                }
            };

            self.hosted[index].registrations = registrations;
            self.hosted[index].state = PluginState::Active;
            info!(plugin = id.as_str(), "plugin active");
        }

        // Phase 3 — the checks that need every plugin's registrations, in the same order.
        for id in order {
            let Some(index) = self
                .hosted
                .iter()
                .position(|h| h.plugin.manifest().id == id)
            else {
                continue;
            };
            let config = self
                .config
                .get(id.as_str())
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let plugin = self.hosted[index].plugin.clone();
            let cx = PluginContext::with_resources(id, config, self.resources_for(id).clone());
            if let Err(error) = plugin.started(&cx).await {
                self.hosted[index].state = PluginState::Errored;
                return Err(error);
            }
        }

        Ok(())
    }

    /// Every durable program definition the active plugins contribute (spec 023), checked: a
    /// plugin needs [`Capability::ProgramsRun`], each kind is `<its id>.<name>`, and no kind is
    /// defined twice. The composition root registers them with the program engine; an error
    /// here fails the boot.
    ///
    /// # Errors
    /// [`PluginError::Forbidden`] without the capability, [`PluginError::Config`] for a kind
    /// outside the plugin's namespace or defined twice.
    pub fn programs(&self) -> PluginResult<Vec<Arc<dyn ProgramDefinition>>> {
        let mut owners: BTreeMap<&'static str, PluginId> = BTreeMap::new();
        let mut definitions = Vec::new();
        for hosted in self
            .hosted
            .iter()
            .filter(|h| h.state == PluginState::Active)
        {
            let manifest = hosted.plugin.manifest();
            for definition in hosted.plugin.programs() {
                if !manifest.capabilities.contains(&Capability::ProgramsRun) {
                    return Err(PluginError::Forbidden {
                        plugin: manifest.id.to_string(),
                        capability: Capability::ProgramsRun,
                    });
                }
                // Its steps commit as the plugin under per-plugin roles (spec 010).
                if !hosted.plugin.core_access().contains(&CoreAccess::Programs) {
                    return Err(PluginError::config(
                        manifest.id,
                        "a plugin that defines programs declares CoreAccess::Programs",
                    ));
                }
                let kind = definition.kind();
                let namespaced = kind
                    .strip_prefix(manifest.id.as_str())
                    .is_some_and(|rest| rest.len() > 1 && rest.starts_with('.'));
                if !namespaced {
                    return Err(PluginError::config(
                        manifest.id,
                        format!("program kind `{kind}` is not `{}.<name>`", manifest.id),
                    ));
                }
                if let Some(other) = owners.insert(kind, manifest.id) {
                    return Err(PluginError::config(
                        manifest.id,
                        format!("program kind `{kind}` is already defined by `{other}`"),
                    ));
                }
                definitions.push(definition);
            }
        }
        Ok(definitions)
    }

    /// Stops every active plugin in reverse activation order.
    ///
    /// Withdraws each plugin's contributions **before** calling `stop`, so nothing can serve a
    /// request against a plugin that is shutting down. A failing `stop` is logged and the shutdown
    /// continues: refusing to stop the rest because one plugin misbehaved is the wrong trade.
    pub async fn stop(&mut self) {
        for hosted in self.hosted.iter_mut().rev() {
            if hosted.state != PluginState::Active {
                continue;
            }
            hosted.registrations.clear(); // drop guards withdraw the surfaces
            if let Err(error) = hosted.plugin.stop().await {
                warn!(plugin = hosted.plugin.manifest().id.as_str(), %error, "plugin failed to stop cleanly");
            }
            hosted.state = PluginState::Stopped;
        }
    }
}

impl Default for PluginHost {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_plugin_api::{
        Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
        PluginState, Registrar, Registration, ServiceId,
    };

    use super::PluginHost;

    const PAYMENTS: ServiceId = ServiceId::new("payments");

    /// A program definition by kind only (the host never opens the handle).
    struct Kind(&'static str);

    impl ever_one_plugin_api::ProgramDefinition for Kind {
        fn kind(&self) -> &'static str {
            self.0
        }
        fn engine_handle(&self) -> Arc<dyn std::any::Any + Send + Sync> {
            Arc::new(())
        }
    }

    /// A plugin that defines programs.
    struct Programs {
        manifest: &'static PluginManifest,
        kinds: &'static [&'static str],
    }

    #[async_trait]
    impl Plugin for Programs {
        fn manifest(&self) -> &'static PluginManifest {
            self.manifest
        }
        async fn init(&self, _cx: &PluginContext) -> PluginResult<()> {
            Ok(())
        }
        fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
            Ok(Vec::new())
        }
        fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
            &[ever_one_plugin_api::CoreAccess::Programs]
        }
        fn programs(&self) -> Vec<Arc<dyn ever_one_plugin_api::ProgramDefinition>> {
            self.kinds
                .iter()
                .map(|k| Arc::new(Kind(k)) as Arc<dyn ever_one_plugin_api::ProgramDefinition>)
                .collect()
        }
    }

    macro_rules! programs_manifest {
        ($konst:ident, $id:literal, $caps:expr) => {
            static $konst: PluginManifest = PluginManifest {
                id: PluginId::new($id),
                name: $id,
                version: "0.1.0",
                description: "test plugin",
                capabilities: $caps,
                permissions: &[],
                outbound_hosts: &[],
                env: &[],
                storage: &[],
            };
        };
    }

    programs_manifest!(DEPLOYS, "deploys", &[Capability::ProgramsRun]);
    programs_manifest!(ROLLOUTS, "rollouts", &[Capability::ProgramsRun]);
    programs_manifest!(UNDECLARED, "undeclared", &[]);

    async fn programs_of(
        plugins: Vec<Programs>,
    ) -> PluginResult<Vec<Arc<dyn ever_one_plugin_api::ProgramDefinition>>> {
        let mut host = PluginHost::new();
        for p in plugins {
            host.add(Arc::new(p)).unwrap();
        }
        host.start().await.unwrap();
        host.programs()
    }

    /// Spec 023: the boot refuses a program kind defined twice, one outside its plugin's namespace,
    /// and programs from a plugin that did not declare `ProgramsRun`.
    #[tokio::test]
    async fn program_kinds_are_namespaced_unique_and_declared() {
        let ok = programs_of(vec![
            Programs {
                manifest: &DEPLOYS,
                kinds: &["deploys.rollout", "deploys.rollback"],
            },
            Programs {
                manifest: &ROLLOUTS,
                kinds: &["rollouts.wave"],
            },
        ])
        .await
        .unwrap();
        assert_eq!(
            ok.len(),
            3,
            "the control: distinct, namespaced kinds register"
        );

        let twice = programs_of(vec![Programs {
            manifest: &DEPLOYS,
            kinds: &["deploys.rollout", "deploys.rollout"],
        }])
        .await
        .err()
        .expect("a duplicate kind is refused");
        assert!(matches!(twice, PluginError::Config { .. }), "{twice:?}");

        let foreign = programs_of(vec![
            Programs {
                manifest: &DEPLOYS,
                kinds: &["deploys.rollout"],
            },
            Programs {
                manifest: &ROLLOUTS,
                kinds: &["deploys.rollout"],
            },
        ])
        .await
        .err()
        .expect("another plugin's namespace is refused");
        assert!(matches!(foreign, PluginError::Config { .. }), "{foreign:?}");

        let bare = programs_of(vec![Programs {
            manifest: &DEPLOYS,
            kinds: &["deploys"],
        }])
        .await
        .err()
        .expect("a kind without a name is refused");
        assert!(matches!(bare, PluginError::Config { .. }), "{bare:?}");

        let undeclared = programs_of(vec![Programs {
            manifest: &UNDECLARED,
            kinds: &["undeclared.rollout"],
        }])
        .await
        .err()
        .expect("programs need the capability");
        assert!(
            matches!(
                undeclared,
                PluginError::Forbidden {
                    capability: Capability::ProgramsRun,
                    ..
                }
            ),
            "{undeclared:?}"
        );
    }

    /// A test plugin parameterised by what it provides and requires.
    struct TestPlugin {
        manifest: &'static PluginManifest,
        provides: &'static [ServiceId],
        requires: &'static [ServiceId],
    }

    #[async_trait]
    impl Plugin for TestPlugin {
        fn manifest(&self) -> &'static PluginManifest {
            self.manifest
        }
        fn provides(&self) -> &'static [ServiceId] {
            self.provides
        }
        fn requires(&self) -> &'static [ServiceId] {
            self.requires
        }
        async fn init(&self, _cx: &PluginContext) -> PluginResult<()> {
            Ok(())
        }
        fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
            Ok(vec![registrar.page(format!("/{}", self.manifest.id))?])
        }
    }

    macro_rules! manifest {
        ($konst:ident, $id:literal) => {
            static $konst: PluginManifest = PluginManifest {
                id: PluginId::new($id),
                name: $id,
                version: "0.1.0",
                description: "test plugin",
                capabilities: &[Capability::Page],
                permissions: &[],
                outbound_hosts: &[],
                env: &[],
                storage: &[],
            };
        };
    }

    manifest!(AUCTION, "auction");
    manifest!(STRIPE, "payments-stripe");
    manifest!(FAKE, "payments-fake");

    fn auction() -> Arc<dyn Plugin> {
        Arc::new(TestPlugin {
            manifest: &AUCTION,
            provides: &[],
            requires: &[PAYMENTS],
        })
    }
    fn stripe() -> Arc<dyn Plugin> {
        Arc::new(TestPlugin {
            manifest: &STRIPE,
            provides: &[PAYMENTS],
            requires: &[],
        })
    }
    fn fake() -> Arc<dyn Plugin> {
        Arc::new(TestPlugin {
            manifest: &FAKE,
            provides: &[PAYMENTS],
            requires: &[],
        })
    }

    #[tokio::test]
    async fn a_provider_starts_before_its_consumer() {
        let mut host = PluginHost::new();
        host.add(auction()).unwrap(); // added first, must still start second
        host.add(stripe()).unwrap();

        let order = host.activation_order().unwrap();
        assert_eq!(
            order
                .iter()
                .copied()
                .map(PluginId::as_str)
                .collect::<Vec<_>>(),
            vec!["payments-stripe", "auction"],
            "the provider of `payments` must activate before the plugin requiring it"
        );

        host.start().await.unwrap();
        assert_eq!(host.state(AUCTION.id), Some(PluginState::Active));
        assert_eq!(host.registry().len(), 2);
    }

    /// The swap a provider slot is for: the consumer does not change, at all.
    #[tokio::test]
    async fn swapping_the_provider_changes_nothing_for_the_consumer() {
        let mut host = PluginHost::new();
        host.add(auction()).unwrap();
        host.add(fake()).unwrap(); // the fake provider, not Stripe

        host.start().await.unwrap();
        assert_eq!(host.state(AUCTION.id), Some(PluginState::Active));
        assert_eq!(host.state(FAKE.id), Some(PluginState::Active));
    }

    #[tokio::test]
    async fn a_missing_provider_fails_the_boot_by_name() {
        let mut host = PluginHost::new();
        host.add(auction()).unwrap(); // nothing provides `payments`

        let error = host.start().await.expect_err("must not boot");
        assert!(
            matches!(&error, PluginError::MissingService { service, .. } if service == "payments"),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn two_providers_of_one_service_is_a_boot_error() {
        // Ambiguity must be refused at boot, not resolved by declaration order.
        let mut host = PluginHost::new();
        host.add(stripe()).unwrap();
        host.add(fake()).unwrap();
        let error = host.activation_order().expect_err("ambiguous provider");
        assert!(matches!(error, PluginError::Config { .. }), "got {error:?}");
    }

    /// Spec H23 decision 4 (built by H09): a token prefix is the plugin's to use, unique, and
    /// never another plugin's id.
    #[tokio::test]
    async fn token_prefixes_are_unique_and_never_another_plugins_id() {
        struct Prefixed(&'static PluginManifest, &'static [&'static str]);

        #[async_trait]
        impl Plugin for Prefixed {
            fn manifest(&self) -> &'static PluginManifest {
                self.0
            }
            fn token_prefixes(&self) -> &'static [&'static str] {
                self.1
            }
            async fn init(&self, _cx: &PluginContext) -> PluginResult<()> {
                Ok(())
            }
            fn register(&self, _r: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
                Ok(Vec::new())
            }
        }
        manifest!(SECRETS, "secrets");
        manifest!(VARIABLES, "variables");
        manifest!(OTHER, "other");

        // Known-good control: one plugin declaring a prefix nobody else uses boots.
        let mut host = PluginHost::new();
        host.add(Arc::new(Prefixed(&SECRETS, &["variables"])))
            .unwrap();
        host.add(stripe()).unwrap();
        // The same prefix twice, a plugin named like a prefix, a prefix named like a plugin.
        assert!(
            host.add(Arc::new(Prefixed(&OTHER, &["variables"])))
                .is_err()
        );
        assert!(host.add(Arc::new(Prefixed(&VARIABLES, &[]))).is_err());
        assert!(
            host.add(Arc::new(Prefixed(&OTHER, &["payments-stripe"])))
                .is_err()
        );
        // A prefix must follow the id rule and differ from the plugin's own id.
        let mut fresh = PluginHost::new();
        assert!(fresh.add(Arc::new(Prefixed(&OTHER, &["Bad"]))).is_err());
        assert!(fresh.add(Arc::new(Prefixed(&OTHER, &["other"]))).is_err());
        assert!(fresh.add(Arc::new(Prefixed(&OTHER, &["fine"]))).is_ok());
    }

    /// Spec H23 decision 4: a hosting plugin's verbs are the hosting verbs or its declared extra
    /// verbs, each with a level; a sensitive read is one of its own reads.
    #[tokio::test]
    async fn hosting_rights_are_checked_at_boot() {
        type Extra = &'static [(&'static str, &'static str)];
        struct Rights {
            manifest: &'static PluginManifest,
            hosting: bool,
            sensitive: &'static [&'static str],
            extra: Extra,
        }

        #[async_trait]
        impl Plugin for Rights {
            fn manifest(&self) -> &'static PluginManifest {
                self.manifest
            }
            fn hosting_verbs(&self) -> bool {
                self.hosting
            }
            fn sensitive_reads(&self) -> &'static [&'static str] {
                self.sensitive
            }
            fn extra_verbs(&self) -> &'static [(&'static str, &'static str)] {
                self.extra
            }
            async fn init(&self, _cx: &PluginContext) -> PluginResult<()> {
                Ok(())
            }
            fn register(&self, _r: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
                Ok(Vec::new())
            }
        }
        static BACKUPS: PluginManifest = PluginManifest {
            id: PluginId::new("backups"),
            name: "backups",
            version: "0.1.0",
            description: "test plugin",
            capabilities: &[Capability::Page],
            permissions: &["backups:read", "backups:restore", "backups:logs-read"],
            outbound_hosts: &[],
            env: &[],
            storage: &[],
        };
        let boots = |hosting, sensitive, extra: Extra| {
            PluginHost::new()
                .add(Arc::new(Rights {
                    manifest: &BACKUPS,
                    hosting,
                    sensitive,
                    extra,
                }))
                .is_ok()
        };
        // Known-good controls: unchecked when undeclared; declared fully.
        assert!(boots(false, &[], &[]));
        assert!(boots(
            true,
            &["backups:read"],
            &[("restore", "deploy"), ("logs-read", "view-sensitive")]
        ));
        assert!(
            !boots(true, &[], &[("restore", "deploy")]),
            "`logs-read` undeclared"
        );
        assert!(
            !boots(true, &[], &[("restore", "deploy"), ("logs-read", "root")]),
            "no such level"
        );
        assert!(
            !boots(true, &[], &[("delete", "view")]),
            "shadows a hosting verb"
        );
        assert!(
            !boots(false, &[], &[("restore", "deploy")]),
            "extra verbs need hosting"
        );
        assert!(
            !boots(false, &["backups:restore"], &[]),
            "a sensitive read is a read"
        );
        assert!(!boots(false, &["other:read"], &[]), "and the plugin's own");
    }

    #[tokio::test]
    async fn a_duplicate_plugin_id_is_refused() {
        let mut host = PluginHost::new();
        host.add(stripe()).unwrap();
        assert!(
            host.add(stripe()).is_err(),
            "duplicate ids make schemas and routes ambiguous"
        );
    }

    #[tokio::test]
    async fn stopping_withdraws_every_surface() {
        let mut host = PluginHost::new();
        host.add(auction()).unwrap();
        host.add(stripe()).unwrap();
        host.start().await.unwrap();
        assert_eq!(host.registry().len(), 2);

        host.stop().await;
        assert!(
            host.registry().is_empty(),
            "stopped plugins must contribute nothing"
        );
        assert_eq!(host.state(AUCTION.id), Some(PluginState::Stopped));
    }

    /// The standing guarantee behind "everything is a plugin": remove one and the rest still work.
    #[tokio::test]
    async fn removing_a_plugin_leaves_the_others_working() {
        let mut host = PluginHost::new();
        host.add(stripe()).unwrap(); // auction deliberately absent
        host.start().await.unwrap();

        assert_eq!(host.state(STRIPE.id), Some(PluginState::Active));
        assert_eq!(host.state(AUCTION.id), None, "not installed");
        assert_eq!(
            host.registry().len(),
            1,
            "the remaining plugin still contributes"
        );
    }

    /// Stands in for a database pool: the plugin takes it at `init` and keeps it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Pool(&'static str);

    /// A plugin that takes a [`Pool`] at `init`, as every plugin with storage does.
    struct PoolTaker {
        manifest: &'static PluginManifest,
        took: std::sync::Mutex<Option<Pool>>,
    }

    #[async_trait]
    impl Plugin for PoolTaker {
        fn manifest(&self) -> &'static PluginManifest {
            self.manifest
        }
        async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
            let pool = cx.resources().require::<Pool>(self.manifest.id)?;
            *self.took.lock().unwrap() = Some(pool);
            Ok(())
        }
        fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
            Ok(vec![registrar.page(format!("/{}", self.manifest.id))?])
        }
    }

    manifest!(CONTACT, "contact");
    manifest!(WEBHOOKS, "webhooks");

    fn taker(manifest: &'static PluginManifest) -> Arc<PoolTaker> {
        Arc::new(PoolTaker {
            manifest,
            took: std::sync::Mutex::new(None),
        })
    }

    /// Spec 010: under per-plugin roles each plugin takes its own pool from its own resources,
    /// and the registries in the shared map stay shared.
    #[tokio::test]
    async fn a_plugin_gets_its_own_resources_when_given() {
        let shared = ever_one_plugin_api::Resources::new()
            .with(Pool("core"))
            .with(String::from("a shared registry"));
        let contact = taker(&CONTACT);
        let webhooks = taker(&WEBHOOKS);
        let mut host = PluginHost::new();
        host.set_resources(shared.clone());
        host.set_resources_for(CONTACT.id, shared.clone().with(Pool("contact")));
        host.add(contact.clone()).unwrap();
        host.add(webhooks.clone()).unwrap();
        host.start().await.unwrap();

        assert_eq!(*contact.took.lock().unwrap(), Some(Pool("contact")));
        assert_eq!(
            *webhooks.took.lock().unwrap(),
            Some(Pool("core")),
            "a plugin without its own entry gets the shared one"
        );
        assert!(host.resources_for(CONTACT.id).taken::<Pool>());
        assert_eq!(
            host.resources_for(CONTACT.id).get::<String>().as_deref(),
            Some("a shared registry")
        );
    }

    /// A host that requires each plugin's own resources refuses to start when one has none, before
    /// any plugin starts (no `init` runs, so none took a pool), naming it. Controls: with its own
    /// resources given, the same set starts; and a host that does not require them still hands such
    /// a plugin the shared ones (the test above).
    #[tokio::test]
    async fn a_host_that_requires_own_resources_starts_no_plugin_without_them() {
        let shared = ever_one_plugin_api::Resources::new().with(Pool("core"));
        let contact = taker(&CONTACT);
        let webhooks = taker(&WEBHOOKS);
        let mut host = PluginHost::new();
        host.require_own_resources();
        host.set_resources(shared.clone());
        host.set_resources_for(CONTACT.id, shared.clone().with(Pool("contact")));
        host.add(contact.clone()).unwrap();
        host.add(webhooks.clone()).unwrap();
        let refused = host.start().await.unwrap_err().to_string();
        assert!(
            refused.contains("webhooks") && refused.contains("no resources of its own"),
            "{refused}"
        );
        assert_eq!(*contact.took.lock().unwrap(), None, "nothing started");
        assert_eq!(*webhooks.took.lock().unwrap(), None, "nothing started");

        let contact = taker(&CONTACT);
        let webhooks = taker(&WEBHOOKS);
        let mut host = PluginHost::new();
        host.require_own_resources();
        host.set_resources(shared.clone());
        host.set_resources_for(CONTACT.id, shared.clone().with(Pool("contact")));
        host.set_resources_for(WEBHOOKS.id, shared.clone().with(Pool("webhooks")));
        host.add(contact.clone()).unwrap();
        host.add(webhooks.clone()).unwrap();
        host.start().await.unwrap();
        assert_eq!(*contact.took.lock().unwrap(), Some(Pool("contact")));
        assert_eq!(*webhooks.took.lock().unwrap(), Some(Pool("webhooks")));
    }

    /// A shared slot plugins register into at `init` (a secrets backend registry, say).
    #[derive(Debug, Clone, Default)]
    struct Slot(Arc<std::sync::Mutex<Vec<&'static str>>>);

    /// Registers its id into [`Slot`] at `init`.
    struct Registers(&'static PluginManifest);

    #[async_trait]
    impl Plugin for Registers {
        fn manifest(&self) -> &'static PluginManifest {
            self.0
        }
        async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
            let slot = cx.resources().require::<Slot>(self.0.id)?;
            slot.0.lock().unwrap().push(self.0.id.as_str());
            Ok(())
        }
        fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
            Ok(Vec::new())
        }
    }

    /// Checks at `started` that [`Slot`] holds `wants`, and records what it saw at `init`.
    struct Checks {
        manifest: &'static PluginManifest,
        wants: &'static str,
        at_init: std::sync::Mutex<Vec<&'static str>>,
    }

    #[async_trait]
    impl Plugin for Checks {
        fn manifest(&self) -> &'static PluginManifest {
            self.manifest
        }
        async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
            let slot = cx.resources().require::<Slot>(self.manifest.id)?;
            *self.at_init.lock().unwrap() = slot.0.lock().unwrap().clone();
            Ok(())
        }
        fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
            Ok(Vec::new())
        }
        async fn started(&self, cx: &PluginContext) -> PluginResult<()> {
            let slot = cx.resources().require::<Slot>(self.manifest.id)?;
            if slot.0.lock().unwrap().contains(&self.wants) {
                Ok(())
            } else {
                Err(PluginError::config(
                    self.manifest.id,
                    format!("`{}` is not registered", self.wants),
                ))
            }
        }
    }

    manifest!(ACCOUNTS_LIKE, "aaa-checks");
    manifest!(BACKEND_LIKE, "zzz-backend");

    /// A check that needs another plugin's registration runs once every plugin has started:
    /// at `init` the later plugin had not registered yet.
    #[tokio::test]
    async fn started_runs_after_every_plugin_registered_and_can_fail_the_boot() {
        for (wants, boots) in [("zzz-backend", true), ("nobody", false)] {
            let checks = Arc::new(Checks {
                manifest: &ACCOUNTS_LIKE,
                wants,
                at_init: std::sync::Mutex::new(Vec::new()),
            });
            let mut host = PluginHost::new();
            host.set_resources(ever_one_plugin_api::Resources::new().with(Slot::default()));
            host.add(checks.clone()).unwrap();
            host.add(Arc::new(Registers(&BACKEND_LIKE))).unwrap();
            let started = host.start().await;
            assert!(
                checks.at_init.lock().unwrap().is_empty(),
                "at init, the later plugin had not registered"
            );
            assert_eq!(started.is_ok(), boots, "{wants}: {started:?}");
            if !boots {
                assert!(started.unwrap_err().to_string().contains("nobody"));
            }
        }
    }

    /// Fail-closed: with no pool in the shared map, a plugin started without its own entry
    /// fails the boot naming itself, and never falls back to anyone else's pool.
    #[tokio::test]
    async fn isolated_resources_without_a_pool_fail_by_name() {
        let shared = ever_one_plugin_api::Resources::new()
            .with(Pool("core"))
            .without::<Pool>();
        let mut host = PluginHost::new();
        host.set_resources(shared.clone());
        host.set_resources_for(CONTACT.id, shared.clone().with(Pool("contact")));
        host.add(taker(&CONTACT)).unwrap();
        host.add(taker(&WEBHOOKS)).unwrap();
        let error = host.start().await.expect_err("webhooks has no pool");
        assert!(
            matches!(&error, PluginError::Init { .. }) && error.to_string().contains("webhooks"),
            "got {error:?}"
        );
    }
}
