//! The composition root: which plugins this build contains.
//!
//! One function, one list. Adding a plugin is a cargo feature, a crate, and a line in [`plugins`];
//! removing one is deleting that line (or turning the feature off). Nothing else in the workspace
//! changes — which is the practical meaning of "everything is a plugin".

use anyhow::Context as _;
use ever_one_db::PgPool;
use ever_one_http_api::HttpSurface;
use ever_one_plugin_api::{BoxedPlugin, MigrationSet, Resources};
use ever_one_plugin_host::PluginHost;
use serde::Serialize;

/// One plugin as the root assembles it: the lifecycle half and, optionally, the HTTP half.
pub(crate) struct Assembled {
    pub(crate) plugin: BoxedPlugin,
    pub(crate) surface: Option<Box<dyn HttpSurface>>,
}

/// A plugin with an HTTP surface: the same `Arc` serves both halves.
macro_rules! with_surface {
    ($out:ident, $feature:literal, $ctor:expr) => {
        #[cfg(feature = $feature)]
        {
            let plugin = std::sync::Arc::new($ctor);
            $out.push(Assembled {
                plugin: plugin.clone(),
                surface: Some(Box::new(plugin)),
            });
        }
    };
}

/// A plugin without routes (transports, sign-in providers).
macro_rules! headless {
    ($out:ident, $feature:literal, $ctor:expr) => {
        #[cfg(feature = $feature)]
        $out.push(Assembled {
            plugin: std::sync::Arc::new($ctor),
            surface: None,
        });
    };
}

