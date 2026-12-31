//! `ever-one serve`: the HTTP application.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use ever_one_auth::{SessionResolver, cookies};
use ever_one_core::{Authorizer, Clock, Principal, SystemClock};
use ever_one_db::PgPool;
use ever_one_db::roles::RoleMode;
use ever_one_http_api::{ApiError, PrincipalResolver, PublicUrl, TopicRule};
use ever_one_identity_provider_api::IdentityProviders;
use ever_one_mail_api::MailTransports;
use ever_one_plugin_api::{ActionRegistry, PluginState, Resources};
use ever_one_realtime::{CoalescePolicy, Hub, PublicProjection};
use ever_one_tenancy::{Catalog, TenancyAuthorizer};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::{CompressionLayer, Predicate as _};
use tower_http::sensitive_headers::SetSensitiveRequestHeadersLayer;
use tower_http::trace::TraceLayer;

use crate::composition::{self, Composition};
use crate::config::Config;
use crate::db_roles::{DomainPool, Pools};
use crate::metrics::Metrics;

/// Shared state for the root's own routes.
#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) pool: PgPool,
    pub(crate) hub: Hub,
    pub(crate) topics: Arc<Vec<TopicRule>>,
    pub(crate) coalesce: CoalescePolicy,
    pub(crate) authorizer: Arc<dyn Authorizer>,
    pub(crate) resolver: Arc<dyn PrincipalResolver>,
    pub(crate) metrics: Metrics,
    pub(crate) plugin_states: Arc<Vec<(String, PluginState)>>,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) actions: ActionRegistry,
    /// `ONE_DB_ROLES=isolated`: the plugin domains' pools (for `/metrics`).
    pub(crate) domains: Arc<Vec<DomainPool>>,
    /// The program engine (spec 023), for its measures on `/metrics`.
    pub(crate) programs: Option<ever_one_programs::Engine>,
}

/// Everything `serve` (and `serve --with-worker`) assembles.
pub(crate) struct Assembled {
    pub(crate) router: Router,
    pub(crate) state: AppState,
    pub(crate) projection: PublicProjection,
    pub(crate) composition: Composition,
    /// Every pool the process holds (the core's is also `state.pool`).
    pub(crate) pools: Pools,
}

/// Connects, migrates, starts the plugins and builds the router.
#[allow(
    clippy::too_many_lines,
    reason = "the root's one list of shared resources, then the pools around it"
)]
pub(crate) async fn assemble(config: &Config) -> anyhow::Result<Assembled> {
    // Per-plugin database roles (spec 010): `off` is one pool and migrations at boot, as ever.
    let plan = match config.db_roles.mode {
        RoleMode::Off => None,
        RoleMode::Split | RoleMode::Isolated => Some(crate::db_roles::plan(&config.db_roles)?),
    };
    let mut pools = Pools::open(config, plan.as_ref()).await?;
    if let Err(error) = crate::db_roles::prepare(config, plan.as_ref(), &pools).await {
        pools.close().await;
        return Err(error);
    }
    let pool = pools.core.clone();

    let hub = Hub::new();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    // The program engine (spec 023): plugins take it from the resources to start programs; their
    // definitions are registered once they have started.
    let engine = ever_one_programs::Engine::builder(pool.clone())
        .clock(clock.clone())
        .build();
    let staff = ever_one_staff_api::Staff::new();
    // One permission catalog: the core's tokens plus every installed plugin's declared ones.
    // Spec 044 / H23 decision 4: a hosting plugin's tokens carry the level a role binding grants
    // them from.
    let plugins = composition::plugins();
    let catalog =
        Arc::new(
            Catalog::new(
                plugins
                    .iter()
                    .flat_map(|a| a.plugin.manifest().permissions.iter().copied()),
            )
            .with_hosting(plugins.iter().filter(|a| a.plugin.hosting_verbs()).map(
                |a| ever_one_tenancy::roles::HostingRights {
                    tokens: a.plugin.manifest().permissions,
                    sensitive_reads: a.plugin.sensitive_reads(),
                    extra_verbs: a.plugin.extra_verbs(),
                },
            )),
        );
    let tenancy = TenancyAuthorizer::new(pool.clone(), catalog.clone());
    let actions = ActionRegistry::new();
    let authorizer: Arc<dyn Authorizer> = Arc::new(tenancy.clone());
    let resolver: Arc<dyn PrincipalResolver> = Arc::new(SessionResolver::new(pool.clone()));
    let sealer = Arc::new(match &config.seal_keys {
        Some(_) => seal_ring(config)?,
        None if crate::config::is_loopback(&config.public_url) => {
            tracing::warn!(
                "ONE_SEAL_KEYS not set: using a random key; sealed values (VCS tokens, queued mail) will not survive a restart, and a separate worker process cannot open them"
            );
            ever_one_crypto::Sealer::ephemeral().context("seal key")?
        }
        None => anyhow::bail!(
            "ONE_SEAL_KEYS is required when ONE_PUBLIC_URL is not loopback (generate one with `ever-one keygen`)"
        ),
    });
    let resources = root_map(
        &staff,
        RootHandles {
            pool: pool.clone(),
            hub: hub.clone(),
            clock,
            authorizer: authorizer.clone(),
            resolver: resolver.clone(),
            tenancy: tenancy.clone(),
            actions: actions.clone(),
            catalog,
            engine: engine.clone(),
            sealer,
            public_url: config.public_url.clone(),
        },
    );
    // `ONE_LOGIN_PROVIDERS`: the sign-in providers to offer, in order, set before any registers.
    let identity_providers = resources.get::<IdentityProviders>();
    if let (Some(registry), Some(ids)) = (&identity_providers, &config.login_providers) {
        registry.offer_only(ids.clone());
    }
    // Isolated: the shared map holds no pool, and each plugin gets its own domain's. A plugin
    // left without one fails the boot by name; it never falls back to the core's.
    let resources = if pools.mode == RoleMode::Isolated {
        resources.without::<PgPool>()
    } else {
        resources
    };

    let mut composition = match composition::start(resources, &config.plugins, &pools).await {
        Ok(composition) => composition,
        Err(error) => {
            pools.close().await;
            return Err(error);
        }
    };
    // One's convention is dormant, not failed: a listed provider that did not register is said.
    for id in identity_providers
        .as_ref()
        .map(IdentityProviders::unregistered_offers)
        .unwrap_or_default()
    {
        let env = id.to_uppercase().replace('-', "_");
        tracing::warn!(
            provider = %id,
            "ONE_LOGIN_PROVIDERS lists `{id}`, but no sign-in provider registered under that id \
             (no button): set its credentials (ONE_LOGIN_{env}_CLIENT_ID and \
             ONE_LOGIN_{env}_CLIENT_SECRET, or its plugin's config), or correct the id"
        );
    }
    if let Err(error) = pools.settle(config, &composition.host).await {
        composition.host.stop().await;
        pools.close().await;
        return Err(error);
    }
    // Each action id is in its plugin's namespace (or a declared token prefix): refused at boot.
    match composition.host.actions() {
        Ok(contributed) => actions.register(contributed),
        Err(error) => {
            composition.host.stop().await;
            pools.close().await;
            return Err(error.into());
        }
    }
    let programs = match crate::programs::wire(
        &engine,
        config,
        &composition,
        &pools,
        authorizer.clone(),
        staff,
    ) {
        Ok(programs) => programs,
        Err(error) => {
            composition.host.stop().await;
            pools.close().await;
            return Err(error);
        }
    };
    actions.register(programs.actions());
    composition.surfaces.push(Box::new(programs.surface()));
    let mut assembled = build(
        pool,
        pools,
        hub,
        authorizer,
        resolver,
        tenancy,
        actions,
        composition,
    );
    // Who may name the client address (spec 007 T7), on every request: the address extractor and
    // the refusal log read it from there.
    assembled.router = assembled
        .router
        .layer(axum::Extension(config.client_address.clone()));
    Ok(assembled)
}

