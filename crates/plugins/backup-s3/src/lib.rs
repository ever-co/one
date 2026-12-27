//! `backup-s3` — the backup destination provider `s3` (spec 036 / H15 decisions 2, 5, 6): any
//! S3-compatible bucket, through `crates/s3` (no SDK).
//!
//! - A destination names an endpoint, a region, a bucket, a prefix and its addressing; its keys
//!   (`access_key`, `secret_key`) are opened for each call and never leave One. Nodes upload
//!   through presigned part URLs scoped to one upload's key, for 6 hours (decision 6).
//! - Endpoints are public `https` (the `crates/outbound` rule against SSRF); `http` reaches this
//!   machine only on a loopback installation, and an operator may allow private endpoints with
//!   `{"allow_private_endpoints": true}` (a self-hosted store on the LAN).
//! - Presets fill the endpoint pattern and the addressing (decision 5).
//! - `check` puts, reads and removes a probe, then reads the bucket's versioning, its default
//!   object lock and the store's clock (decision 7).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

mod destination;
mod presets;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_backup_api::{
    BackupDestination, BackupDestinations, BackupError, DestinationConfig, DestinationProvider,
    DestinationSecrets, Preset,
};
use ever_one_http_api::PublicUrl;
use ever_one_outbound::public;
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use ever_one_s3::{Client, Endpoint, StaticSecrets};
use serde::Deserialize;
use serde_json::{Value, json};

pub use destination::{
    MAX_PART, MAX_PARTS, MAX_PRESIGN, MAX_SERVER_COPY, MAX_URL_BATCH, MIN_PART, PART_URL_TTL,
    S3Destination, URL_BATCH,
};
pub use presets::presets;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("backup-s3"),
    name: "Backups in an S3-compatible bucket",
    version: "0.1.0",
    description: "Backup objects in any S3-compatible bucket, with presets for common stores.",
    capabilities: &[],
    permissions: &[],
    // A destination's endpoint is the customer's choice, checked by the public-address rule.
    outbound_hosts: &["*"],
    env: &[],
    storage: &[],
};

/// The longest one request may take: a part, or a whole object streamed for a restore.
const REQUEST_TIMEOUT: Duration = Duration::from_hours(24);

/// The signing region when a destination names none.
const DEFAULT_REGION: &str = "us-east-1";

/// The provider.
pub struct S3Provider {
    /// Public addresses only.
    public: reqwest::Client,
    /// Private addresses too (never link-local or a metadata address).
    private: reqwest::Client,
    loopback: bool,
    allow_private: bool,
}

impl std::fmt::Debug for S3Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Provider")
            .field("loopback", &self.loopback)
            .field("allow_private", &self.allow_private)
            .finish_non_exhaustive()
    }
}

impl S3Provider {
    /// The provider on an installation answering on loopback (`loopback`: `http` to this machine
    /// is allowed), with private endpoints allowed or not.
    ///
    /// # Errors
    /// When the HTTP clients cannot be set up.
    pub fn new(loopback: bool, allow_private: bool) -> Result<Self, String> {
        Ok(Self {
            public: public::client(false, REQUEST_TIMEOUT).map_err(|e| e.to_string())?,
            private: public::client(true, REQUEST_TIMEOUT).map_err(|e| e.to_string())?,
            loopback,
            allow_private,
        })
    }

    /// The destination over `config` and `secrets`, as an `S3Destination`.
    ///
    /// # Errors
    /// `Invalid` for an endpoint, a bucket, keys or a prefix it cannot use.
    pub fn destination(
        &self,
        config: &DestinationConfig,
        secrets: &DestinationSecrets,
    ) -> Result<S3Destination, BackupError> {
        let invalid = |what: &str| BackupError::Invalid(format!("an S3 destination {what}"));
        let endpoint = config
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .ok_or_else(|| invalid("needs an endpoint"))?;
        let url = public::check_url(endpoint, self.loopback, self.allow_private)
            .map_err(|e| BackupError::Invalid(format!("the endpoint: {e}")))?;
        if !url.path().trim_matches('/').is_empty() || url.query().is_some() {
            return Err(invalid("endpoint is a scheme and a host, without a path"));
        }
        let here =
            self.loopback && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        let http = if self.allow_private || here {
            self.private.clone()
        } else {
            self.public.clone()
        };
        let bucket = config
            .bucket
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty() && b.len() <= 63 && !b.contains(['/', '\\', ' ']))
            .ok_or_else(|| invalid("needs a bucket name"))?;
        let (Some(access_key), Some(secret_key)) =
            (secrets.get("access_key"), secrets.get("secret_key"))
        else {
            return Err(invalid("needs an access key and its secret"));
        };
        let client = Client::new(
            http,
            Endpoint {
                name: config.id.clone(),
                endpoint: url.as_str().trim_end_matches('/').to_owned(),
                region: config
                    .region
                    .as_deref()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .unwrap_or(DEFAULT_REGION)
                    .to_owned(),
                bucket: bucket.to_owned(),
                path_style: config.path_style,
            },
            Arc::new(StaticSecrets::new(access_key, secret_key)),
        )
        .map_err(BackupError::Invalid)?;
        S3Destination::new(client, &config.prefix)
    }
}

impl DestinationProvider for S3Provider {
    fn id(&self) -> &'static str {
        "s3"
    }

    fn presets(&self) -> Vec<Preset> {
        presets()
    }

    fn open(
        &self,
        config: &DestinationConfig,
        secrets: &DestinationSecrets,
    ) -> Result<Arc<dyn BackupDestination>, BackupError> {
        Ok(Arc::new(self.destination(config, secrets)?))
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// Destinations may name private endpoints (a self-hosted store on the LAN).
    #[serde(default)]
    allow_private_endpoints: bool,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// The plugin: registers the `s3` provider.
#[derive(Debug, Default)]
pub struct S3BackupPlugin;

impl S3BackupPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for S3BackupPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "allow_private_endpoints": { "type": "boolean", "description": "Let destinations name private endpoints (a self-hosted store on the LAN); default false." }
            },
            "additionalProperties": false
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = settings(cx.config())?;
        let r = cx.resources();
        let loopback = r.get::<PublicUrl>().is_some_and(|u| u.is_loopback());
        if settings.allow_private_endpoints {
            tracing::warn!("backup-s3 destinations may name private endpoints");
        }
        let provider = S3Provider::new(loopback, settings.allow_private_endpoints)
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        if let Some(destinations) = r.get::<BackupDestinations>() {
            destinations.register(Arc::new(provider));
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod sandbox_tests;
#[cfg(test)]
mod tests;