/// Every plugin this build includes, freshly constructed.
///
/// One line per plugin, grouped by phase: it is a list, and it grows with the platform.
#[allow(
    clippy::too_many_lines,
    reason = "a flat list of plugins, one line each"
)]
pub(crate) fn plugins() -> Vec<Assembled> {
    #[allow(unused_mut, reason = "empty when every plugin feature is off")]
    let mut out: Vec<Assembled> = Vec::new();

    with_surface!(
        out,
        "plugin-hello",
        ever_one_plugin_hello::HelloPlugin::new()
    );

    // Identity and teams (phase 1).
    with_surface!(out, "plugin-auth", ever_one_plugin_auth::AuthPlugin::new());
    with_surface!(
        out,
        "plugin-teams",
        ever_one_plugin_teams::TeamsPlugin::new()
    );
    with_surface!(
        out,
        "plugin-account",
        ever_one_plugin_account::AccountPlugin::new()
    );
    with_surface!(out, "plugin-mail", ever_one_plugin_mail::MailPlugin::new());
    with_surface!(
        out,
        "plugin-notifications",
        ever_one_plugin_notifications::NotificationsPlugin::new()
    );
    // A notification channel kept in memory (spec 038 / H17), opt-in: tests and offline work.
    headless!(
        out,
        "plugin-notify-fake",
        ever_one_plugin_notify_fake::NotifyFakePlugin::new()
    );
    // Notification channels for team chat (spec 038 / H17 decision 6).
    headless!(
        out,
        "plugin-notify-chat",
        ever_one_plugin_notify_chat::NotifyChatPlugin::new()
    );
    // Notification channels for push services (spec 038 / H17 decision 6).
    headless!(
        out,
        "plugin-notify-push",
        ever_one_plugin_notify_push::NotifyPushPlugin::new()
    );
    // A notification channel for paging services (spec 038 / H17 decision 6).
    headless!(
        out,
        "plugin-notify-paging",
        ever_one_plugin_notify_paging::NotifyPagingPlugin::new()
    );

    with_surface!(
        out,
        "plugin-storage-fs",
        ever_one_plugin_storage_fs::FsStoragePlugin::new()
    );
    // Registered after storage-fs: a configured bucket becomes the default store.
    with_surface!(
        out,
        "plugin-storage-s3",
        ever_one_plugin_storage_s3::S3StoragePlugin::new()
    );

    // Console + runners (phase 3).
    with_surface!(
        out,
        "plugin-console",
        ever_one_plugin_console::ConsolePlugin::new()
    );
    headless!(
        out,
        "plugin-runner-local",
        ever_one_plugin_runner_local::LocalRunnerPlugin::new()
    );
    headless!(
        out,
        "plugin-runner-docker",
        ever_one_plugin_runner_docker::DockerRunnerPlugin::new()
    );
    headless!(
        out,
        "plugin-runner-k8s",
        ever_one_plugin_runner_k8s::K8sRunnerPlugin::new()
    );
    headless!(
        out,
        "plugin-runner-triggerdev",
        ever_one_plugin_runner_triggerdev::TriggerRunnerPlugin::new()
    );

    // Projects + assistant (phase 2).
    with_surface!(
        out,
        "plugin-projects",
        ever_one_plugin_projects::ProjectsPlugin::new()
    );
    with_surface!(
        out,
        "plugin-vcs-github",
        ever_one_plugin_vcs_github::GitHubPlugin::new()
    );
    with_surface!(
        out,
        "plugin-vcs-fake",
        ever_one_plugin_vcs_fake::FakeVcsPlugin::new()
    );
    with_surface!(
        out,
        "plugin-assistant",
        ever_one_plugin_assistant::AssistantPlugin::new()
    );
    headless!(
        out,
        "plugin-model-openrouter",
        ever_one_plugin_model_openrouter::OpenRouterPlugin::new()
    );
    headless!(
        out,
        "plugin-model-fake",
        ever_one_plugin_model_fake::FakeModelPlugin::new()
    );

    headless!(
        out,
        "plugin-mail-smtp",
        ever_one_plugin_mail_smtp::SmtpPlugin::new()
    );
    headless!(
        out,
        "plugin-mail-resend",
        ever_one_plugin_mail_resend::ResendPlugin::new()
    );
    headless!(
        out,
        "plugin-login-github",
        ever_one_plugin_login_github::plugin()
    );
    headless!(
        out,
        "plugin-login-google",
        ever_one_plugin_login_google::plugin()
    );
    headless!(
        out,
        "plugin-login-linkedin",
        ever_one_plugin_login_linkedin::plugin()
    );
    headless!(
        out,
        "plugin-login-facebook",
        ever_one_plugin_login_facebook::plugin()
    );

    // Operational surfaces (phase 4). Backends and targets register into their contracts'
    // registries; the surfaces never name them.
    with_surface!(
        out,
        "plugin-secrets",
        ever_one_plugin_secrets::SecretsPlugin::new()
    );
    headless!(
        out,
        "plugin-secrets-ever",
        ever_one_plugin_secrets_ever::EverSecretsPlugin::new()
    );
    headless!(
        out,
        "plugin-secrets-openbao",
        ever_one_plugin_secrets_openbao::OpenBaoSecretsPlugin::new()
    );
    headless!(
        out,
        "plugin-secrets-github",
        ever_one_plugin_secrets_github::GithubSecretsPlugin::new()
    );
    with_surface!(
        out,
        "plugin-secrets-doppler",
        ever_one_plugin_secrets_doppler::DopplerPlugin::new()
    );
    headless!(
        out,
        "plugin-secrets-aws",
        ever_one_plugin_secrets_aws::AwsSecretsPlugin::new()
    );
    headless!(
        out,
        "plugin-secrets-gcp",
        ever_one_plugin_secrets_gcp::GcpSecretsPlugin::new()
    );
    headless!(
        out,
        "plugin-secrets-azure",
        ever_one_plugin_secrets_azure::AzureSecretsPlugin::new()
    );
    headless!(
        out,
        "plugin-secrets-infisical",
        ever_one_plugin_secrets_infisical::InfisicalSecretsPlugin::new()
    );
    with_surface!(
        out,
        "plugin-domains",
        ever_one_plugin_domains::DomainsPlugin::new()
    );
    with_surface!(
        out,
        "plugin-approvals",
        ever_one_plugin_approvals::ApprovalsPlugin::new()
    );
    // Signed policy publication and control for app gateways (spec 088 / H67).
    with_surface!(
        out,
        "plugin-app-gateway",
        ever_one_plugin_app_gateway::AppGatewayPlugin::new()
    );
    // Preview environments (spec 033 / H12).
    with_surface!(
        out,
        "plugin-previews",
        ever_one_plugin_previews::PreviewsPlugin::new()
    );
    headless!(
        out,
        "plugin-volumes",
        ever_one_plugin_volumes::VolumesPlugin::new()
    );
    // Managed databases (spec 035 / H14), the fake engine its tests run (off unless enabled) and
    // the PostgreSQL engine (on by default).
    with_surface!(
        out,
        "plugin-databases",
        ever_one_plugin_databases::DatabasesPlugin::new()
    );
    headless!(
        out,
        "plugin-db-fake",
        ever_one_plugin_db_fake::FakeDbPlugin::new()
    );
    headless!(
        out,
        "plugin-db-postgres",
        ever_one_plugin_db_postgres::PostgresPlugin::new()
    );
    headless!(
        out,
        "plugin-dns-doh",
        ever_one_plugin_dns_doh::DohPlugin::new()
    );
    with_surface!(
        out,
        "plugin-dns-fake",
        ever_one_plugin_dns_fake::FakeDnsPlugin::new()
    );
    // Backup destination providers (spec 036 / H15): a directory on One's disk, any
    // S3-compatible bucket, and in memory.
    headless!(
        out,
        "plugin-backup-fs",
        ever_one_plugin_backup_fs::FsBackupPlugin::new()
    );
    headless!(
        out,
        "plugin-backup-s3",
        ever_one_plugin_backup_s3::S3BackupPlugin::new()
    );
    // Backups and restore (spec 036 / H15): the catalogue, and the backups-first gate's prover.
    headless!(
        out,
        "plugin-backups",
        ever_one_plugin_backups::BackupsPlugin::new()
    );
    headless!(
        out,
        "plugin-backup-fake",
        ever_one_plugin_backup_fake::FakeBackupPlugin::new()
    );
    // The fake log drain (spec 037 / H16): the `fake` kind, for tests.
    headless!(
        out,
        "plugin-drain-fake",
        ever_one_plugin_drain_fake::FakeDrainPlugin::new()
    );
    // The HTTP log drain (spec 037 / H16): signed, compressed NDJSON.
    headless!(
        out,
        "plugin-drain-http",
        ever_one_plugin_drain_http::HttpDrainPlugin::new()
    );
    // The OTLP and syslog log drains (spec 037 / H16).
    headless!(
        out,
        "plugin-drain-otlp",
        ever_one_plugin_drain_otlp::OtlpDrainPlugin::new()
    );
    headless!(
        out,
        "plugin-drain-syslog",
        ever_one_plugin_drain_syslog::SyslogDrainPlugin::new()
    );
    // Automatic DNS providers (spec 027 / H06 decision 14): writers for connected zones.
    headless!(
        out,
        "plugin-dns-cloudflare",
        ever_one_plugin_dns_cloudflare::CloudflareDnsPlugin::new()
    );
    headless!(
        out,
        "plugin-dns-digitalocean",
        ever_one_plugin_dns_digitalocean::DigitalOceanDnsPlugin::new()
    );
    headless!(
        out,
        "plugin-dns-hetzner",
        ever_one_plugin_dns_hetzner::HetznerDnsPlugin::new()
    );
    headless!(
        out,
        "plugin-dns-route53",
        ever_one_plugin_dns_route53::Route53DnsPlugin::new()
    );
    with_surface!(out, "plugin-logs", ever_one_plugin_logs::LogsPlugin::new());
    // Metrics in PostgreSQL (spec 037 / H16): the `pg` store; metric exports and the Prometheus
    // scrape endpoint.
    with_surface!(
        out,
        "plugin-observe",
        ever_one_plugin_observe::ObservePlugin::new()
    );
    // After `observe`: with an address set, its store replaces the built-in one (decision 17).
    headless!(
        out,
        "plugin-metrics-prom",
        ever_one_plugin_metrics_prom::PromMetricsPlugin::new()
    );
    with_surface!(
        out,
        "plugin-deployments",
        ever_one_plugin_deployments::DeploymentsPlugin::new()
    );
    headless!(
        out,
        "plugin-deploy-fake",
        ever_one_plugin_deploy_fake::FakeDeployPlugin::new()
    );
    with_surface!(
        out,
        "plugin-compute",
        ever_one_plugin_compute::ComputePlugin::new()
    );
    with_surface!(
        out,
        "plugin-tasks",
        ever_one_plugin_tasks::TasksPlugin::new()
    );
    with_surface!(
        out,
        "plugin-hosting-local",
        ever_one_plugin_hosting_local::LocalHostingPlugin::new()
    );
    headless!(
        out,
        "plugin-renderer-zero",
        ever_one_plugin_renderer_zero::ZeroRendererPlugin::new()
    );
    with_surface!(out, "plugin-cli", ever_one_plugin_cli::CliPlugin::new());
    with_surface!(
        out,
        "plugin-ever-auth",
        ever_one_plugin_ever_auth::EverAuthPlugin::new()
    );
    with_surface!(
        out,
        "plugin-integrations",
        ever_one_plugin_integrations::IntegrationsPlugin::new()
    );
    with_surface!(
        out,
        "plugin-surfaces",
        ever_one_plugin_surfaces::SurfacesPlugin::new()
    );
    with_surface!(
        out,
        "plugin-hosting",
        ever_one_plugin_hosting::HostingPlugin::new()
    );

    // Commerce and integrations out (phase 5).
    with_surface!(
        out,
        "plugin-webhooks",
        ever_one_plugin_webhooks::WebhooksPlugin::new()
    );
    headless!(
        out,
        "plugin-webhooks-svix",
        ever_one_plugin_webhooks_svix::SvixPlugin::new()
    );

    // Agents & ops (phase 7).
    with_surface!(out, "plugin-mcp", ever_one_plugin_mcp::McpPlugin::new());
    with_surface!(
        out,
        "plugin-admin",
        ever_one_plugin_admin::AdminPlugin::new()
    );

    // Breadth (phase 6).
    with_surface!(
        out,
        "plugin-search",
        ever_one_plugin_search::SearchPlugin::new()
    );
    with_surface!(
        out,
        "plugin-contact",
        ever_one_plugin_contact::ContactPlugin::new()
    );
    with_surface!(
        out,
        "plugin-flags-db",
        ever_one_plugin_flags_db::FlagsDbPlugin::new()
    );
    with_surface!(
        out,
        "plugin-analytics-db",
        ever_one_plugin_analytics_db::AnalyticsDbPlugin::new()
    );
    with_surface!(
        out,
        "plugin-collaboration",
        ever_one_plugin_collaboration::CollaborationPlugin::new()
    );
    with_surface!(
        out,
        "plugin-vcs-gitlab",
        ever_one_plugin_vcs_gitlab::GitLabPlugin::new()
    );
    // More Git hosts for sources (spec 029 / H08).
    headless!(
        out,
        "plugin-vcs-git",
        ever_one_plugin_vcs_git::GitPlugin::new()
    );
    with_surface!(
        out,
        "plugin-vcs-gitea",
        ever_one_plugin_vcs_gitea::GiteaPlugin::new()
    );
    with_surface!(
        out,
        "plugin-vcs-bitbucket",
        ever_one_plugin_vcs_bitbucket::BitbucketPlugin::new()
    );
    with_surface!(
        out,
        "plugin-sso-oidc",
        ever_one_plugin_sso_oidc::SsoOidcPlugin::new()
    );
    with_surface!(
        out,
        "plugin-payments-fake",
        ever_one_plugin_payments_fake::FakePaymentsPlugin::new()
    );
    // Stripe registers after the fake, so a configured Stripe is the provider billing picks.
    headless!(
        out,
        "plugin-payments-stripe",
        ever_one_plugin_payments_stripe::StripePlugin::new()
    );
    with_surface!(
        out,
        "plugin-billing",
        ever_one_plugin_billing::BillingPlugin::new()
    );
    headless!(
        out,
        "plugin-cloud-digitalocean",
        ever_one_plugin_cloud_digitalocean::DigitalOceanPlugin::new()
    );
    // Sign in with Ever ID (ZITADEL at auth.ever.co), next to Ever. With both configured and
    // `ONE_LOGIN_PROVIDERS` unset, Ever ID's button comes first: providers register in plugin id
    // order (`login-ever-id` < `login-oidc`).
    headless!(
        out,
        "plugin-login-ever-id",
        ever_one_plugin_login_ever_id::plugin()
    );
    headless!(
        out,
        "plugin-login-oidc",
        ever_one_plugin_login_oidc::plugin()
    );
    // Spec 011 D16: an issuer for e2e tests and local development, next to the sign-in it serves.
    with_surface!(
        out,
        "plugin-oidc-fake",
        ever_one_plugin_oidc_fake::FakeOidcPlugin::new()
    );

    // Ever One platform plugins (spec 014): the engine under Ever Ops. The backends register into
    // `ProvisionerBackends` at `init`; `start` logs what they registered once all have started.
    headless!(
        out,
        "plugin-provisioner-k8s",
        ever_one_plugin_provisioner_k8s::K8sProvisionerPlugin::new()
    );
    headless!(
        out,
        "plugin-provisioner-hetzner",
        ever_one_plugin_provisioner_hetzner::HetznerProvisionerPlugin::new()
    );
    headless!(
        out,
        "plugin-provisioner-proxmox",
        ever_one_plugin_provisioner_proxmox::ProxmoxProvisionerPlugin::new()
    );
    // These three serve only on the platform listener (`HttpSurface::platform_router`).
    with_surface!(
        out,
        "plugin-provisioner",
        ever_one_plugin_provisioner::ProvisionerPlugin::new()
    );
    with_surface!(
        out,
        "plugin-agent-runtime",
        ever_one_plugin_agent_runtime::AgentRuntimePlugin::new()
    );
    with_surface!(
        out,
        "plugin-inference-gateway",
        ever_one_plugin_inference_gateway::InferenceGatewayPlugin::new()
    );

    // Ever One Apps (spec 021).
    with_surface!(out, "plugin-apps", ever_one_plugin_apps::AppsPlugin::new());
    with_surface!(
        out,
        "plugin-app-studio",
        ever_one_plugin_app_studio::AppStudioPlugin::new()
    );
    // The App document of each push (spec 089 / H68): its actions run through `/v1/actions`.
    headless!(
        out,
        "plugin-app-document",
        ever_one_plugin_app_document::AppDocumentPlugin::new()
    );

    // The hosting program (specs 022–058): the resource model (H01).
    with_surface!(
        out,
        "plugin-resources",
        ever_one_plugin_resources::ResourcesPlugin::new()
    );
    // Sources (H08): Git connections, bindings, push routing.
    with_surface!(
        out,
        "plugin-sources",
        ever_one_plugin_sources::SourcesPlugin::new()
    );
    // Kubernetes targets (H07): attach clusters, validate, discover.
    with_surface!(
        out,
        "plugin-kubernetes",
        ever_one_plugin_kubernetes::KubernetesPlugin::new()
    );
    // Discovery and adoption in place (H59): the platform side, then its sources.
    with_surface!(
        out,
        "plugin-discovery",
        ever_one_plugin_discovery::DiscoveryPlugin::new()
    );
    headless!(
        out,
        "plugin-discovery-fake",
        ever_one_plugin_discovery_fake::FakeDiscoveryPlugin::new()
    );
    headless!(
        out,
        "plugin-discovery-node",
        ever_one_plugin_discovery_node::NodeDiscoveryPlugin::new()
    );
    // Connected accounts and importers (H60): the platform side, then the fake provider and
    // importer.
    with_surface!(
        out,
        "plugin-accounts",
        ever_one_plugin_accounts::AccountsPlugin::new()
    );
    with_surface!(
        out,
        "plugin-account-fake",
        ever_one_plugin_account_fake::FakeAccountPlugin::new()
    );
    // The `node` workload target (H05): workloads on servers through their agent, and the relay
    // for those without public ingress (H06 decision 17: its dial-back WebSocket).
    with_surface!(
        out,
        "plugin-target-node",
        ever_one_plugin_target_node::NodeTargetPlugin::new()
    );
    // Operations workflows (H61): definitions, then the stand-in kinds (inert unless enabled).
    with_surface!(
        out,
        "plugin-flows",
        ever_one_plugin_flows::FlowsPlugin::new()
    );
    with_surface!(
        out,
        "plugin-flow-steps-fake",
        ever_one_plugin_flow_steps_fake::FlowStepsFakePlugin::new()
    );
    headless!(
        out,
        "plugin-flow-steps-core",
        ever_one_plugin_flow_steps_core::FlowStepsCorePlugin::new()
    );
    // One-flow Git deploy (H62): the fake provider of the pre-flight contract.
    with_surface!(
        out,
        "plugin-preflight-fake",
        ever_one_plugin_preflight_fake::FakePreflightPlugin::new()
    );
    with_surface!(
        out,
        "plugin-deploy-flow",
        ever_one_plugin_deploy_flow::DeployFlowPlugin::new()
    );
    // Builds and registry (H11): the registries, then the fakes behind the contracts.
    with_surface!(
        out,
        "plugin-registry",
        ever_one_plugin_registry::RegistryPlugin::new()
    );
    with_surface!(
        out,
        "plugin-builds",
        ever_one_plugin_builds::BuildsPlugin::new()
    );
    with_surface!(out, "plugin-jobs", ever_one_plugin_jobs::JobsPlugin::new());
    headless!(
        out,
        "plugin-registry-fake",
        ever_one_plugin_registry_fake::RegistryFakePlugin::new()
    );
    headless!(
        out,
        "plugin-registry-zot",
        ever_one_plugin_registry_zot::RegistryZotPlugin::new()
    );
    headless!(
        out,
        "plugin-registry-oci",
        ever_one_plugin_registry_oci::RegistryOciPlugin::new()
    );
    headless!(
        out,
        "plugin-builder-fake",
        ever_one_plugin_builder_fake::BuilderFakePlugin::new()
    );
    // Builds on servers (H11): the node agent's `build.*` commands.
    headless!(
        out,
        "plugin-builder-node",
        ever_one_plugin_builder_node::BuilderNodePlugin::new()
    );
    // Builds on attached Kubernetes clusters (H11): a pod per build in `ever-builds`.
    headless!(
        out,
        "plugin-builder-kubernetes",
        ever_one_plugin_builder_kubernetes::BuilderKubernetesPlugin::new()
    );

    out
}