/// The handles the root holds, beside its shared slots and registries.
pub(crate) struct RootHandles {
    pub(crate) pool: PgPool,
    pub(crate) hub: Hub,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) authorizer: Arc<dyn Authorizer>,
    pub(crate) resolver: Arc<dyn PrincipalResolver>,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) actions: ActionRegistry,
    pub(crate) catalog: Arc<Catalog>,
    pub(crate) engine: ever_one_programs::Engine,
    pub(crate) sealer: Arc<ever_one_crypto::Sealer>,
    pub(crate) public_url: String,
}

/// The root's map: its shared slots and registries, and the handles it holds. [`assemble`] and the
/// composition's unit both build it here, so the unit sees every type a plugin's map starts from; a
/// handle goes here, never into the map after it.
pub(crate) fn root_map(staff: &ever_one_staff_api::Staff, handles: RootHandles) -> Resources {
    shared_slots(staff)
        .with(handles.pool)
        .with(handles.hub)
        .with(handles.clock)
        .with(handles.authorizer)
        .with(handles.resolver)
        .with(handles.tenancy)
        .with(handles.actions)
        .with(handles.catalog)
        // Plugins start programs through the starter; the engine itself (its pool is the core's)
        // travels under a type only this crate can name.
        .with(ever_one_programs::Starter::new(&handles.engine))
        .with(crate::programs::Runtime(handles.engine))
        .with(handles.sealer)
        .with(PublicUrl(handles.public_url))
}

/// [`root_map`] with stand-in handles (a pool that never connects, a random seal key), for the
/// composition's unit.
#[cfg(test)]
pub(crate) fn root_map_for_tests() -> anyhow::Result<Resources> {
    let pool = ever_one_db::connect_lazy("postgres://unit@127.0.0.1:1/unit", 1)?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let engine = ever_one_programs::Engine::builder(pool.clone())
        .clock(clock.clone())
        .build();
    let catalog = Arc::new(Catalog::new(std::iter::empty::<&str>()));
    let tenancy = TenancyAuthorizer::new(pool.clone(), catalog.clone());
    Ok(root_map(
        &ever_one_staff_api::Staff::new(),
        RootHandles {
            authorizer: Arc::new(tenancy.clone()),
            resolver: Arc::new(SessionResolver::new(pool.clone())),
            pool,
            hub: Hub::new(),
            clock,
            tenancy,
            actions: ActionRegistry::new(),
            catalog,
            engine,
            sealer: Arc::new(ever_one_crypto::Sealer::ephemeral()?),
            public_url: "http://localhost:8080".into(),
        },
    ))
}

