//! `metrics-prom` (spec 037 / H16 decisions 17 and 22): a Prometheus-compatible
//! metrics store and the remote-write metric export.
//!
//! - **Store** ([`store::PromStore`]): with `ONE_METRICS_PROM_URL` (or `{"url": …}` in the
//!   plugin's config) set to a Prometheus or `VictoriaMetrics` server, the plugin installs it in
//!   the `MetricsStores` slot in place of the built-in `pg` store. Credentials:
//!   `ONE_METRICS_PROM_BEARER_TOKEN`, or `ONE_METRICS_PROM_USERNAME` and
//!   `ONE_METRICS_PROM_PASSWORD`. The address is the operator's, so a private one is allowed.
//! - **Export** ([`pusher::RemoteWritePusher`], kind `prometheus-remote-write`): registered in
//!   `MetricPushers` whenever the registry is there, for a team's own endpoint. Public addresses
//!   only, unless `{"allow_private": true}` or `ONE_METRICS_PROM_ALLOW_PRIVATE=1`.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::float_cmp,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod pusher;
pub mod remote_write;
pub mod store;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_metrics_api::{MetricPushers, MetricsStores};
use ever_one_plugin_api::{Capability, PluginError, PluginId};
use serde_json::Value;

use crate::remote_write::Auth;

/// The manifest.
pub static MANIFEST: ever_one_plugin_api::PluginManifest = ever_one_plugin_api::PluginManifest {
    id: PluginId::new("metrics-prom"),
    name: "Prometheus-compatible metrics",
    version: "0.1.0",
    description: "Keeps metrics in Prometheus or VictoriaMetrics and exports them by remote write.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["*"],
    env: &[
        "ONE_METRICS_PROM_URL",
        "ONE_METRICS_PROM_BEARER_TOKEN",
        "ONE_METRICS_PROM_USERNAME",
        "ONE_METRICS_PROM_PASSWORD",
        "ONE_METRICS_PROM_ALLOW_PRIVATE",
    ],
    storage: &[],
};

/// How long one call may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The store's credential from the environment.
fn store_auth() -> Auth {
    let token = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_METRICS_PROM_BEARER_TOKEN")
        .ok()
        .filter(|v| !v.is_empty());
    if let Some(token) = token {
        return Auth::Bearer(token);
    }
    let username = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_METRICS_PROM_USERNAME")
        .ok()
        .filter(|v| !v.is_empty());
    match username {
        Some(username) => Auth::Basic {
            username,
            password: ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_METRICS_PROM_PASSWORD")
                .unwrap_or_default(),
        },
        None => Auth::None,
    }
}

/// The plugin.
#[derive(Debug, Default)]
pub struct PromMetricsPlugin;

impl PromMetricsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ever_one_plugin_api::Plugin for PromMetricsPlugin {
    fn manifest(&self) -> &'static ever_one_plugin_api::PluginManifest {
        &MANIFEST
    }

    fn register(
        &self,
        _registrar: &mut ever_one_plugin_api::Registrar<'_>,
    ) -> ever_one_plugin_api::PluginResult<Vec<ever_one_plugin_api::Registration>> {
        Ok(Vec::new())
    }

    async fn init(
        &self,
        cx: &ever_one_plugin_api::PluginContext,
    ) -> ever_one_plugin_api::PluginResult<()> {
        let config = cx.config();
        let url = config
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_METRICS_PROM_URL")
                    .ok()
                    .filter(|v| !v.is_empty())
            });
        if let (Some(url), Some(stores)) = (url, cx.resources().get::<MetricsStores>()) {
            if reqwest::Url::parse(&url).is_err() {
                return Err(PluginError::init(
                    MANIFEST.id,
                    "ONE_METRICS_PROM_URL is not an address",
                ));
            }
            let client = ever_one_outbound::public::client(true, TIMEOUT)
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
            stores
                .install(Arc::new(store::PromStore::new(client, &url, store_auth())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let allow_private = config
            .get("allow_private")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_METRICS_PROM_ALLOW_PRIVATE")
                .is_ok_and(|v| v == "1");
        if let Some(pushers) = cx.resources().get::<MetricPushers>() {
            let pusher = pusher::RemoteWritePusher::new(allow_private)
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
            pushers
                .register(Arc::new(pusher))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        Ok(())
    }
}