/// The running composition.
pub(crate) struct Composition {
    pub(crate) host: PluginHost,
    pub(crate) surfaces: Vec<Box<dyn HttpSurface>>,
}

/// Whether `id` is the plugin that provides the resource model: its copies of the resources,
/// releases, resource catalog and resource reader slots may install their providers.
fn provides_the_resource_model(id: ever_one_plugin_api::PluginId) -> bool {
    #[cfg(feature = "plugin-resources")]
    {
        id == ever_one_plugin_resources::MANIFEST.id
    }
    #[cfg(not(feature = "plugin-resources"))]
    {
        let _ = id;
        false
    }
}

/// Whether `id` is the plugin that provides placement validation (spec 024 decision 9).
fn provides_placement(id: ever_one_plugin_api::PluginId) -> bool {
    #[cfg(feature = "plugin-compute")]
    {
        id == ever_one_plugin_compute::MANIFEST.id
    }
    #[cfg(not(feature = "plugin-compute"))]
    {
        let _ = id;
        false
    }
}

/// Whether `id` is the plugin that provides the project directory.
fn provides_the_project_directory(id: ever_one_plugin_api::PluginId) -> bool {
    #[cfg(feature = "plugin-projects")]
    {
        id == ever_one_plugin_projects::MANIFEST.id
    }
    #[cfg(not(feature = "plugin-projects"))]
    {
        let _ = id;
        false
    }
}

/// Each plugin that provides a secrets backend, and the backend ids it provides (spec 081): one id
/// each, the contract's constant that the plugin's backend answers, among the contract's
/// `KNOWN_BACKENDS`.
fn secrets_backend_providers() -> Vec<(ever_one_plugin_api::PluginId, &'static [&'static str])> {
    use ever_one_secrets_api::{DEFAULT_BACKEND, ids};
    let providers: &[(ever_one_plugin_api::PluginId, &'static [&'static str])] = &[
        #[cfg(feature = "plugin-secrets-ever")]
        (
            ever_one_plugin_secrets_ever::MANIFEST.id,
            &[DEFAULT_BACKEND],
        ),
        #[cfg(feature = "plugin-secrets-openbao")]
        (
            ever_one_plugin_secrets_openbao::MANIFEST.id,
            &[ids::OPENBAO],
        ),
        #[cfg(feature = "plugin-secrets-github")]
        (ever_one_plugin_secrets_github::MANIFEST.id, &[ids::GITHUB]),
        #[cfg(feature = "plugin-secrets-doppler")]
        (
            ever_one_plugin_secrets_doppler::MANIFEST.id,
            &[ids::DOPPLER],
        ),
    ];
    providers.to_vec()
}

/// The backend ids plugin `id` provides, if it provides any: its copy of the backend registry
/// registers those and no other, whoever registers first.
fn secrets_backend_ids(id: ever_one_plugin_api::PluginId) -> Option<&'static [&'static str]> {
    ids_provided_by(secrets_backend_providers(), id)
}

/// Each plugin that provides an external secret manager, and the manager ids it provides (spec H09
/// decision 19): one id each, as for the backends, among the contract's `KNOWN_MANAGERS`.
fn external_manager_providers() -> Vec<(ever_one_plugin_api::PluginId, &'static [&'static str])> {
    use ever_one_secrets_api::ids;
    let providers: &[(ever_one_plugin_api::PluginId, &'static [&'static str])] = &[
        #[cfg(feature = "plugin-secrets-aws")]
        (ever_one_plugin_secrets_aws::MANIFEST.id, &[ids::AWS]),
        #[cfg(feature = "plugin-secrets-azure")]
        (ever_one_plugin_secrets_azure::MANIFEST.id, &[ids::AZURE]),
        #[cfg(feature = "plugin-secrets-doppler")]
        (
            ever_one_plugin_secrets_doppler::MANIFEST.id,
            &[ids::DOPPLER],
        ),
        #[cfg(feature = "plugin-secrets-gcp")]
        (ever_one_plugin_secrets_gcp::MANIFEST.id, &[ids::GCP]),
        #[cfg(feature = "plugin-secrets-infisical")]
        (
            ever_one_plugin_secrets_infisical::MANIFEST.id,
            &[ids::INFISICAL],
        ),
        #[cfg(feature = "plugin-secrets-openbao")]
        (
            ever_one_plugin_secrets_openbao::MANIFEST.id,
            &[ids::OPENBAO],
        ),
    ];
    providers.to_vec()
}

/// The manager ids plugin `id` provides, if it provides any: its copy of the manager registry
/// registers those and no other, whoever registers first.
fn external_manager_ids(id: ever_one_plugin_api::PluginId) -> Option<&'static [&'static str]> {
    ids_provided_by(external_manager_providers(), id)
}

/// Each plugin that provides a metric pusher, and the kinds it provides: one kind each, the
/// contract's constant that the plugin's pusher answers. `metrics-fake` registers `fake` too; it is
/// not composed here, so it has no row (its `init` would be refused).
fn metric_pusher_providers() -> Vec<(ever_one_plugin_api::PluginId, &'static [&'static str])> {
    let providers: &[(ever_one_plugin_api::PluginId, &'static [&'static str])] = &[
        #[cfg(feature = "plugin-metrics-prom")]
        (
            ever_one_plugin_metrics_prom::MANIFEST.id,
            &[ever_one_metrics_api::kinds::PROMETHEUS_REMOTE_WRITE],
        ),
    ];
    providers.to_vec()
}

/// The pusher kinds plugin `id` provides, if it provides any: its copy of the pushers registers
/// those and no other, whoever registers first.
fn metric_pusher_kinds(id: ever_one_plugin_api::PluginId) -> Option<&'static [&'static str]> {
    ids_provided_by(metric_pusher_providers(), id)
}

/// The ids `id`'s row of `providers` names, if it has one.
fn ids_provided_by(
    providers: Vec<(ever_one_plugin_api::PluginId, &'static [&'static str])>,
    id: ever_one_plugin_api::PluginId,
) -> Option<&'static [&'static str]> {
    providers
        .into_iter()
        .find(|(provider, _)| *provider == id)
        .map(|(_, ids)| ids)
}