/// The root's shared slots and registries, each filled by the plugins that provide it (the handles
/// the root holds, a pool or the hub, are added in [`root_map`]). The composition binds each
/// plugin's copy of a slot (`composition::bind_shared_slots`); its unit fails for a type here that
/// reaches a plugin unbound and is not one of the registries it names.
#[allow(
    clippy::too_many_lines,
    reason = "the root's one list of shared slots; every spec adds its own"
)]
pub(crate) fn shared_slots(staff: &ever_one_staff_api::Staff) -> Resources {
    Resources::new()
        .with(IdentityProviders::new())
        .with(MailTransports::new())
        .with(ever_one_mail_api::MailPreviews::new())
        // Notification channels and the event catalogue (spec 038 / H17): providers and
        // producing plugins fill them at init.
        .with(ever_one_notify_api::NotifyChannels::new())
        .with(ever_one_notify_api::NotifyEvents::new())
        .with(ever_one_model_gateway_api::ModelGateways::new())
        .with(ever_one_app_gateway_api::GatewayApps::new())
        .with(ever_one_app_target_api::PrivateAppHosts::default())
        .with(ever_one_app_gateway_api::GatewayControls::new())
        .with(ever_one_vcs_api::VcsProviders::new())
        .with(ever_one_storage_api::Storages::new())
        .with(ever_one_runner_api::Runners::new())
        .with(ever_one_runner_api::RunnerSelection::new())
        .with(ever_one_runner_api::Tasks::new())
        .with(ever_one_runner_api::JobIdentities::new())
        .with(ever_one_project_registry_api::ProjectDirectory::new())
        // Spec 022 / H01, Q-H01-9: what a project still holds, asked before it is deleted.
        .with(ever_one_project_registry_api::ProjectHolders::new())
        .with(ever_one_secrets_api::SecretsBackends::new())
        .with(ever_one_secrets_api::ExternalManagers::new())
        .with(ever_one_secrets_api::SecretsDirectory::new())
        .with(ever_one_secrets_api::config::ConfigResolver::new())
        .with(ever_one_resources_api::slots::ResourceCatalog::new())
        .with(ever_one_dns_api::Resolvers::new())
        .with(ever_one_dns_api::DnsWriters::new())
        .with(ever_one_deploy_api::DeployTargets::new())
        .with(ever_one_deploy_api::DeploymentReports::new())
        .with(ever_one_deploy_api::job_reports::JobReports::new())
        .with(ever_one_deploy_api::Runtimes::new())
        .with(ever_one_deploy_api::DeployGates::new())
        .with(ever_one_deploy_api::Deployers::new())
        // The workload seam (spec 024 / H03): the adapters by target kind, and the directory an
        // adapter plugin registers its targets through.
        .with(ever_one_deploy_api::workload_target::WorkloadTargets::new())
        .with(ever_one_deploy_api::volume_target::VolumeTargets::new())
        .with(ever_one_deploy_api::volume_target::VolumeKeys::new())
        .with(ever_one_deploy_api::workload_target::TargetDirectory::new())
        .with(ever_one_deploy_api::workload_target::TargetUsage::new())
        .with(ever_one_deploy_api::pipeline::DeployRequests::new())
        .with(ever_one_deploy_api::pipeline::DeployApprovals::new())
        .with(ever_one_deploy_api::approvals::ActionApprovals::new())
        .with(ever_one_approvals_api::ApprovalRecords::default())
        .with(ever_one_approvals_api::ApprovalKinds::default())
        .with(ever_one_deploy_api::pipeline::Builds::new())
        .with(ever_one_deploy_api::pipeline::Snapshots::new())
        .with(ever_one_deploy_api::pipeline::ArtefactChecks::new())
        .with(ever_one_deploy_api::pipeline::AppSigners::new())
        .with(ever_one_deploy_api::pipeline::stages::AppStages::default())
        .with(ever_one_deploy_api::pipeline::PushGates::new())
        // The node command channel (spec 025 / H04): `compute` fills the dispatcher; the node
        // runtime, logs and metrics register sinks for what nodes push.
        .with(ever_one_node_proto::NodeCommands::new())
        .with(ever_one_node_proto::NodeSinks::new())
        .with(ever_one_node_proto::NodeAsks::new())
        // Discovery (spec 080 / H59): the sources plugins register into, and the item kinds (the
        // built-in ones, plus what a plugin that scans something else registers).
        .with(ever_one_discovery_api::Sources::new())
        // A place whose source says it changed: `discovery` listens, sources say.
        .with(ever_one_discovery_api::Changes::new())
        .with(ever_one_discovery_api::ItemKinds::new())
        // Connected accounts (spec 081 / H60): providers, the scan and the credential lender
        // `accounts` installs, importers.
        .with(ever_one_account_api::AccountProviders::new())
        .with(ever_one_account_api::AccountScans::new())
        .with(ever_one_account_api::CredentialLender::new())
        .with(ever_one_importer_api::Importers::new())
        // Operations workflows (spec 082 / H61): the step and trigger kinds plugins register,
        // the hold providers (maintenance windows) and the templates they ship.
        .with(ever_one_flow_api::FlowSteps::new())
        .with(ever_one_flow_api::FlowTriggers::new())
        .with(ever_one_flow_api::Holds::new())
        .with(ever_one_flow_api::FlowTemplates::new())
        // Builds and registry (spec 032 / H11): registry providers, build executors, and the
        // signature check before a deploy (a slot without a verifier refuses only when required).
        .with(ever_one_image_registry_api::ImageRegistries::new())
        .with(ever_one_image_registry_api::PushTargets::new())
        .with(ever_one_image_registry_api::RegistryReaders::new())
        // The built-in registry's grants, minted with the token server's key (decision 27).
        .with(ever_one_image_registry_api::RegistryTokens::new())
        .with(ever_one_edge_api::EdgeNames::new())
        .with(ever_one_edge_api::EdgeRefresh::new())
        .with(ever_one_edge_api::EdgeGates::new())
        .with(ever_one_edge_api::tunnel::RelayMeters::new())
        // Where the relay bound its listeners (its settings may name port 0).
        .with(ever_one_edge_api::tunnel::RelayListeners::new())
        // Backups (spec 036 / H15): destination providers, sources, H29's physical archives,
        // and the backups-first gate (one provider: `backups`).
        .with(ever_one_backup_api::BackupDestinations::new())
        .with(ever_one_backup_api::BackupProofs::new())
        .with(ever_one_backup_api::BackupSources::new())
        .with(ever_one_backup_api::PhysicalProofs::new())
        .with(ever_one_build_api::BuildExecutors::new())
        // The attached clusters' clients, filled by `kubernetes`, used by `builder-kubernetes`.
        .with(ever_one_k8s_apply::attached::AttachedClusters::new())
        .with(ever_one_build_api::ImageVerifiers::new())
        .with(ever_one_build_api::ImageSigners::new())
        .with(ever_one_logs_api::LogSinks::new())
        .with(ever_one_logs_api::address::ClientAddresses::new())
        .with(ever_one_logs_api::count::LogCounts::new())
        .with(ever_one_metrics_api::MetricsStores::new())
        .with(ever_one_metrics_api::MetricPushers::new())
        .with(ever_one_logs_api::drain::LogDrains::new())
        .with(ever_one_payments_api::PaymentsProviders::new())
        .with(ever_one_billing_api::Metering::new())
        .with(ever_one_billing_api::BillingGates::new())
        .with(ever_one_cloud_api::Clouds::new())
        .with(ever_one_webhooks_api::WebhookSenders::new())
        .with(staff.clone())
        .with(ever_one_flags_api::Flags::new())
        .with(ever_one_analytics_api::Analytics::new())
        .with(ever_one_provisioner_api::ProvisionerBackends::new())
        .with(ever_one_provisioner_api::ExportGates::new())
        .with(ever_one_provisioner_api::InferenceCostSources::new())
        // The resource model's slots (spec 022 / H01): kinds, releases, per-ref instances,
        // placement validation and the global id lookup.
        .with(ever_one_resources_api::ResourceKinds::new())
        .with(ever_one_resources_api::Releases::new())
        .with(ever_one_resources_api::Resources::new())
        .with(ever_one_resources_api::Placement::new())
        .with(ever_one_resources_api::ObjectResolvers::new())
        .with(ever_one_resources_api::ManifestFormats::new())
        // Sources (spec 029 / H08): the resource reader and spec checks the `sources` plugin
        // uses, and the checkout and resolver slots builds and deployments reach sources by.
        .with(ever_one_resources_api::ResourceSpecs::new())
        .with(ever_one_resources_api::SpecChecks::new())
        .with(ever_one_resources_api::PlacementChecks::new())
        // Previews (spec 033 / H12 decision 15): the template resources a preview shares, filled
        // by the `previews` plugin.
        .with(ever_one_resources_api::PreviewShares::new())
        .with(ever_one_resources_api::ClusterNamespaces::new())
        // Which running resources read a value (spec 035 / H14), filled by `secrets`.
        .with(ever_one_secrets_api::drift::ConfigDrift::new())
        // Managed databases (spec 035 / H14): the engine drivers, filled by the `db-*` plugins.
        .with(ever_one_database_engine_api::EngineDrivers::new())
        .with(ever_one_vcs_api::SourceCheckout::new())
        .with(ever_one_vcs_api::SourceResolver::new())
        .with(ever_one_vcs_api::SourceHooks::new())
        // One-flow Git deploy (spec 083 / H62): repository reads before anything is bound (filled
        // by `sources`), the pre-flight checks the owning plugins register, and the explainers.
        .with(ever_one_vcs_api::RepoReader::new())
        // GitOps targets (spec 028 / H07): changes proposed through a workspace connection.
        .with(ever_one_vcs_api::RepoWriter::new())
        // ... and the fleet render a `fleet-v1` target proposes (filled by `apps`, H07).
        .with(ever_one_resources_api::fleet::FleetApps::new())
        .with(ever_one_preflight_api::PreflightChecks::new())
        .with(ever_one_preflight_api::Explainers::new())
}

