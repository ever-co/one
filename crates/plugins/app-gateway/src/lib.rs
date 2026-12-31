//! `app-gateway` — the app gateway at One (spec 088 / H67, plan sections 1 and 5).
//!
//! One keeps, for each gateway on a target of a workspace, the apps it serves and the policy
//! document that tells it who may open them, signed with the workspace's policy key. The gateway
//! asks for that document over the link (`/v1/app-gateway/link/*`) and reports back. This plugin
//! fills the contract's slots: `GatewayApps`, where `resources` and the deploy step publish an
//! app, and `GatewayControls`, which answers the link.
//!
//! What is here so far (T16): the schema of the tables T16 uses and the
//! rights of decision 75; the workspace's policy key ([`keys`]), a gateway's document made from the
//! tables and signed ([`document`]) as this installation ([`owner`]), and its versions kept
//! ([`publish`]); apps published, withdrawn and told ([`apps`], the `GatewayApps` slot) and the
//! link's answers ([`control`], the `GatewayControls` slot), and the program `app-gateway.publish`
//! that tells each gateway a change signed for and waits for it ([`program`]). With no gateway it
//! does nothing, and
//! without the plugin (the server's feature `plugin-app-gateway` off) today's wall works as before
//! (A-H67-45).
//!
//! Rights (H23's hosting verbs, granted by a role binding on a project or environment):
//! `app-gateway:read` (view), `app-gateway:approve` (deploy), `app-gateway:manage` and
//! `app-gateway:install` (admin), and the extra verb `app-gateway:audit` at `view-sensitive`.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod apps;
pub mod control;
pub mod document;
pub mod install;
pub mod keys;
pub mod owner;
pub mod program;
pub mod publish;
#[cfg(test)]
mod testing;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_app_gateway_api::{GatewayApps, GatewayControls, GatewayLinks};
use ever_one_app_gateway_link::LinkApi;
use ever_one_http_api::{HttpSurface, PublicUrl};
use ever_one_plugin_api::{
    Capability, CoreAccess, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, ProgramDefinition, Registrar, Registration,
};

/// Seeing the gateways, the apps behind them and who may open them.
pub const READ: &str = "app-gateway:read";

/// Answering the requests to open an app (the app's admins).
pub const APPROVE: &str = "app-gateway:approve";

/// Changing who may open an app, and the gateway's settings.
pub const MANAGE: &str = "app-gateway:manage";

/// Installing, updating, moving and removing a gateway.
pub const INSTALL: &str = "app-gateway:install";

/// Reading and exporting the gateway's audit rows: a sensitive read.
pub const AUDIT: &str = "app-gateway:audit";

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("app-gateway"),
    name: "App gateway",
    version: "0.1.0",
    description: "The app gateway at One: the gateways, the apps they serve, their signed policy documents.",
    capabilities: &[Capability::DbOwnSchema, Capability::ProgramsRun],
    permissions: &[READ, APPROVE, MANAGE, INSTALL, AUDIT],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_221_123_000,
        name: "gateways",
        sql: include_str!("../migrations/20261221123000_gateways.sql"),
    },
    Migration {
        version: 20_261_221_150_000,
        name: "installation",
        sql: include_str!("../migrations/20261221150000_installation.sql"),
    },
    Migration {
        version: 20_261_221_160_000,
        name: "late",
        sql: include_str!("../migrations/20261221160000_late.sql"),
    },
    Migration {
        version: 20_261_229_090_000,
        name: "node_installations",
        sql: include_str!("../migrations/20261229090000_node_installations.sql"),
    },
    Migration {
        version: 20_261_229_103_000,
        name: "local_changes",
        sql: include_str!("../migrations/20261229103000_local_changes.sql"),
    },
    Migration {
        version: 20_261_231_024_000,
        name: "publications",
        sql: include_str!("../migrations/20261231024000_publications.sql"),
    },
];

/// The plugin: the links that tell the gateways, as `init` found them (none until a form's link
/// is installed), for its program, and the link the gateways call, built at `init`.
#[derive(Debug, Default)]
pub struct AppGatewayPlugin {
    installer: OnceLock<install::Installer>,
    links: OnceLock<Option<GatewayLinks>>,
    link: OnceLock<LinkApi>,
}