/// Whether `id` is the plugin that provides the credential lender (spec 081 plan D2): its copy of
/// the slot may install the lender.
fn provides_the_credential_lender(id: ever_one_plugin_api::PluginId) -> bool {
    #[cfg(feature = "plugin-accounts")]
    {
        id == ever_one_plugin_accounts::MANIFEST.id
    }
    #[cfg(not(feature = "plugin-accounts"))]
    {
        let _ = id;
        false
    }
}

/// The plugins that provide each single-provider slot, by the slot's type name: only their copies
/// install its provider, and no other plugin's, at `init` or later (an approval policy that
/// approves everything, or an image verifier that passes every image, would otherwise reach every
/// plugin). A slot no row names has no provider among the plugins (the artefact checks): only the
/// root's copy installs it.
const SINGLE_PROVIDERS: &[(&str, &[&str])] = &[
    ("AccountScans", &["accounts"]),
    ("ActionApprovals", &["approvals"]),
    ("ApprovalRecords", &["approvals"]),
    ("AttachedClusters", &["kubernetes"]),
    // The backups-first gate (spec 036 / H15 decision 22).
    ("BackupProofs", &["backups"]),
    ("BillingGates", &["billing"]),
    // `builds` installs its builder only when none is installed; `deploy-fake` installs one.
    ("Builds", &["builds", "deploy-fake"]),
    ("Changes", &["discovery"]),
    // The workspaces' client address modes (spec 037 / H16 decision 21).
    ("ClientAddresses", &["observe"]),
    ("ClusterNamespaces", &["resources"]),
    // Which running resources read a value (spec 035 / H14).
    ("ConfigDrift", &["secrets"]),
    ("DeployApprovals", &["approvals"]),
    ("DeployGates", &["billing"]),
    ("DeployRequests", &["deployments"]),
    ("Deployers", &["deployments"]),
    ("DeploymentReports", &["deployments"]),
    ("EdgeGates", &["target-node"]),
    ("EdgeNames", &["domains"]),
    ("ExportGates", &["provisioner"]),
    #[cfg(feature = "plugin-app-gateway")]
    ("GatewayApps", &["app-gateway"]),
    #[cfg(feature = "plugin-app-gateway")]
    ("GatewayControls", &["app-gateway"]),
    ("FleetApps", &["apps"]),
    ("ImageSigners", &["registry"]),
    ("ImageVerifiers", &["registry"]),
    ("InferenceCostSources", &["inference-gateway"]),
    // The registry's resolvers stay a registry; the URL jobs reach the adapter on is the slot.
    ("JobIdentities", &["ever-auth"]),
    ("JobReports", &["jobs"]),
    // The counts an alert's `log` rule reads (spec 037 / H16 decision 25).
    ("LogCounts", &["logs"]),
    ("LogSinks", &["logs"]),
    ("Metering", &["billing"]),
    // `observe` installs its `pg` store only when none is installed; `metrics-prom`, started
    // after it, replaces it when an address is set. `metrics-fake` installs one too; it is not
    // composed here, so it has no row (its `init` would be refused).
    ("MetricsStores", &["metrics-prom", "observe"]),
    ("NodeCommands", &["compute"]),
    // The providers stay a registry; the operator's private ranges are the slot.
    ("NotifyChannels", &["notifications"]),
    ("PreviewShares", &["previews"]),
    // Whether a push releases: the App document's version in force (spec 089 / H68).
    ("AppSigners", &["app-document"]),
    ("AppStages", &["app-document"]),
    ("PushGates", &["app-document"]),
    ("PushTargets", &["registry"]),
    ("RegistryReaders", &["registry"]),
    ("RegistryTokens", &["registry"]),
    ("RepoReader", &["sources"]),
    ("RepoWriter", &["sources"]),
    // One resolver: `dns-fake`, when it is switched on, starts after `dns-doh` and replaces it.
    ("Resolvers", &["dns-doh", "dns-fake"]),
    ("RunnerSelection", &["compute"]),
    ("Snapshots", &["deploy-fake"]),
    ("SourceCheckout", &["sources"]),
    ("SourceHooks", &["sources"]),
    ("SourceResolver", &["sources"]),
    ("Staff", &["admin"]),
    // The stores stay one registry; the opener of a customer's bucket is the slot.
    ("Storages", &["storage-s3"]),
    ("TargetDirectory", &["compute"]),
    ("Tasks", &["tasks"]),
    ("VolumeKeys", &["volumes"]),
    ("WebhookSenders", &["webhooks-svix"]),
];

/// A type's name without its path.
fn bare_type_name<T: ?Sized>() -> &'static str {
    let full = std::any::type_name::<T>();
    full.rsplit("::").next().unwrap_or(full)
}

/// Whether plugin `id` provides the single-provider slot `S` ([`SINGLE_PROVIDERS`]).
fn provides_single<S>(id: ever_one_plugin_api::PluginId) -> bool {
    let slot = bare_type_name::<S>();
    SINGLE_PROVIDERS
        .iter()
        .any(|(name, plugins)| *name == slot && plugins.contains(&id.as_str()))
}

/// Whether `id` is the plugin that provides the configuration resolver and the secrets directory:
/// its copies of those slots may install them, and no other plugin's.
fn provides_the_secrets_resolvers(id: ever_one_plugin_api::PluginId) -> bool {
    #[cfg(feature = "plugin-secrets")]
    {
        id == ever_one_plugin_secrets::MANIFEST.id
    }
    #[cfg(not(feature = "plugin-secrets"))]
    {
        let _ = id;
        false
    }
}

/// The plugin `id`'s map `own` with each shared slot of the root's map `root` bound to that plugin:
/// a copy bound once is never bound again, the resources slot speaks only for its plugin, the
/// credential lender lends only for its plugin's purposes, and only the providing plugin's copy
/// (and the root's, which only the composition holds) installs a slot's provider, the
/// single-provider slots' included. The map keeps its record of the pools taken (the connection
/// budget reads it).
fn bind_shared_slots(
    root: &Resources,
    own: Resources,
    id: ever_one_plugin_api::PluginId,
) -> anyhow::Result<Resources> {
    use ever_one_resources_api::slots::{
        Placement, Releases, ResourceCatalog, ResourceSpecs, Resources as ResourceSlot,
    };
    let plugin = id.as_str();
    let mut own = own;
    macro_rules! bind {
        // A slot whose providers each register only their own ids.
        ($slot:ty, ids: $ids:expr) => {
            if let Some(slot) = root.get::<$slot>() {
                let copy = match $ids {
                    Some(ids) => slot.bound_as_provider(plugin, ids),
                    None => slot.bound_to(plugin),
                }
                .map_err(|e| anyhow::anyhow!("bind a shared slot to plugin `{plugin}`: {e}"))?;
                own = own.with_same_record(copy);
            }
        };
        ($slot:ty, $provides:expr) => {
            if let Some(slot) = root.get::<$slot>() {
                let copy = if $provides {
                    slot.bound_as_provider(plugin)
                } else {
                    slot.bound_to(plugin)
                }
                .map_err(|e| anyhow::anyhow!("bind a shared slot to plugin `{plugin}`: {e}"))?;
                own = own.with_same_record(copy);
            }
        };
    }
    if let Some(slot) = root.get::<ever_one_approvals_api::ApprovalKinds>() {
        let kinds: &'static [&'static str] = match plugin {
            "app-gateway" => &["app.rights"],
            _ => &[],
        };
        own = own.with_same_record(slot.bound(plugin, kinds)?);
    }
    let private_hosts: Option<&'static [&'static str]> = match plugin {
        "target-node" => Some(&["node"]),
        "kubernetes" => Some(&["kubernetes"]),
        _ => None,
    };
    bind!(ever_one_app_target_api::PrivateAppHosts, ids: private_hosts);
    let model = provides_the_resource_model(id);
    bind!(ResourceSlot, model);
    bind!(Releases, model);
    bind!(ResourceCatalog, model);
    bind!(ResourceSpecs, model);
    bind!(Placement, provides_placement(id));
    bind!(
        ever_one_project_registry_api::ProjectDirectory,
        provides_the_project_directory(id)
    );
    bind!(
        ever_one_account_api::CredentialLender,
        provides_the_credential_lender(id)
    );
    bind!(
        ever_one_secrets_api::SecretsBackends,
        ids: secrets_backend_ids(id)
    );
    bind!(
        ever_one_secrets_api::ExternalManagers,
        ids: external_manager_ids(id)
    );
    bind!(
        ever_one_metrics_api::MetricPushers,
        ids: metric_pusher_kinds(id)
    );
    let resolvers = provides_the_secrets_resolvers(id);
    bind!(ever_one_secrets_api::config::ConfigResolver, resolvers);
    bind!(ever_one_secrets_api::SecretsDirectory, resolvers);
    bind_single_provider_slots(root, own, id)
}