/// Builds the router from a started composition (separate from [`assemble`] for tests).
#[allow(
    clippy::too_many_arguments,
    reason = "each handle the root assembled, passed once"
)]
pub(crate) fn build(
    pool: PgPool,
    pools: Pools,
    hub: Hub,
    authorizer: Arc<dyn Authorizer>,
    resolver: Arc<dyn PrincipalResolver>,
    tenancy: TenancyAuthorizer,
    actions: ActionRegistry,
    composition: Composition,
) -> Assembled {
    let topics: Vec<TopicRule> = composition
        .surfaces
        .iter()
        .flat_map(|s| s.topics().iter().copied())
        .collect();
    let projection = PublicProjection::nothing().with_rules(
        composition
            .surfaces
            .iter()
            .flat_map(|s| s.event_fields().iter().copied()),
    );
    let coalesce = CoalescePolicy::none().with_types(
        composition
            .surfaces
            .iter()
            .flat_map(|s| s.gauges().iter().copied()),
    );
    let plugin_states = composition
        .host
        .plugins()
        .map(|p| {
            let id = p.manifest().id;
            (
                id.as_str().to_owned(),
                composition.host.state(id).unwrap_or(PluginState::Errored),
            )
        })
        .collect();

    let state = AppState {
        pool,
        hub,
        topics: Arc::new(topics),
        coalesce,
        authorizer,
        resolver,
        metrics: Metrics::default(),
        plugin_states: Arc::new(plugin_states),
        tenancy,
        actions,
        domains: Arc::new(pools.domains.clone()),
        programs: composition
            .host
            .resources()
            .get::<crate::programs::Runtime>()
            .map(|r| r.0),
    };

    let areas = v1_areas(&composition);
    let mut api = Router::new()
        .route("/openapi.json", get(openapi))
        .route("/plugins", get(plugins))
        .route("/actions", get(crate::actions::list))
        .route("/actions/{name}", axum::routing::post(crate::actions::run))
        .with_state(state.clone());
    let mut root = Router::new();
    for surface in &composition.surfaces {
        api = api.nest(&format!("/{}", surface.plugin().as_str()), surface.router());
        if let Some(extra) = surface.root_router() {
            root = root.merge(extra);
        }
    }

    let mut router = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .route("/metrics", get(crate::metrics::render))
        .route("/rt/sse", get(crate::realtime::sse))
        .with_state(state.clone())
        .nest("/v1", api.fallback(not_found))
        .merge(root);

    router = crate::spa::mount(router);
    for layer in crate::security::layers() {
        router = router.layer(layer);
    }
    let router = router
        .layer(middleware::from_fn(no_store))
        .layer(middleware::from_fn(csrf))
        .layer(middleware::from_fn_with_state(areas, refusals))
        .layer(middleware::from_fn_with_state(state.clone(), principal))
        .layer(middleware::from_fn_with_state(state.clone(), count))
        .layer(middleware::from_fn(request_meta))
        // Never wrap a protocol switch: a compressed 101 stalls every WebSocket frame after it.
        .layer(CompressionLayer::new().compress_when(
            tower_http::compression::predicate::DefaultPredicate::new().and(
                |status: StatusCode, _: http::Version, _: &http::HeaderMap, _: &http::Extensions| {
                    status != StatusCode::SWITCHING_PROTOCOLS
                },
            ),
        ))
        .layer(CatchPanicLayer::new())
        .layer(TraceLayer::new_for_http())
        // Defence in depth (spec 009 decision 11): whatever logs a request marks these headers
        // sensitive, so a debug-level trace never prints a key, a job token or a session cookie.
        .layer(SetSensitiveRequestHeadersLayer::new([
            http::header::AUTHORIZATION,
            http::header::COOKIE,
            http::HeaderName::from_static("x-one-upload"),
        ]));

    Assembled {
        router,
        state,
        projection,
        composition,
        pools,
    }
}