impl AppGatewayPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for AppGatewayPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_app_gateway",
            migrations: MIGRATIONS,
        })
    }

    fn hosting_verbs(&self) -> bool {
        true
    }

    fn extra_verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("audit", "view-sensitive")]
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        &[CoreAccess::Programs]
    }

    /// Policy publication and resumable private node installation.
    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        let links = self.links.get().cloned().flatten();
        vec![
            ever_one_programs::contribute(program::Publish::new(links)),
            ever_one_programs::contribute(install::Install::new(self.installer.get().cloned())),
        ]
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        if let Some(installer) = r.get::<install::Installer>() {
            let _ = self.installer.set(installer);
        }
        let pool = r.require::<sqlx::PgPool>(MANIFEST.id)?;
        // The backends register at their own `init`; the policy key's is looked up when it is
        // needed.
        let backends = r
            .get::<ever_one_secrets_api::SecretsBackends>()
            .unwrap_or_default();
        let signed = Arc::new(tokio::sync::Notify::new());
        // The links are installed by the plugins of their forms; the program looks them up when
        // it tells a gateway.
        let _ = self.links.set(r.get::<GatewayLinks>());
        let starter = r.get::<ever_one_programs::Starter>();
        if let Some(kinds) = r.get::<ever_one_approvals_api::ApprovalKinds>() {
            kinds
                .register(Arc::new(apps::review::Rights))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let probes = ever_one_app_gateway_link::probe::ProbeHub::default();
        if let Some(slot) = r.get::<GatewayApps>() {
            let publisher =
                apps::Publisher::new(pool.clone(), backends, Arc::clone(&signed), starter)
                    .with_probes(probes.clone())
                    .with_records(
                        r.get::<ever_one_approvals_api::ApprovalRecords>()
                            .unwrap_or_default(),
                    );
            slot.install(Arc::new(publisher))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        if let Some(slot) = r.get::<GatewayControls>() {
            slot.install(Arc::new(control::Control::new(pool, signed)))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
            // The gateways were installed with One's public origin: their requests name it.
            if let Some(public) = r.get::<PublicUrl>() {
                if let Some(link) = LinkApi::new(slot, &public.0) {
                    let _ = self.link.set(link.with_probes(probes));
                } else {
                    tracing::warn!(
                        "app-gateway: the public URL is no origin; the link answers nothing"
                    );
                }
            }
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        // No pages yet; the link's routes are the surface's.
        Ok(Vec::new())
    }
}

impl HttpSurface for AppGatewayPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    /// The link, `/v1/app-gateway/link/*` (L1, L2): the gateways' questions and reports, each
    /// proven by the control key the gateway was installed with, never by a session. The link
    /// checks the path the request came on (`OriginalUri`), not the one left after nesting. No
    /// routes before `init`, or when One's public URL is no origin.
    fn router(&self) -> axum::Router {
        self.link
            .get()
            .cloned()
            .map_or_else(axum::Router::new, |link| {
                axum::Router::new().nest("/link", link.router())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{AUDIT, AppGatewayPlugin, MANIFEST};
    use ever_one_app_gateway_api::GatewayControls;
    use ever_one_app_gateway_link::LinkApi;
    use ever_one_http_api::HttpSurface as _;
    use ever_one_plugin_api::Plugin;
    use tower::ServiceExt as _;

    /// The link answers under the plugin's routes once `init` built it, at the path the gateways
    /// call; before, the plugin has no routes. A request with no `ever-link` field is refused by
    /// the link itself (its control is not installed here: `503`), not left unrouted (`404`).
    #[tokio::test]
    async fn the_link_is_served_at_the_path_the_gateways_call() {
        let call = |plugin: &AppGatewayPlugin| {
            let app = axum::Router::new().nest("/v1/app-gateway", plugin.router());
            let request = axum::http::Request::get("/v1/app-gateway/link/policy")
                .header("host", "one.example.com")
                .body(axum::body::Body::empty())
                .unwrap();
            app.oneshot(request)
        };
        let plugin = AppGatewayPlugin::new();
        assert_eq!(call(&plugin).await.unwrap().status(), 404);
        let link = LinkApi::new(GatewayControls::new(), "https://one.example.com").unwrap();
        plugin.link.set(link).unwrap();
        let status = call(&plugin).await.unwrap().status();
        assert_ne!(status, 404);
        assert!(status == 401 || status == 503, "{status}");
    }

    #[test]
    fn the_manifest_is_valid_and_owns_its_schema() {
        assert!(MANIFEST.id.is_valid());
        let set = AppGatewayPlugin::new().migrations().expect("owns a schema");
        assert_eq!(set.schema, MANIFEST.id.schema_name());
        assert!(set.is_well_ordered());
    }

    /// Decision 75: the five rights, each the plugin's own, and the audit read is the extra verb at
    /// `view-sensitive`, the others H23's hosting verbs.
    #[test]
    fn its_rights_are_the_five_of_decision_75() {
        let plugin = AppGatewayPlugin::new();
        assert!(plugin.hosting_verbs());
        for permission in MANIFEST.permissions {
            assert!(
                permission.starts_with("app-gateway:"),
                "{permission} is not the plugin's"
            );
        }
        let verbs: Vec<&str> = MANIFEST
            .permissions
            .iter()
            .filter_map(|permission| permission.strip_prefix("app-gateway:"))
            .collect();
        assert_eq!(verbs, ["read", "approve", "manage", "install", "audit"]);
        assert_eq!(plugin.extra_verbs(), [("audit", "view-sensitive")]);
        assert_eq!(AUDIT, "app-gateway:audit");
    }
}