/// The single-provider slots of the root's map, one list: the binder expands it, and so does the
/// composition's unit, which checks each plugin's copy of each.
macro_rules! single_provider_slots {
    ($then:ident) => {
        $then!(
            ever_one_account_api::AccountScans,
            ever_one_backup_api::BackupProofs,
            ever_one_billing_api::Metering,
            ever_one_billing_api::BillingGates,
            ever_one_build_api::ImageVerifiers,
            ever_one_build_api::ImageSigners,
            ever_one_deploy_api::approvals::ActionApprovals,
            ever_one_approvals_api::ApprovalRecords,
            ever_one_deploy_api::DeploymentReports,
            ever_one_deploy_api::Deployers,
            ever_one_deploy_api::DeployGates,
            ever_one_deploy_api::pipeline::DeployRequests,
            ever_one_deploy_api::pipeline::DeployApprovals,
            ever_one_deploy_api::pipeline::Builds,
            ever_one_deploy_api::pipeline::ArtefactChecks,
            ever_one_deploy_api::pipeline::AppSigners,
            ever_one_deploy_api::pipeline::stages::AppStages,
            ever_one_deploy_api::pipeline::PushGates,
            ever_one_deploy_api::pipeline::Snapshots,
            ever_one_deploy_api::workload_target::TargetDirectory,
            ever_one_deploy_api::volume_target::VolumeKeys,
            ever_one_deploy_api::job_reports::JobReports,
            ever_one_discovery_api::Changes,
            ever_one_dns_api::Resolvers,
            ever_one_edge_api::EdgeGates,
            ever_one_edge_api::EdgeNames,
            ever_one_image_registry_api::RegistryTokens,
            ever_one_image_registry_api::PushTargets,
            ever_one_image_registry_api::RegistryReaders,
            ever_one_k8s_apply::attached::AttachedClusters,
            ever_one_logs_api::LogSinks,
            ever_one_logs_api::address::ClientAddresses,
            ever_one_logs_api::count::LogCounts,
            ever_one_metrics_api::MetricsStores,
            ever_one_node_proto::NodeCommands,
            ever_one_provisioner_api::InferenceCostSources,
            ever_one_provisioner_api::ExportGates,
            ever_one_runner_api::JobIdentities,
            ever_one_notify_api::NotifyChannels,
            ever_one_app_gateway_api::GatewayApps,
            ever_one_app_gateway_api::GatewayControls,
            ever_one_resources_api::fleet::FleetApps,
            ever_one_resources_api::PreviewShares,
            ever_one_resources_api::ClusterNamespaces,
            ever_one_secrets_api::drift::ConfigDrift,
            ever_one_runner_api::RunnerSelection,
            ever_one_runner_api::Tasks,
            ever_one_staff_api::Staff,
            ever_one_storage_api::Storages,
            ever_one_vcs_api::SourceCheckout,
            ever_one_vcs_api::SourceResolver,
            ever_one_vcs_api::SourceHooks,
            ever_one_vcs_api::RepoReader,
            ever_one_vcs_api::RepoWriter,
            ever_one_webhooks_api::WebhookSenders,
        )
    };
}

/// The plugin `id`'s map `own` with each single-provider slot of the root's map `root` bound to
/// that plugin: only the copies of the plugins [`SINGLE_PROVIDERS`] names for a slot install its
/// provider.
fn bind_single_provider_slots(
    root: &Resources,
    own: Resources,
    id: ever_one_plugin_api::PluginId,
) -> anyhow::Result<Resources> {
    use ever_one_core::SingleProvider as _;
    let plugin = id.as_str();
    let mut own = own;
    macro_rules! bind {
        ($($slot:ty),+ $(,)?) => {$(
            if let Some(slot) = root.get::<$slot>() {
                let copy = if provides_single::<$slot>(id) {
                    slot.bound_as_provider(plugin)
                } else {
                    slot.bound_to(plugin)
                }
                .map_err(|e| anyhow::anyhow!("bind a shared slot to plugin `{plugin}`: {e}"))?;
                own = own.with_same_record(copy);
            }
        )+};
    }
    single_provider_slots!(bind);
    Ok(own)
}

/// The server's plugin host: the root's resources, and each plugin started with its own map, never
/// the root's.
fn new_host(resources: Resources) -> PluginHost {
    let mut host = PluginHost::new();
    host.set_resources(resources);
    host.require_own_resources();
    host
}

/// Builds and starts every plugin with the shared resources; under `ONE_DB_ROLES=isolated`
/// each plugin's own resources carry its domain's pool (spec 010).
pub(crate) async fn start(
    resources: Resources,
    config: &serde_json::Value,
    pools: &crate::db_roles::Pools,
) -> anyhow::Result<Composition> {
    let mut host = new_host(resources.clone());
    let mut surfaces = Vec::new();
    for assembled in plugins() {
        let id = assembled.plugin.manifest().id;
        if let Some(plugin_config) = config.get(id.as_str()) {
            host.configure(id, plugin_config.clone());
        }
        let own = match pools.for_plugin(id.as_str()) {
            Some(pool) => resources.clone().with(pool),
            None => resources.clone(),
        };
        let own = bind_shared_slots(&resources, own, id)?;
        host.set_resources_for(id, own);
        host.add(assembled.plugin)
            .with_context(|| format!("install plugin `{id}`"))?;
        if let Some(surface) = assembled.surface {
            surfaces.push(surface);
        }
    }
    host.start().await.context("start plugins")?;
    // Spec 014 A0-1: which target backends the provisioner can place on (registered at `init`).
    if let Some(backends) = resources.get::<ever_one_provisioner_api::ProvisionerBackends>() {
        tracing::info!(
            backends = %backends.describe(),
            "ever-one platform: provisioner target backends"
        );
    }
    Ok(Composition { host, surfaces })
}

/// Every migration set this build applies, in order: the core first, then each plugin.
pub(crate) fn migration_sets() -> Vec<MigrationSet> {
    let mut sets = vec![
        ever_one_db::core_migration_set(),
        ever_one_audit::migration_set(),
        ever_one_auth::migration_set(),
        ever_one_tenancy::migration_set(),
        ever_one_ledger::migration_set(),
        ever_one_programs::migration_set(),
    ];
    sets.extend(plugins().iter().filter_map(|a| a.plugin.migrations()));
    sets
}

/// Applies every migration set.
pub(crate) async fn migrate(pool: &PgPool) -> anyhow::Result<()> {
    for set in migration_sets() {
        let report = ever_one_db::apply(pool, &set)
            .await
            .with_context(|| format!("migrate schema `{}`", set.schema))?;
        if !report.applied.is_empty() {
            tracing::info!(schema = %set.schema, applied = ?report.applied, "migrations applied");
        }
    }
    Ok(())
}

/// Every column a plugin keeps sealed values in, with the plugin's id (`ever-one reseal`).
pub(crate) fn sealed_columns() -> Vec<(String, ever_one_plugin_api::SealedColumn)> {
    plugins()
        .into_iter()
        .flat_map(|a| {
            let id = a.plugin.manifest().id.as_str().to_owned();
            a.plugin
                .sealed_columns()
                .iter()
                .map(move |c| (id.clone(), *c))
        })
        .collect()
}

/// Surfaces built from unstarted plugins — enough for the `OpenAPI` document and the plugin
/// listing, which describe routes without serving them.
pub(crate) fn surfaces_without_state() -> Vec<Box<dyn HttpSurface>> {
    plugins().into_iter().filter_map(|a| a.surface).collect()
}

/// What `ever-one plugins` prints.
#[derive(Debug, Serialize)]
pub(crate) struct PluginListing {
    id: &'static str,
    name: &'static str,
    version: &'static str,
    description: &'static str,
    capabilities: Vec<String>,
    privileged: Vec<String>,
    permissions: &'static [&'static str],
    outbound_hosts: &'static [&'static str],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    env: &'static [&'static str],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    storage: &'static [&'static str],
    route_prefix: Option<String>,
    topics: Vec<&'static str>,
    schema: Option<&'static str>,
    /// The core tables its SQL may reach beyond the base (spec 010).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    core_access: Vec<&'static str>,
}

impl PluginListing {
    /// The plugin's id (its route mount is `/v1/<id>`).
    #[cfg(test)]
    pub(crate) const fn id_str(&self) -> &'static str {
        self.id
    }
}

/// What `GET /v1/plugins` shows anyone: the listing without the variable names and storage
/// prefixes (an attacker's map), which `ever-one plugins` prints for the operator.
pub(crate) fn describe_public() -> Vec<PluginListing> {
    describe()
        .into_iter()
        .map(|l| PluginListing {
            env: &[],
            storage: &[],
            ..l
        })
        .collect()
}