/// The areas a refusal may name under `/v1`: the platform's own routes and each plugin's mount.
fn v1_areas(composition: &Composition) -> Arc<Vec<String>> {
    let mut areas: Vec<String> = ["openapi.json", "plugins", "actions"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    areas.extend(
        composition
            .surfaces
            .iter()
            .map(|s| s.plugin().as_str().to_owned()),
    );
    Arc::new(areas)
}

/// The platform's own areas outside `/v1`, as a refusal names them.
const ROOT_AREAS: [&str; 10] = [
    "/rt/sse",
    "/rt/presence",
    "/rt/console",
    "/rt/edge",
    "/oauth",
    "/api",
    "/mcp",
    "/.well-known",
    "/healthz",
    "/metrics",
];

/// Where access was refused, from a fixed vocabulary: `/v1/<plugin>` for a mounted plugin (or
/// the platform's own `/v1` routes, `v1_areas`), one of [`ROOT_AREAS`], or `other`. A path is
/// text the caller writes, and a full one can carry a token (`/v1/console/otlp/{token}/…`), so
/// none of it reaches the log unless it names something that exists.
pub(crate) fn area_of(path: &str, v1_areas: &[String]) -> String {
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    let (first, second) = (segments.next(), segments.next());
    if first == Some("v1") {
        return second
            .filter(|s| v1_areas.iter().any(|a| a == s))
            .map_or_else(|| "/v1/other".to_owned(), |a| format!("/v1/{a}"));
    }
    let (first, second) = (first.unwrap_or_default(), second.unwrap_or_default());
    let (two, one) = (format!("/{first}/{second}"), format!("/{first}"));
    ROOT_AREAS
        .iter()
        .find(|area| **area == two)
        .or_else(|| ROOT_AREAS.iter().find(|area| **area == one))
        .map_or_else(|| "other".to_owned(), |area| (*area).to_owned())
}

/// Logs every refused request (403) as a security event: who, from where, and which area
/// (ASVS 7.1, security walkthrough item 23). It runs inside the principal layer, so it knows the
/// caller, and outside the CSRF check, so a refused cross-site write is logged too.
async fn refusals(
    State(v1_areas): State<Arc<Vec<String>>>,
    request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let area = area_of(request.uri().path(), &v1_areas);
    let caller = match request.extensions().get::<Principal>() {
        Some(Principal::Account { account, .. }) => format!("account:{account}"),
        Some(Principal::WorkspaceSession {
            account, workspace, ..
        }) => format!("account:{account} sso-session:{workspace}"),
        Some(Principal::ApiKey { account, key, .. }) => format!("account:{account} key:{key}"),
        Some(Principal::Assistant { on_behalf_of, .. }) => format!("assistant for {on_behalf_of}"),
        Some(Principal::System) => "system".into(),
        Some(Principal::Anonymous) | None => "anonymous".into(),
        Some(_) => "other".into(),
    };
    let ip = ever_one_http_api::client_ip(request.headers(), request.extensions());
    let response = next.run(request).await;
    if response.status() == StatusCode::FORBIDDEN {
        tracing::warn!(target: ever_one_http_api::SECURITY_LOG, event = "access_denied",
            %method, %area, %caller, %ip);
    }
    response
}

/// Resolves the principal once per request and stores it for the extractors.
async fn principal(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let (mut parts, body) = request.into_parts();
    // A credential that is recognised but refused (a paused key) is answered here, as itself.
    let principal = match state.resolver.resolve_or_refuse(&parts).await {
        Ok(principal) => principal,
        Err(refusal) => return refusal.into_response(),
    };
    parts.extensions.insert(principal);
    next.run(Request::from_parts(parts, body)).await
}

/// Double-submit CSRF check: a cookie-authenticated request that changes state must echo the
/// `one_csrf` cookie in the `x-one-csrf` header. Cross-site pages can make the browser send the
/// cookies but cannot read them, so they cannot forge the header. API keys (Bearer) are exempt —
/// browsers never attach them on their own.
async fn csrf(request: Request, next: Next) -> Response {
    let safe = matches!(
        *request.method(),
        http::Method::GET | http::Method::HEAD | http::Method::OPTIONS
    );
    // Every cookie session, account-wide or a team's SSO one (spec 011): both ride on cookies.
    let by_cookie = request
        .extensions()
        .get::<Principal>()
        .is_some_and(Principal::is_browser);
    if !safe && by_cookie {
        let cookie = cookies::read(request.headers(), cookies::CSRF);
        let header = request
            .headers()
            .get(cookies::CSRF_HEADER)
            .and_then(|v| v.to_str().ok());
        let ok = matches!((cookie.as_deref(), header), (Some(c), Some(h)) if !c.is_empty()
            && ever_one_auth::tokens::constant_time_eq(c, h));
        if !ok {
            return ApiError::forbidden("missing or wrong CSRF token (x-one-csrf)").into_response();
        }
    }
    next.run(request).await
}

/// API answers carry keys, tokens and personal data: nothing between the browser and the server may
/// keep them (spec 007 T15). A route that sets its own cache policy (stored files) keeps it.
async fn no_store(request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let api = path.starts_with("/v1/") || path.starts_with("/oauth/") || path.starts_with("/api/");
    let mut response = next.run(request).await;
    if api && !response.headers().contains_key(http::header::CACHE_CONTROL) {
        response.headers_mut().insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
    }
    response
}

/// Names the request (`req_…`, answered as `x-request-id`) and the caller's network, and serves it
/// within them, so whatever it audits records both (spec 044 / H23 decision 22). The id is the
/// server's own: a header a client sends is not trusted to name it.
async fn request_meta(request: Request, next: Next) -> Response {
    let id = format!("req_{}", ulid::Ulid::new().to_string().to_lowercase());
    let client = ever_one_http_api::client_ip(request.headers(), request.extensions());
    let meta = ever_one_plugin_api::request::RequestMeta {
        id: id.clone(),
        client_net: client.0.map(|_| client.network_key()),
    };
    let mut response = ever_one_plugin_api::request::within(meta, next.run(request)).await;
    if let Ok(value) = http::HeaderValue::from_str(&id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

async fn count(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    state.metrics.record(response.status());
    response
}

async fn not_found() -> impl IntoResponse {
    ever_one_http_api::ApiError::not_found("no such route")
}

/// Whether the request carries the operator's `ONE_METRICS_TOKEN` (`Authorization: Bearer …`).
/// Without a token configured, operational detail stays as open as it was (cluster scraping).
pub(crate) fn operator(headers: &http::HeaderMap) -> bool {
    static TOKEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let Some(token) = TOKEN
        .get_or_init(|| {
            std::env::var("ONE_METRICS_TOKEN")
                .ok()
                .filter(|t| !t.trim().is_empty())
        })
        .as_deref()
    else {
        return true;
    };
    headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|presented| ever_one_auth::tokens::constant_time_eq(presented, token))
}

/// Ready or not for everyone; which plugins failed only for the operator (spec 007 T13).
async fn readyz(State(state): State<AppState>, headers: http::HeaderMap) -> Response {
    let db = sqlx::query("SELECT 1").execute(&state.pool).await.is_ok();
    let plugins: Vec<_> = state
        .plugin_states
        .iter()
        .map(|(id, s)| json!({ "id": id, "state": format!("{s:?}") }))
        .collect();
    let all_active = state
        .plugin_states
        .iter()
        .all(|(_, s)| *s == PluginState::Active);
    let status = if db && all_active {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    if !operator(&headers) {
        let ready = if status == StatusCode::OK {
            "ready"
        } else {
            "not-ready"
        };
        return (status, Json(json!({ "status": ready }))).into_response();
    }
    (status, Json(json!({ "db": db, "plugins": plugins }))).into_response()
}

async fn openapi() -> impl IntoResponse {
    Json(crate::openapi::document(
        &composition::surfaces_without_state(),
    ))
}

async fn plugins() -> impl IntoResponse {
    Json(composition::describe_public())
}

/// Runs the server until Ctrl-C / SIGTERM.
pub(crate) async fn serve(config: Config, with_worker: bool) -> anyhow::Result<()> {
    development_on_purpose(&config, std::env::var("ONE_DEV").is_ok_and(|v| v == "1"))?;
    addresses_on_purpose(&config)?;
    public_key_stays_here(&config)?;
    let assembled = assemble(&config).await?;
    let cancel = CancellationToken::new();

    let jobs = with_worker.then(|| crate::worker::Jobs::from_host(&assembled.composition.host));
    // Spec 056 decisions 27 and 28a: in `one_replica` before it serves or works, with what its
    // build's consumers want, even when this process runs none of them.
    let (replica, consumers) = match &jobs {
        Some(jobs) => (Arc::clone(&jobs.replica), Arc::clone(&jobs.consumers)),
        None => (
            Arc::default(),
            Arc::new(crate::worker::consumers_of(&assembled.composition.host)),
        ),
    };
    let beat = crate::replica::start(
        replica,
        assembled.state.pool.clone(),
        if with_worker { "serve+worker" } else { "serve" },
        consumers,
        cancel.clone(),
    )
    .await
    .context("register this replica (one_replica)")?;
    let worker = jobs.map(|jobs| {
        tokio::spawn(crate::worker::run(
            assembled.state.pool.clone(),
            assembled.projection.clone(),
            jobs,
            cancel.clone(),
        ))
    });
    // Spec 014: the platform listener (mTLS, caller certificates), when ONE_PLATFORM_BIND is set.
    let platform = match crate::platform::ListenerConfig::from_env()? {
        Some(listener) => {
            Some(crate::platform::start(&listener, &assembled.composition, cancel.clone()).await?)
        }
        None => None,
    };
    // Spec 017: the instance listener (mTLS, instance certificates), when ONE_INFERENCE_BIND is set.
    let instances = match crate::platform::InstanceListenerConfig::from_env()? {
        Some(listener) => Some(
            crate::platform::start_instance(&listener, &assembled.composition, cancel.clone())
                .await?,
        ),
        None => None,
    };
    // Every serving process feeds its own SSE subscribers from the outbox (LISTEN/NOTIFY).
    let fanout = tokio::spawn(crate::fanout::run(
        assembled.state.pool.clone(),
        assembled.state.hub.clone(),
        assembled.projection.clone(),
        cancel.clone(),
    ));

    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("bind {}", config.bind))?;
    tracing::info!(bind = %config.bind, web = %config.web_dir.display(), with_worker, "ever-one serving");

    let shutdown = cancel.clone();
    // The peer address reaches handlers that must check it (mail capture, spec 007 T3).
    axum::serve(
        listener,
        assembled
            .router
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        shutdown.cancel();
    })
    .await
    .context("serve")?;

    if let Some(worker) = worker {
        let _ = tokio::time::timeout(Duration::from_secs(10), worker).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), beat).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), fanout).await;
    if let Some(platform) = platform {
        let _ = tokio::time::timeout(Duration::from_secs(2), platform).await;
    }
    if let Some(instances) = instances {
        let _ = tokio::time::timeout(Duration::from_secs(2), instances).await;
    }
    let mut composition = assembled.composition;
    composition.host.stop().await;
    Ok(())
}

