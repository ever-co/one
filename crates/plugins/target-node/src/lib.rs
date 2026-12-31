//! `target-node` — one server running the node agent as a workload target (spec 026 / H05, plan
//! §2): the adapter registered for [`TargetKind::Node`].
//!
//! - [`compile`] turns a workload into the processes the node runs (images by digest, limits,
//!   restart policy, the project-environment network, names by definition), and refuses what a
//!   node does not run yet, with the reason.
//! - [`adapter::NodeTarget`] carries the verbs over the agent's link: `plan` is the shared diff
//!   ([`Plan::diff`]) against what the node reports; `apply` and `destroy` send the node the
//!   workload's scoped desired state, once per key; `observe` reads the workload's scope back.
//!   `logs`, `exec`, `metrics`, `export` and runs answer `unsupported` until their PRs.
//! - [`relay`] carries the hosts of nodes without public ingress through One (spec 027 / H06
//!   decision 17): its listeners, when the installation names them, and the
//!   dial-back WebSocket `/rt/edge/tunnel/{stream}`.
//!
//! [`TargetKind::Node`]: ever_one_deploy_api::workload_target::TargetKind::Node
//! [`Plan::diff`]: ever_one_deploy_api::workload_target::Plan::diff

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod adapter;
pub use adapter::app_gateway;
mod certificates;
pub mod compile;
pub mod edge;
mod export;
mod gate;
mod grants;
pub mod jobs;
pub mod logs;
pub mod metrics;
pub mod ports;
pub mod relay;
pub mod scopes;
mod secrets;
pub mod status;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use ever_one_deploy_api::workload_target::{TargetDirectory, WorkloadTargets};
use ever_one_http_api::HttpSurface;
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration,
};

pub use adapter::NodeTarget;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("target-node"),
    name: "Servers as workload targets",
    version: "0.1.0",
    description: "Run workloads on servers with the node agent: the agent's container engine, one project-environment network each.",
    // What it sent of each workload's edge scope (spec 027 / H06 decision 16).
    capabilities: &[Capability::DbOwnSchema],
    permissions: &[],
    outbound_hosts: &[],
    // Where the relay listens (spec 027 / H06 decision 17); neither: no relay.
    env: &[RELAY_HTTP_LISTEN, RELAY_HTTPS_LISTEN, RELAY_NAME],
    storage: &[],
};

/// The relay's plain HTTP listener (`host:port`), for nodes without public ingress.
pub const RELAY_HTTP_LISTEN: &str = "ONE_EDGE_RELAY_HTTP_LISTEN";
/// The relay's TLS listener (`host:port`): the client's TLS goes through to the node's edge.
pub const RELAY_HTTPS_LISTEN: &str = "ONE_EDGE_RELAY_HTTPS_LISTEN";
/// The relay's public name (`one-relay.ever.co`): the `CNAME` of a tunnelled node's hosts.
pub const RELAY_NAME: &str = "ONE_EDGE_RELAY_NAME";