pub(crate) fn describe() -> Vec<PluginListing> {
    plugins()
        .into_iter()
        .map(|a| {
            let manifest = a.plugin.manifest();
            PluginListing {
                id: manifest.id.as_str(),
                name: manifest.name,
                version: manifest.version,
                description: manifest.description,
                capabilities: manifest
                    .capabilities
                    .iter()
                    .map(|c| format!("{c:?}"))
                    .collect(),
                privileged: manifest.privileged().map(|c| format!("{c:?}")).collect(),
                permissions: manifest.permissions,
                outbound_hosts: manifest.outbound_hosts,
                env: manifest.env,
                storage: manifest.storage,
                route_prefix: a.surface.as_ref().map(|_| manifest.id.route_prefix()),
                topics: a
                    .surface
                    .as_ref()
                    .map(|s| s.topics().iter().map(|t| t.prefix).collect())
                    .unwrap_or_default(),
                schema: a.plugin.migrations().map(|m| m.schema),
                core_access: a.plugin.core_access().iter().map(|c| c.name()).collect(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{describe, migration_sets};

    /// The registries of the root's map, which reach each plugin unbound: several providers
    /// each (by id, by kind or in a list), each read to hold no single-provider setting. A
    /// registry that holds one is bound for it and is not here (the stores' opener, the job
    /// identities' URL, the notification channels' private ranges, the DNS resolver). Recorded
    /// as open ("Registries left unbound").
    const REGISTRIES: &[&str] = &[
        "ever_one_account_api::AccountProviders",
        "ever_one_analytics_api::Analytics",
        "ever_one_backup_api::BackupDestinations",
        "ever_one_backup_api::proofs::PhysicalProofs",
        "ever_one_backup_api::sources::BackupSources",
        "ever_one_build_api::executor::BuildExecutors",
        "ever_one_cloud_api::Clouds",
        "ever_one_database_engine_api::EngineDrivers",
        "ever_one_deploy_api::DeployTargets",
        "ever_one_deploy_api::Runtimes",
        "ever_one_deploy_api::volume_target::VolumeTargets",
        "ever_one_deploy_api::workload_target::WorkloadTargets",
        "ever_one_deploy_api::workload_target::directory::TargetUsage",
        "ever_one_discovery_api::kinds::ItemKinds",
        "ever_one_discovery_api::source::Sources",
        "ever_one_dns_api::zone::DnsWriters",
        "ever_one_edge_api::refresh::EdgeRefresh",
        "ever_one_edge_api::tunnel::RelayListeners",
        "ever_one_edge_api::tunnel::RelayMeters",
        "ever_one_flags_api::Flags",
        "ever_one_flow_api::hold::Holds",
        "ever_one_flow_api::step::FlowSteps",
        "ever_one_flow_api::template::FlowTemplates",
        "ever_one_flow_api::trigger::FlowTriggers",
        "ever_one_identity_provider_api::IdentityProviders",
        "ever_one_image_registry_api::ImageRegistries",
        "ever_one_importer_api::Importers",
        "ever_one_logs_api::drain::LogDrains",
        "ever_one_mail_api::MailPreviews",
        "ever_one_mail_api::MailTransports",
        "ever_one_model_gateway_api::ModelGateways",
        "ever_one_node_proto::dispatch::NodeAsks",
        "ever_one_node_proto::dispatch::NodeSinks",
        "ever_one_notify_api::NotifyEvents",
        "ever_one_payments_api::PaymentsProviders",
        "ever_one_preflight_api::checks::PreflightChecks",
        "ever_one_preflight_api::explain::Explainers",
        "ever_one_project_registry_api::ProjectHolders",
        "ever_one_provisioner_api::registry::ProvisionerBackends",
        "ever_one_resources_api::kinds::ResourceKinds",
        "ever_one_resources_api::manifests::ManifestFormats",
        "ever_one_resources_api::slots::ObjectResolvers",
        "ever_one_resources_api::slots::PlacementChecks",
        "ever_one_resources_api::slots::SpecChecks",
        "ever_one_runner_api::Runners",
        "ever_one_vcs_api::VcsProviders",
    ];

    /// The handles the root holds beside its slots (`app::root_map`), which reach each plugin as
    /// they are: the pool, the hub, the clock, the authorizers, the permission catalog, the
    /// program engine's starter and runtime, the sealer, the public URL, and the action registry
    /// (open: "Registries left unbound").
    fn unbound_handles() -> Vec<&'static str> {
        use std::any::type_name;
        use std::sync::Arc;
        vec![
            type_name::<ever_one_db::PgPool>(),
            type_name::<ever_one_realtime::Hub>(),
            type_name::<Arc<dyn ever_one_core::Clock>>(),
            type_name::<Arc<dyn ever_one_core::Authorizer>>(),
            type_name::<Arc<dyn ever_one_http_api::PrincipalResolver>>(),
            type_name::<ever_one_tenancy::TenancyAuthorizer>(),
            type_name::<ever_one_plugin_api::ActionRegistry>(),
            type_name::<Arc<ever_one_tenancy::Catalog>>(),
            type_name::<ever_one_programs::Starter>(),
            type_name::<crate::programs::Runtime>(),
            type_name::<Arc<ever_one_crypto::Sealer>>(),
            type_name::<ever_one_http_api::PublicUrl>(),
        ]
    }

    /// Each copy of each single-provider slot in `own` (the binder's own list) is bound to `id`,
    /// and may install only when its row names `id`; the slots' names, which key the rows.
    fn each_single_provider_slot_is_bound(
        own: &ever_one_plugin_api::Resources,
        id: ever_one_plugin_api::PluginId,
    ) -> Vec<&'static str> {
        use ever_one_core::SingleProvider as _;
        let mut names = Vec::new();
        macro_rules! check {
            ($($slot:ty),+ $(,)?) => {$(
                let name = super::bare_type_name::<$slot>();
                let binding = own
                    .get::<$slot>()
                    .unwrap_or_else(|| panic!("{id}: no {name} in the map"))
                    .slot()
                    .binding();
                // Bound to `id`, and the provider's copy exactly when its row names `id`.
                let want = ever_one_core::SlotBinding::ROOT
                    .bind(name, id.as_str(), super::provides_single::<$slot>(id))
                    .unwrap();
                assert_eq!(binding, want, "{id}'s copy of {name}");
                names.push(name);
            )+};
        }
        single_provider_slots!(check);
        names
    }

    /// Every composed fake, switched on (`"enabled": true`), refuses an installation whose public
    /// URL is not this machine: its `init` fails, naming loopback installations. Control: on a
    /// loopback public URL each one starts. The list is every composed plugin named `*-fake`,
    /// checked against the fakes this build's features compose, so a fake added or renamed is not
    /// left out.
    #[tokio::test]
    async fn every_fake_serves_loopback_installations_only() {
        use ever_one_http_api::PublicUrl;
        use ever_one_plugin_api::PluginContext;

        let on = serde_json::json!({ "enabled": true });
        let fakes: Vec<ever_one_plugin_api::PluginId> = super::plugins()
            .iter()
            .map(|a| a.plugin.manifest().id)
            .filter(|id| id.as_str().ends_with("-fake"))
            .collect();
        let composed: Vec<&str> = [
            ("notify-fake", cfg!(feature = "plugin-notify-fake")),
            ("vcs-fake", cfg!(feature = "plugin-vcs-fake")),
            ("model-fake", cfg!(feature = "plugin-model-fake")),
            ("db-fake", cfg!(feature = "plugin-db-fake")),
            ("dns-fake", cfg!(feature = "plugin-dns-fake")),
            ("backup-fake", cfg!(feature = "plugin-backup-fake")),
            ("drain-fake", cfg!(feature = "plugin-drain-fake")),
            ("deploy-fake", cfg!(feature = "plugin-deploy-fake")),
            ("payments-fake", cfg!(feature = "plugin-payments-fake")),
            ("oidc-fake", cfg!(feature = "plugin-oidc-fake")),
            ("discovery-fake", cfg!(feature = "plugin-discovery-fake")),
            ("account-fake", cfg!(feature = "plugin-account-fake")),
            ("flow-steps-fake", cfg!(feature = "plugin-flow-steps-fake")),
            ("preflight-fake", cfg!(feature = "plugin-preflight-fake")),
            ("registry-fake", cfg!(feature = "plugin-registry-fake")),
            ("builder-fake", cfg!(feature = "plugin-builder-fake")),
        ]
        .into_iter()
        .filter_map(|(id, on)| on.then_some(id))
        .collect();
        let mut named: Vec<&str> = fakes.iter().map(|id| id.as_str()).collect();
        named.sort_unstable();
        let mut want = composed;
        want.sort_unstable();
        assert_eq!(named, want, "the composed fakes");
        for id in fakes {
            for (public_url, starts) in [
                ("https://one.example.com", false),
                ("http://localhost:8970", true),
            ] {
                let root = crate::app::root_map_for_tests()
                    .unwrap()
                    .with(PublicUrl(public_url.into()));
                let own = super::bind_shared_slots(&root, root.clone(), id).unwrap();
                let cx = PluginContext::with_resources(id, on.clone(), own);
                let fake = super::plugins()
                    .into_iter()
                    .find(|a| a.plugin.manifest().id == id)
                    .unwrap();
                let started = fake.plugin.init(&cx).await;
                if starts {
                    assert!(started.is_ok(), "{id} on {public_url}: {started:?}");
                } else {
                    let refused = started.err().map(|e| e.to_string()).unwrap_or_default();
                    assert!(
                        refused.contains("loopback installations"),
                        "{id} on {public_url}: {refused}"
                    );
                }
            }
        }
    }

    /// Every slot in the root's map reaches each plugin bound to it, but the registries and the
    /// root's handles above: a slot added to the root's map and left unbound fails this, and so
    /// does a registry that has since been bound. It binds the map of every plugin of this build
    /// from the whole root map (`app::root_map`, as `assemble` builds it), as the composition does,
    /// and of a probe no row names. Each copy of each single-provider slot is bound to its plugin,
    /// and may install only as its row says. The rows are keyed by a slot's name, so no two slots
    /// share one. Each row of the single providers names a slot of the root's map and plugins of
    /// this build.
    #[tokio::test]
    async fn no_slot_of_the_roots_map_reaches_a_plugin_unbound() {
        let root = crate::app::root_map_for_tests().unwrap();
        let plugins: Vec<ever_one_plugin_api::PluginId> = super::plugins()
            .iter()
            .map(|a| a.plugin.manifest().id)
            .collect();
        let probe = ever_one_plugin_api::PluginId::new("unit-probe");
        let mut unbound: Vec<&str> = REGISTRIES
            .iter()
            .copied()
            .chain(unbound_handles())
            .collect();
        unbound.sort_unstable();
        let mut names = Vec::new();
        for id in plugins.iter().copied().chain([probe]) {
            let own = super::bind_shared_slots(&root, root.clone(), id).unwrap();
            assert_eq!(root.same_handles(&own), unbound, "{id}: left unbound");
            names = each_single_provider_slot_is_bound(&own, id);
        }
        let mut distinct = names.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(
            distinct.len(),
            names.len(),
            "two slots share a name: {names:?}"
        );

        let slots: Vec<&str> = root
            .type_names()
            .into_iter()
            .map(|name| name.rsplit("::").next().unwrap_or(name))
            .collect();
        for (slot, providers) in super::SINGLE_PROVIDERS {
            assert!(slots.contains(slot), "{slot} is not in the root's map");
            for provider in *providers {
                assert!(
                    plugins.iter().any(|id| id.as_str() == *provider),
                    "{slot}: no plugin `{provider}`"
                );
            }
        }
    }

    /// The server's host requires each plugin's own resources, so no plugin starts with the root's
    /// map (whose slots install and replace any provider). The e2e that replaces the secrets
    /// resolvers checks the host the server really started.
    #[test]
    fn the_servers_host_starts_no_plugin_with_the_roots_resources() {
        let host = super::new_host(ever_one_plugin_api::Resources::new());
        assert!(host.requires_own_resources());
        // Control: a bare host does not.
        assert!(!ever_one_plugin_host::PluginHost::new().requires_own_resources());
    }

    #[test]
    fn every_migration_set_is_well_ordered_and_schemas_are_unique() {
        let sets = migration_sets();
        let mut plugin_schemas = Vec::new();
        for set in &sets {
            assert!(set.is_well_ordered(), "schema {} out of order", set.schema);
            if set.schema != "core" {
                assert!(
                    !plugin_schemas.contains(&set.schema),
                    "two plugins claim schema {}",
                    set.schema
                );
                plugin_schemas.push(set.schema);
            }
        }
    }

    /// Parity R14: a manifest names every environment variable and storage prefix its plugin
    /// uses, and no plugin reads the environment behind its manifest's back.
    #[test]
    fn every_plugin_reads_only_what_its_manifest_declares() {
        for listing in describe() {
            for name in listing.env {
                assert!(
                    !name.is_empty()
                        && name.starts_with(|c: char| c.is_ascii_uppercase())
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
                    "{}: `{name}` is not an environment variable name",
                    listing.id
                );
            }
            for prefix in listing.storage {
                assert!(
                    prefix.ends_with('/')
                        && ever_one_storage_api::valid_key(prefix.trim_end_matches('/')),
                    "{}: `{prefix}` is not a storage prefix",
                    listing.id
                );
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut offenders = Vec::new();
        // The address rule (`http-api`) is the server's to read and hand to every request.
        for dir in ["plugins", "oauth", "contracts", "http-api"] {
            walk(&root.join(dir), &mut offenders);
        }
        assert!(
            offenders.is_empty(),
            "read the environment and storage through the manifest's accessors: {offenders:?}"
        );
        // Every literal a plugin reads is in its own manifest.
        let listings = describe();
        for listing in &listings {
            let dir = root.join("plugins").join(listing.id).join("src");
            let mut code = String::new();
            sources(&dir, &mut code);
            for name in literals_read(&code) {
                assert!(
                    listing.env.contains(&name.as_str()),
                    "{} reads `{name}` without declaring it",
                    listing.id
                );
            }
        }
    }

    /// The production code of every `.rs` file under `dir`, concatenated.
    fn sources(dir: &std::path::Path, out: &mut String) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let test_only = test_only_modules(dir);
        for entry in entries.flatten() {
            let path = entry.path();
            if is_test_only(&path, &test_only) {
                continue;
            }
            if path.is_dir() {
                sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push_str(&without_tests(
                    &std::fs::read_to_string(&path).unwrap_or_default(),
                ));
            }
        }
    }

    /// The text with each `#[cfg(test)]` item removed (a module, an impl, a const), and nothing
    /// else: production code after a test item is still read.
    fn without_tests(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find("#[cfg(test)]") {
            out.push_str(&rest[..at]);
            let item = &rest[at..];
            let (brace, semi) = (item.find('{'), item.find(';'));
            let end = match (brace, semi) {
                (Some(b), Some(s)) if s < b => s + 1,
                (Some(b), _) => {
                    let mut depth = 0_usize;
                    let mut end = item.len();
                    for (i, c) in item[b..].char_indices() {
                        match c {
                            '{' => depth += 1,
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    end = b + i + 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    end
                }
                (None, Some(s)) => s + 1,
                (None, None) => item.len(),
            };
            rest = &item[end..];
        }
        out.push_str(rest);
        out
    }

    /// The literal names in `env::var(&crate::MANIFEST, "…")` calls.
    fn literals_read(code: &str) -> Vec<String> {
        let mut names = Vec::new();
        for part in code.split("env::var(&crate::MANIFEST,").skip(1) {
            let arg = part.trim_start();
            if let Some(lit) = arg.strip_prefix('"')
                && let Some(end) = lit.find('"')
            {
                names.push(lit[..end].to_owned());
            }
        }
        names
    }

    /// The modules the module files in `dir` (`lib.rs`, `main.rs`, `mod.rs`, or the file named
    /// after `dir` beside it) declare test-only, `#[cfg(test)]` or behind the `testing`
    /// feature (`#[cfg(any(test, feature = "testing"))]`, test support for other crates): their
    /// files are not production code.
    fn test_only_modules(dir: &std::path::Path) -> Vec<String> {
        let mut names = Vec::new();
        let files = ["lib.rs", "main.rs", "mod.rs"]
            .map(|f| dir.join(f))
            .into_iter()
            .chain([dir.with_extension("rs")]);
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let compact: String = text.split_whitespace().collect();
            for marker in ["#[cfg(test)]", "#[cfg(any(test,feature=\"testing\"))]"] {
                for part in compact.split(marker).skip(1) {
                    let mut rest = part;
                    // Further attributes on the same declaration.
                    while rest.starts_with("#[") {
                        let mut depth = 0_usize;
                        let mut end = rest.len();
                        for (i, c) in rest.char_indices() {
                            match c {
                                '[' => depth += 1,
                                ']' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        end = i + 1;
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        rest = &rest[end..];
                    }
                    let rest = rest
                        .strip_prefix("pub(crate)")
                        .or_else(|| rest.strip_prefix("pub"))
                        .unwrap_or(rest);
                    let Some(decl) = rest.strip_prefix("mod") else {
                        continue;
                    };
                    let name: String = decl
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    // `mod name;` names a file; an inline `mod name { … }` is `without_tests`'.
                    if !name.is_empty() && decl[name.len()..].starts_with(';') {
                        names.push(name);
                    }
                }
            }
        }
        names
    }

    /// Whether `path` (a module's file, or its directory) is one of `test_only`.
    fn is_test_only(path: &std::path::Path, test_only: &[String]) -> bool {
        let name = if path.is_dir() {
            path.file_name()
        } else {
            path.file_stem()
        };
        name.and_then(|n| n.to_str())
            .is_some_and(|n| test_only.iter().any(|t| t == n))
    }

    /// Production code that reaches for the environment or storage around its manifest.
    fn walk(dir: &std::path::Path, offenders: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let test_only = test_only_modules(dir);
        for entry in entries.flatten() {
            let path = entry.path();
            if is_test_only(&path, &test_only) {
                continue;
            }
            if path.is_dir() {
                if path
                    .file_name()
                    .is_some_and(|n| n != "target" && n != "tests")
                {
                    walk(&path, offenders);
                }
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") || path.ends_with("build.rs") {
                continue;
            }
            let code = without_tests(&std::fs::read_to_string(&path).unwrap_or_default());
            let compact: String = code.split_whitespace().collect();
            let bad = compact.contains("std::env::var")
                || compact.contains("usestd::env")
                || compact.contains("usestd::{env")
                || compact.contains("use::std::env")
                || compact.contains("/proc/self/environ")
                || compact.contains("option_env!(")
                // An accessor names its own plugin's manifest.
                || compact.split("env::var(").skip(1).any(|a| {
                    !(a.starts_with("&crate::MANIFEST,") || a.starts_with("self.manifest,"))
                })
                // A configured name comes from config, never a literal.
                || compact
                    .split("env::operator_named(&crate::MANIFEST,")
                    .skip(1)
                    .any(|a| a.starts_with('"'))
                // A store is picked with the plugin's own prefixes.
                || compact
                    .split(".pick(")
                    .skip(1)
                    .any(|a| a.starts_with('&') || a.starts_with('['));
            if bad {
                offenders.push(path.display().to_string());
            }
        }
    }

    /// Spec 010: a core table without a grant would be unreachable under per-plugin roles, so a
    /// new one fails here until the role plan lists it.
    #[test]
    fn every_core_table_has_a_core_grant() {
        let mut created = Vec::new();
        for set in migration_sets().iter().filter(|s| s.schema == "core") {
            for migration in set.migrations {
                for part in migration
                    .sql
                    .split("CREATE TABLE IF NOT EXISTS ")
                    .skip(1)
                    .chain(migration.sql.split("CREATE TABLE ").skip(1))
                {
                    let name: String = part
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    if !name.is_empty() && name != "IF" {
                        created.push(name);
                    }
                }
            }
        }
        assert!(created.len() >= 20, "read the core migrations: {created:?}");
        for table in &created {
            assert!(
                ever_one_db::roles::CORE_TABLES.contains(&table.as_str()),
                "core table `{table}` has no grant in ever_one_db::roles: add it to CORE_TABLES \
                 and to the groups that need it"
            );
            let granted = ever_one_db::roles::APP_CORE
                .iter()
                .chain(ever_one_db::roles::BASE)
                .chain(
                    ever_one_plugin_api::CoreAccess::ALL
                        .iter()
                        .flat_map(|a| ever_one_db::roles::bundle(*a)),
                )
                .any(|g| g.object == table);
            assert!(granted, "no role may reach core table `{table}`");
        }
    }

    /// Spec 010: roles and grants are reconciled from code; a migration that switches role or
    /// grants would escape its owner (and also runs in `off`, where the roles may not exist).
    #[test]
    fn no_migration_changes_roles_or_grants() {
        for set in migration_sets() {
            for migration in set.migrations {
                let sql: String = migration
                    .sql
                    .lines()
                    .map(|l| l.split("--").next().unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .to_ascii_uppercase();
                let compact: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                for forbidden in [
                    "SET ROLE",
                    "RESET ROLE",
                    "SET LOCAL ROLE",
                    "SET SESSION ROLE",
                    "SESSION AUTHORIZATION",
                    "GRANT ",
                    "REVOKE ",
                    "OWNER TO",
                    "CREATE ROLE",
                    "ALTER ROLE",
                    "SECURITY DEFINER",
                ] {
                    assert!(
                        !compact.contains(forbidden),
                        "{} {}: `{forbidden}` belongs to ever_one_db::roles, not a migration",
                        set.schema,
                        migration.name
                    );
                }
            }
        }
    }

    /// Spec 014 A0-1: the default build carries the Ever One platform plugins, only the token-holding
    /// backends privileged (spec 015: `SecretsRead`); the API
    /// plugins declare `PlatformApi` (their routes are on the platform listener only).
    #[test]
    fn the_ever_platform_plugins_are_in_the_default_build() {
        let listing = describe();
        let position = |id: &str| {
            listing
                .iter()
                .position(|l| l.id == id)
                .unwrap_or_else(|| panic!("{id} is not in the default build"))
        };
        for id in ["provisioner", "agent-runtime", "inference-gateway"] {
            assert!(
                listing[position(id)]
                    .capabilities
                    .contains(&"PlatformApi".to_owned()),
                "{id} serves the platform listener"
            );
        }
        for id in [
            "provisioner",
            "provisioner-k8s",
            "provisioner-hetzner",
            "provisioner-proxmox",
            "agent-runtime",
            "inference-gateway",
        ] {
            let l = &listing[position(id)];
            // Spec 015: the Hetzner and Proxmox backends hold their targets' API tokens.
            let expected: &[&str] = if matches!(id, "provisioner-hetzner" | "provisioner-proxmox") {
                &["SecretsRead"]
            } else {
                &[]
            };
            assert_eq!(l.privileged, expected, "{id}");
            assert!(l.topics.is_empty(), "{id} publishes no public topic");
        }
    }

    #[test]
    fn every_plugin_owns_the_schema_named_after_it() {
        for listing in describe() {
            if let Some(schema) = listing.schema {
                assert_eq!(schema, format!("p_{}", listing.id.replace('-', "_")));
            }
        }
    }

    /// The plugin whose copy of the secrets backends reaches a connected account's credential slot
    /// (a name in the contract) is the `accounts` plugin, whose id keys the credential lender here.
    #[cfg(feature = "plugin-accounts")]
    #[test]
    fn the_credential_slot_owner_is_the_accounts_plugin() {
        assert_eq!(
            ever_one_plugin_accounts::MANIFEST.id.as_str(),
            ever_one_secrets_api::ACCOUNT_SLOT_OWNER
        );
    }

    /// In the default build `metrics-prom` is bound with exactly its own kind, the constant its
    /// pusher answers, so a renamed kind moves both; a plugin with no row is bound with none:
    /// `observe`, which pushes every export through the pushers, and `metrics-fake`, which
    /// registers `fake` but is not composed here.
    #[cfg(feature = "plugin-metrics-prom")]
    #[test]
    fn each_pusher_plugin_is_bound_with_its_own_kind() {
        let table: Vec<(&str, &[&str])> = super::metric_pusher_providers()
            .into_iter()
            .map(|(plugin, kinds)| (plugin.as_str(), kinds))
            .collect();
        assert_eq!(table, [("metrics-prom", &["prometheus-remote-write"][..])]);
        assert_eq!(
            ever_one_plugin_metrics_prom::pusher::KIND,
            "prometheus-remote-write"
        );
        assert_eq!(
            super::metric_pusher_kinds(ever_one_plugin_metrics_prom::MANIFEST.id),
            Some(&["prometheus-remote-write"][..])
        );
        for plugin in ["observe", "metrics-fake", "console"] {
            assert_eq!(
                super::metric_pusher_kinds(ever_one_plugin_api::PluginId::new(plugin)),
                None,
                "{plugin}"
            );
        }
    }

    /// The copy the binder gives `metrics-prom` registers its pusher, and `observe`'s copy, which
    /// pushes every export with its credential, is refused.
    #[cfg(feature = "plugin-metrics-prom")]
    #[tokio::test]
    async fn the_binder_lets_only_metrics_prom_register_its_pusher() {
        use std::sync::Arc;

        use ever_one_metrics_api::{MetricPusher, MetricPushers};

        let root = crate::app::root_map_for_tests().unwrap();
        let pusher = || -> Arc<dyn MetricPusher> {
            Arc::new(ever_one_plugin_metrics_prom::pusher::RemoteWritePusher::new(false).unwrap())
        };
        let observe = ever_one_plugin_api::PluginId::new("observe");
        let own = super::bind_shared_slots(&root, root.clone(), observe).unwrap();
        let refused = own
            .get::<MetricPushers>()
            .unwrap()
            .register(pusher())
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains("`observe`"),
            "{refused}"
        );
        assert!(
            root.get::<MetricPushers>().unwrap().kinds().is_empty(),
            "a refused pusher was registered"
        );
        let prom = ever_one_plugin_metrics_prom::MANIFEST.id;
        let own = super::bind_shared_slots(&root, root.clone(), prom).unwrap();
        own.get::<MetricPushers>()
            .unwrap()
            .register(pusher())
            .unwrap();
        assert_eq!(
            root.get::<MetricPushers>().unwrap().kinds(),
            ["prometheus-remote-write"]
        );
    }

    /// In the default build each backend plugin is bound with exactly its own id, each id has one
    /// provider, and the ids are the contract's `KNOWN_BACKENDS`, in order (the contract's, so a
    /// build without the `secrets` plugin checks them too); a plugin that provides none is bound
    /// with none. Each id is the constant the plugin's backend answers, so a renamed id moves both.
    #[cfg(all(
        feature = "plugin-secrets-ever",
        feature = "plugin-secrets-openbao",
        feature = "plugin-secrets-github",
        feature = "plugin-secrets-doppler"
    ))]
    #[test]
    fn each_backend_plugin_is_bound_with_its_own_id() {
        let table: Vec<(&str, &[&str])> = super::secrets_backend_providers()
            .into_iter()
            .map(|(plugin, ids)| (plugin.as_str(), ids))
            .collect();
        assert_eq!(
            table,
            [
                ("secrets-ever", &["ever"][..]),
                ("secrets-openbao", &["openbao"][..]),
                ("secrets-github", &["github"][..]),
                ("secrets-doppler", &["doppler"][..]),
            ]
        );
        let ids: Vec<&str> = table
            .iter()
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();
        assert_eq!(ids, ever_one_secrets_api::KNOWN_BACKENDS);
        for &(plugin, ids) in &table {
            assert_eq!(
                super::secrets_backend_ids(ever_one_plugin_api::PluginId::new(plugin)),
                Some(ids)
            );
        }
        for plugin in ["secrets", "accounts", "databases", "secrets-aws"] {
            assert_eq!(
                super::secrets_backend_ids(ever_one_plugin_api::PluginId::new(plugin)),
                None,
                "{plugin}"
            );
        }
    }

    /// In the default build each manager plugin is bound with exactly its own id, each id has one
    /// provider, and the ids are the contract's `KNOWN_MANAGERS`, in order; a plugin that provides
    /// none, the `secrets` plugin that binds workspaces to them included, is bound with none. Each
    /// id is the constant the plugin's manager answers, so a renamed id moves both.
    #[cfg(all(
        feature = "plugin-secrets-aws",
        feature = "plugin-secrets-azure",
        feature = "plugin-secrets-doppler",
        feature = "plugin-secrets-gcp",
        feature = "plugin-secrets-infisical",
        feature = "plugin-secrets-openbao"
    ))]
    #[test]
    fn each_manager_plugin_is_bound_with_its_own_id() {
        let table: Vec<(&str, &[&str])> = super::external_manager_providers()
            .into_iter()
            .map(|(plugin, ids)| (plugin.as_str(), ids))
            .collect();
        assert_eq!(
            table,
            [
                ("secrets-aws", &["aws"][..]),
                ("secrets-azure", &["azure"][..]),
                ("secrets-doppler", &["doppler"][..]),
                ("secrets-gcp", &["gcp"][..]),
                ("secrets-infisical", &["infisical"][..]),
                ("secrets-openbao", &["openbao"][..]),
            ]
        );
        let ids: Vec<&str> = table
            .iter()
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();
        assert_eq!(ids, ever_one_secrets_api::KNOWN_MANAGERS);
        for &(plugin, ids) in &table {
            assert_eq!(
                super::external_manager_ids(ever_one_plugin_api::PluginId::new(plugin)),
                Some(ids)
            );
        }
        for plugin in ["secrets", "secrets-ever", "secrets-github", "accounts"] {
            assert_eq!(
                super::external_manager_ids(ever_one_plugin_api::PluginId::new(plugin)),
                None,
                "{plugin}"
            );
        }
    }
}