/// Development behaviour (a throwaway seal key, mail capture and previews, private webhook targets,
/// the in-process runner) follows a loopback public URL. A server listening on a network interface
/// must not get it by accident: that takes `ONE_DEV=1` (spec 007 T3).
fn development_on_purpose(config: &Config, dev: bool) -> anyhow::Result<()> {
    if crate::config::is_loopback(&config.public_url) && !config.bind.ip().is_loopback() && !dev {
        anyhow::bail!(
            "ONE_PUBLIC_URL ({}) is a development address, but ONE_BIND ({}) listens on the \
             network: set ONE_PUBLIC_URL to the address people use, bind 127.0.0.1, or set \
             ONE_DEV=1 for a development server other machines can reach",
            config.public_url,
            config.bind
        );
    }
    Ok(())
}

/// Off loopback, the per-address limits are only as good as the address (spec 007 T7): the operator
/// says which peers may name it. Without that, either every caller is the proxy's address or each
/// names its own, so `serve` refuses to start.
fn addresses_on_purpose(config: &Config) -> anyhow::Result<()> {
    let rule = &config.client_address;
    if !crate::config::is_loopback(&config.public_url) && !rule.configured() {
        anyhow::bail!(
            "ONE_TRUSTED_PROXIES is not set, but ONE_PUBLIC_URL ({}) is not this machine: say \
             which peers may name the client address (your proxy's or ingress's ranges, such as \
             10.0.0.0/8; `*` when nothing reaches this server except through the proxy; `none` \
             when nothing is in front of it), and set ONE_CLIENT_IP_HEADER to the header that \
             proxy writes",
            ever_one_http_api::PublicUrl(config.public_url.clone()).shown()
        );
    }
    if rule.configured() && rule.believes_any_header() && rule.header().is_none() {
        tracing::warn!(
            "ONE_CLIENT_IP_HEADER not set: from a trusted proxy, cf-connecting-ip, x-real-ip and x-forwarded-for are all believed, and a proxy passes on the ones it does not write itself; set it to the header your proxy writes (cf-connecting-ip behind Cloudflare)"
        );
    }
    Ok(())
}