/// The relay setting `key` (`relay.<key>` in the plugin's settings), else the variable `name`.
fn relay_setting(config: &serde_json::Value, key: &str, name: &str) -> Option<String> {
    config
        .pointer(&format!("/relay/{key}"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .or_else(|| ever_one_plugin_api::env::var(&crate::MANIFEST, name).ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_115_190_000,
        name: "edge_scopes",
        sql: include_str!("../migrations/20261115190000_edge_scopes.sql"),
    },
    // The node ports of layer-4 routes (spec 027 / H06 decision 16).
    Migration {
        version: 20_261_130_000_000,
        name: "node_ports",
        sql: include_str!("../migrations/20261130000000_node_ports.sql"),
    },
    // What nodes without public ingress served through the relay (decision 17).
    Migration {
        version: 20_261_201_000_000,
        name: "relay_usage",
        sql: include_str!("../migrations/20261201000000_relay_usage.sql"),
    },
    Migration {
        version: 20_261_229_000_000,
        name: "route_receipt",
        sql: include_str!("../migrations/20261229000000_route_receipt.sql"),
    },
];

/// The plugin.
#[derive(Default)]
pub struct NodeTargetPlugin {
    /// The relay, once `init` made it (it needs the store).
    relay: OnceLock<Arc<relay::Relay>>,
}

impl NodeTargetPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            relay: OnceLock::new(),
        }
    }

    /// Makes the relay and starts its listeners, when the installation names them: the plugin's
    /// settings (`relay.http_listen`, `relay.https_listen`), else the environment.
    async fn start_relay(
        &self,
        cx: &PluginContext,
        directory: &TargetDirectory,
    ) -> PluginResult<()> {
        let r = cx.resources();
        let Some(pool) = r.get::<sqlx::PgPool>() else {
            return Ok(());
        };
        let meters = r
            .get::<ever_one_edge_api::tunnel::RelayMeters>()
            .unwrap_or_default();
        let relay = Arc::new(relay::Relay::new(directory.clone(), pool, meters));
        let _ = self.relay.set(relay.clone());
        for (setting, name, port) in [
            (
                "http_listen",
                RELAY_HTTP_LISTEN,
                ever_one_edge_api::tunnel::TunnelPort::Http,
            ),
            (
                "https_listen",
                RELAY_HTTPS_LISTEN,
                ever_one_edge_api::tunnel::TunnelPort::Https,
            ),
        ] {
            let Some(address) = relay_setting(cx.config(), setting, name) else {
                continue;
            };
            let listener = tokio::net::TcpListener::bind(address.trim())
                .await
                .map_err(|e| PluginError::init(MANIFEST.id, format!("{name}={address}: {e}")))?;
            // The address it bound (with port 0 the system picks the port), for whoever reads it.
            let bound = listener
                .local_addr()
                .map_err(|e| PluginError::init(MANIFEST.id, format!("{name}={address}: {e}")))?;
            if let Some(listeners) = r.get::<ever_one_edge_api::tunnel::RelayListeners>() {
                listeners.bound(port, bound);
            }
            tracing::info!(address = %bound, ?port, "relay: listening");
            tokio::spawn(relay.clone().serve(listener, port));
        }
        Ok(())
    }
}

/// `GET /rt/edge/tunnel/{stream}`: a node dials back for one stream, its token as the bearer.
async fn tunnel_socket(
    State(relay): State<Arc<relay::Relay>>,
    Path(stream): Path<String>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    if !ever_one_edge_api::tunnel::valid_stream(&stream) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(socket) = relay.take(&stream, token) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    upgrade
        .on_upgrade(move |ws| async move {
            let _ = socket.send(ws);
        })
        .into_response()
}

impl HttpSurface for NodeTargetPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        Router::new()
    }

    fn root_router(&self) -> Option<Router> {
        let relay = self.relay.get().cloned()?;
        Some(
            Router::new()
                .route(
                    &format!("{}/{{stream}}", ever_one_edge_api::tunnel::TUNNEL_PREFIX),
                    get(tunnel_socket),
                )
                .with_state(relay),
        )
    }
}