/// The seal key the e2e tests and the `justfile`'s local stack share. It is public: it is in this
/// repository, so it seals nothing that leaves this machine.
pub(crate) const PUBLIC_SEAL_KEYS: &str = "e2e:AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";

/// The id `sealer` gives the public key, if it holds it: found by its bytes, whatever its id.
fn public_key_in(sealer: &ever_one_crypto::Sealer) -> Option<String> {
    let public = ever_one_crypto::Sealer::from_spec(PUBLIC_SEAL_KEYS).ok()?;
    sealer.shared_key(&public).map(str::to_owned)
}

/// The ring `ONE_SEAL_KEYS` names, refused when it holds the public key and this is not this
/// machine's own installation. `serve`, the worker and `reseal` all load it here.
pub(crate) fn seal_ring(config: &Config) -> anyhow::Result<ever_one_crypto::Sealer> {
    let spec = config
        .seal_keys
        .as_deref()
        .context("ONE_SEAL_KEYS is not set")?;
    let sealer = ever_one_crypto::Sealer::from_spec(spec).context("ONE_SEAL_KEYS")?;
    seal_keys_fit(&sealer, &config.public_url)?;
    Ok(sealer)
}

fn seal_keys_fit(sealer: &ever_one_crypto::Sealer, public_url: &str) -> anyhow::Result<()> {
    let Some(kid) = public_key_in(sealer) else {
        return Ok(());
    };
    anyhow::ensure!(
        crate::config::is_loopback(public_url),
        "ONE_SEAL_KEYS holds the public test key (as `{kid}`; the e2e tests and `just stack` use \
         it), but ONE_PUBLIC_URL ({}) is not this machine: generate a key of your own with \
         `ever-one keygen`",
        ever_one_http_api::PublicUrl(public_url.to_owned()).shown()
    );
    tracing::warn!(
        kid = %kid,
        "ONE_SEAL_KEYS holds the public test key: anyone can open what it seals (VCS tokens, webhook secrets, queued mail); for this machine's development only"
    );
    Ok(())
}

/// The public key is for a server nobody else reaches: refused on a network bind, `ONE_DEV=1`
/// or not (a development stack behind a tunnel holds other people's credentials).
fn public_key_stays_here(config: &Config) -> anyhow::Result<()> {
    let public = config
        .seal_keys
        .as_deref()
        .and_then(|spec| ever_one_crypto::Sealer::from_spec(spec).ok())
        .and_then(|sealer| public_key_in(&sealer));
    if let Some(kid) = public {
        anyhow::ensure!(
            config.bind.ip().is_loopback(),
            "ONE_SEAL_KEYS holds the public test key (as `{kid}`), but ONE_BIND ({}) listens on \
             the network: bind 127.0.0.1, or generate a key of your own with `ever-one keygen`",
            config.bind
        );
    }
    Ok(())
}

pub(crate) async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::development_on_purpose;
    use crate::config::Config;

    fn config(bind: &str, public_url: &str) -> Config {
        Config {
            database_url: String::new(),
            bind: bind.parse().unwrap(),
            web_dir: std::path::PathBuf::new(),
            public_url: public_url.into(),
            db_max_connections: 1,
            plugins: serde_json::json!({}),
            seal_keys: None,
            db_roles: crate::config::DbRolesConfig::off(),
            client_address: ever_one_http_api::ClientAddressRule::default(),
            login_providers: None,
        }
    }

    #[test]
    fn a_refusal_is_logged_by_area_never_by_path() {
        let v1 = ["teams".to_owned(), "console".to_owned()];
        let area = |path: &str| super::area_of(path, &v1);
        assert_eq!(area("/v1/teams/abc/audit"), "/v1/teams");
        assert_eq!(
            area("/v1/console/otlp/secret-token/v1/traces"),
            "/v1/console",
            "a token in a path never reaches the log"
        );
        assert_eq!(area("/rt/sse"), "/rt/sse");
        assert_eq!(area("/rt/edge/tunnel/01kfz"), "/rt/edge");
        assert_eq!(area("/oauth/mcp/token"), "/oauth");
        assert_eq!(area("/mcp"), "/mcp");
        for written in [
            "/v1/forged\"words",
            "/v1/forged=area:x{y}",
            "/v1/teamsx",
            "/rt/forged",
            "/forged/words",
            "/",
            "",
        ] {
            assert!(
                matches!(area(written).as_str(), "/v1/other" | "other"),
                "{written}: {}",
                area(written)
            );
        }
        let long = format!("/v1/{}", "x".repeat(65_000));
        assert_eq!(area(&long), "/v1/other");
    }

    #[test]
    fn the_public_test_seal_key_never_leaves_this_machine() {
        use ever_one_crypto::{Sealer, generate_key_spec};
        let bytes = super::PUBLIC_SEAL_KEYS.split_once(':').unwrap().1;
        // Under its own id, renamed, upper-cased, or bare (which `from_spec` calls `k1`).
        for public in [
            super::PUBLIC_SEAL_KEYS.to_owned(),
            format!("prod:{bytes}"),
            format!("E2E:{bytes}"),
            bytes.to_owned(),
        ] {
            let ring = Sealer::from_spec(&format!("{},{public}", generate_key_spec("k9").unwrap()))
                .unwrap();
            assert!(
                super::seal_keys_fit(&ring, "https://one-app.ever.co").is_err(),
                "{public}"
            );
            assert!(super::seal_keys_fit(&ring, "http://localhost:8970").is_ok());
            assert!(
                super::seal_keys_fit(&ring, "https://127.0.0.1:8970@one-app.ever.co").is_err(),
                "a user name is not the host"
            );
        }
        let own = Sealer::from_spec(&generate_key_spec("e2e").unwrap()).unwrap();
        assert!(
            super::seal_keys_fit(&own, "https://one-app.ever.co").is_ok(),
            "the id alone is not the public key"
        );
        // A development server on a network bind does not take it, `ONE_DEV=1` or not.
        let mut dev = config("0.0.0.0:8080", "http://localhost:8080");
        dev.seal_keys = Some(super::PUBLIC_SEAL_KEYS.into());
        assert!(super::public_key_stays_here(&dev).is_err());
        dev.bind = "127.0.0.1:8970".parse().unwrap();
        assert!(super::public_key_stays_here(&dev).is_ok());
    }

    #[test]
    fn off_loopback_the_operator_says_who_names_the_address() {
        use ever_one_http_api::ClientAddressRule;
        let mut c = config("0.0.0.0:8080", "https://one-app.ever.co");
        assert!(
            super::addresses_on_purpose(&c).is_err(),
            "spec 007 T7: nothing said"
        );
        c.client_address = ClientAddressRule::parse(Some("cf-connecting-ip"), None).unwrap();
        assert!(
            super::addresses_on_purpose(&c).is_err(),
            "a header alone says nothing about who may write it"
        );
        for proxies in ["10.0.0.0/8", "*", "none"] {
            c.client_address =
                ClientAddressRule::parse(Some("cf-connecting-ip"), Some(proxies)).unwrap();
            assert!(super::addresses_on_purpose(&c).is_ok(), "{proxies}");
        }
        assert!(
            super::addresses_on_purpose(&config("127.0.0.1:8970", "http://localhost:8970")).is_ok(),
            "local development"
        );
    }

    /// The boot refusals off loopback name the public URL without the user name or password written
    /// in it (the URLs that carry one are never loopback).
    #[test]
    fn a_boot_refusal_never_shows_the_public_urls_user_name_or_password() {
        use ever_one_crypto::{Sealer, generate_key_spec};
        let url = "https://admin:s3cret@one-app.ever.co";
        let addresses = super::addresses_on_purpose(&config("0.0.0.0:8080", url))
            .map_or_else(|e| e.to_string(), |()| String::new());
        let ring = Sealer::from_spec(&format!(
            "{},{}",
            generate_key_spec("k9").unwrap(),
            super::PUBLIC_SEAL_KEYS
        ))
        .unwrap();
        let seal =
            super::seal_keys_fit(&ring, url).map_or_else(|e| e.to_string(), |()| String::new());
        for refused in [addresses, seal] {
            assert!(refused.contains("https://one-app.ever.co"), "{refused}");
            for secret in ["admin", "s3cret"] {
                assert!(!refused.contains(secret), "{secret}: {refused}");
            }
        }
    }

    #[test]
    fn development_mode_is_never_an_accident_on_a_network_bind() {
        assert!(
            development_on_purpose(&config("127.0.0.1:8970", "http://localhost:8970"), false)
                .is_ok()
        );
        assert!(
            development_on_purpose(&config("0.0.0.0:8080", "https://one-app.ever.co"), false)
                .is_ok()
        );
        assert!(
            development_on_purpose(&config("0.0.0.0:8080", "http://localhost:8080"), false)
                .is_err(),
            "spec 007 T3: the image's defaults without ONE_PUBLIC_URL"
        );
        assert!(
            development_on_purpose(&config("0.0.0.0:8080", "http://localhost:8080"), true).is_ok()
        );
    }
}