/// The node target (and its volumes) in the targets slots, with the slots it reads; the hosts of
/// nodes without public ingress point at `relay_name`.
fn register_adapter(
    r: &ever_one_plugin_api::Resources,
    directory: &TargetDirectory,
    relay_name: Option<&str>,
) -> PluginResult<()> {
    if let Some(targets) = r.get::<WorkloadTargets>() {
        let mut adapter = NodeTarget::new(directory.clone());
        if let Some(name) = relay_name {
            adapter = adapter.with_relay_name(name);
        }
        if let Some(releases) = r.get::<ever_one_resources_api::slots::Releases>() {
            adapter = adapter.with_releases(releases);
        }
        if let Some(specs) = r.get::<ever_one_resources_api::slots::ResourceSpecs>() {
            adapter = adapter.with_specs(specs);
        }
        if let Some(names) = r.get::<ever_one_edge_api::EdgeNames>() {
            adapter = adapter.with_names(names);
        }
        if let Some(config) = r.get::<ever_one_secrets_api::config::ConfigResolver>() {
            adapter = adapter.with_config(config);
        }
        if let Some(jobs) = r.get::<ever_one_deploy_api::job_reports::JobReports>() {
            adapter = adapter.with_jobs(jobs);
        }
        // A binding change sends a workload's edge scope again: the adapter keeps what
        // it sent, and the refresh slot reaches it.
        if let Some(pool) = r.get::<sqlx::PgPool>() {
            let scopes = scopes::Scopes::new(pool);
            adapter = adapter.with_scopes(scopes.clone());
            if let Some(slot) = r.get::<ever_one_edge_api::EdgeRefresh>() {
                slot.register(Arc::new(scopes::Refresher {
                    adapter: adapter.clone(),
                    scopes,
                }));
            }
        }
        // Its volumes (spec 034 / H13), over the same links.
        if let Some(volumes) = r.get::<ever_one_deploy_api::volume_target::VolumeTargets>() {
            volumes.register(Arc::new(adapter.clone()));
        }
        let adapter = Arc::new(adapter);
        if let Some(hosts) = r.get::<ever_one_app_target_api::PrivateAppHosts>() {
            hosts
                .register(adapter.clone())
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        targets.register(adapter);
    }
    Ok(())
}

#[async_trait]
impl Plugin for NodeTargetPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let directory = r.require::<TargetDirectory>(MANIFEST.id)?;
        register_adapter(
            r,
            &directory,
            relay_setting(cx.config(), "name", RELAY_NAME).as_deref(),
        )?;
        // Pulls with just-in-time credentials: a node asks for its image's registry.
        if let (Some(asks), Some(specs)) = (
            r.get::<ever_one_node_proto::NodeAsks>(),
            r.get::<ever_one_resources_api::slots::ResourceSpecs>(),
        ) {
            asks.add(
                ever_one_node_proto::runtime::REGISTRY_PULL,
                Arc::new(grants::PullGrants {
                    specs,
                    directory: directory.clone(),
                    registries: r
                        .get::<ever_one_image_registry_api::RegistryReaders>()
                        .unwrap_or_default(),
                }),
            );
        }
        // The `platform` gate (spec 027 / H06 decision 4a).
        gate::register(r, &directory).map_err(|e| PluginError::init(MANIFEST.id, e))?;
        // Secrets fetched just in time (spec 025 / H04): a node asks for its release's.
        if let (Some(asks), Some(specs)) = (
            r.get::<ever_one_node_proto::NodeAsks>(),
            r.get::<ever_one_resources_api::slots::ResourceSpecs>(),
        ) {
            asks.add(
                ever_one_node_proto::runtime::SECRET_VALUE,
                Arc::new(secrets::SecretValues {
                    specs,
                    directory: directory.clone(),
                    catalog: r
                        .get::<ever_one_resources_api::slots::ResourceCatalog>()
                        .unwrap_or_default(),
                    config: r
                        .get::<ever_one_secrets_api::config::ConfigResolver>()
                        .unwrap_or_default(),
                    keys: r
                        .get::<ever_one_deploy_api::volume_target::VolumeKeys>()
                        .unwrap_or_default(),
                }),
            );
        }
        // Certificates a node's edge obtained go to One and come back (spec 027 / H06).
        if let (Some(asks), Some(specs), Some(names)) = (
            r.get::<ever_one_node_proto::NodeAsks>(),
            r.get::<ever_one_resources_api::slots::ResourceSpecs>(),
            r.get::<ever_one_edge_api::EdgeNames>(),
        ) {
            let certificates = Arc::new(certificates::Certificates {
                specs,
                directory: directory.clone(),
                names,
            });
            // Certificates written into process files, before the process starts.
            asks.add(
                ever_one_node_proto::runtime::CERTIFICATE_VALUE,
                Arc::new(certificates::Deliver(certificates.clone())),
            );
            asks.add(
                ever_one_edge_api::kept::KEEP,
                Arc::new(certificates::Keep(certificates.clone())),
            );
            asks.add(
                ever_one_edge_api::kept::FETCH,
                Arc::new(certificates::Take(certificates)),
            );
        }
        // What a node pushes: its workloads' status, output (spec 037 / H16) and metrics
        // (H16, minute aggregates), and its jobs' reports (spec 040 / H19).
        status::register(r, directory.clone());
        logs::register(r, directory.clone());
        metrics::register(r, directory.clone());
        jobs::register(r, directory.clone());
        // Nodes without public ingress serve through One's relay (decision 17).
        self.start_relay(cx, &directory).await
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_target_node",
            migrations: MIGRATIONS,
        })
    }
}

#[cfg(test)]
mod tests;
