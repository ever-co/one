//! `cloud-digitalocean` — DigitalOcean as a cloud for servers (spec 004).
//!
//! - **Managed servers** use the installation's own account (`DIGITALOCEAN_TOKEN` by default);
//!   without it, only connected clouds are offered.
//! - **Connected clouds** use a team's own token, verified on connect and stored sealed by
//!   `compute`.
//! - Droplets boot Ubuntu with cloud-init user data that starts the runner agent; every droplet is
//!   tagged `ever-one`. Sizes are the platform's catalogue (micro … xxl) mapped to DigitalOcean
//!   slugs.
//! - **Connected accounts** (spec 081 / H60): the provider has the `inventory` capability
//!   ([`inventory`]: droplets, volumes, reserved IPs, firewalls, load balancers, managed
//!   databases, Kubernetes clusters, domains and optional snapshot metadata), and registers itself as the account
//!   provider `digitalocean` (through the `account` contract's `CloudAccount`), its discovery
//!   source `account.digitalocean` and the account item kinds. One token serves both.
//!
//! Every answer is read with a size cap ([`ever_one_outbound::json_capped`]).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

pub mod inventory;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_account_api::cloud::CloudAccount;
use ever_one_account_api::{
    AccountProviders, AccountScans, AccountSource, ConnectMethod, Field, Method,
};
use ever_one_cloud_api::inventory::CloudInventory;
use ever_one_cloud_api::{
    CloudProvider, CloudServer, Clouds, Credentials, Region, ServerRequest, Size,
};
use ever_one_core::OneError;
use ever_one_discovery_api::{ItemKinds, Sources};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("cloud-digitalocean"),
    name: "DigitalOcean",
    version: "0.1.0",
    description: "DigitalOcean droplets for managed servers and connected clouds.",
    capabilities: &[Capability::HttpOutbound, Capability::SecretsRead],
    permissions: &[],
    outbound_hosts: &["api.digitalocean.com"],
    env: &["DIGITALOCEAN_TOKEN"],
    storage: &[],
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// The environment variable holding the installation's own token (managed servers).
    token_env: String,
    /// The API base (a test double in tests).
    api_base: String,
    /// The image droplets boot.
    image: String,
    /// Register even without a platform token (connected clouds only).
    enabled: bool,
    /// Objects per page when an account is listed (1 to 200).
    per_page: u32,
    /// Also inventory snapshots of droplets and volumes on connected accounts.
    snapshot_inventory: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            token_env: "DIGITALOCEAN_TOKEN".into(),
            api_base: "https://api.digitalocean.com".into(),
            image: "ubuntu-24-04-x64".into(),
            enabled: true,
            per_page: 100,
            snapshot_inventory: false,
        }
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    let s: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if !(1..=200).contains(&s.per_page) {
        return Err(PluginError::config(MANIFEST.id, "per_page is 1 to 200"));
    }
    Ok(s)
}

/// The account provider's id.
pub const ACCOUNT_PROVIDER: &str = "digitalocean";

/// How a person connects a DigitalOcean account.
const TOKEN_FIELDS: &[Field] = &[Field {
    name: "token",
    label: "API token",
    secret: true,
    multiline: false,
    help: "A personal access token from the API page of the control panel.",
}];

/// The account provider over `cloud` (a [`DigitalOcean`]): `digitalocean`, source
/// `account.digitalocean`, connected with a token. `None` when `cloud` lists nothing.
#[must_use]
pub fn account_provider(cloud: Arc<dyn CloudProvider>) -> Option<CloudAccount> {
    let snapshots = cloud
        .inventory()?
        .kinds()
        .contains(&ever_one_account_api::kinds::SNAPSHOT);
    CloudAccount::new(
        cloud,
        ACCOUNT_PROVIDER,
        "account.digitalocean",
        "DigitalOcean",
        connect_methods(snapshots),
    )
}

/// The account's connect methods.
fn connect_methods(snapshots: bool) -> Vec<ConnectMethod> {
    vec![ConnectMethod {
        method: Method::Token,
        fields: TOKEN_FIELDS,
        scopes: if snapshots {
            "Grant read access to the account and resources to discover. Include snapshot:read for droplet and volume snapshots. Only server creation requires write access."
        } else {
            "Read scope is enough: One only lists and reads droplets, volumes, reserved IPs, \
                 firewalls, load balancers, managed databases, Kubernetes clusters and domains. \
                 A token with write scope also lets compute create servers in this account."
        },
    }]
}

/// The platform's server catalogue on DigitalOcean slugs (monthly prices are DigitalOcean's).
#[must_use]
pub fn catalogue() -> Vec<Size> {
    [
        ("micro", "Micro", 250, 512, 400, "s-1vcpu-512mb-10gb"),
        ("small", "Small", 1000, 1024, 600, "s-1vcpu-1gb"),
        ("medium", "Medium", 1000, 2048, 1200, "s-1vcpu-2gb"),
        ("large", "Large", 2000, 4096, 2400, "s-2vcpu-4gb"),
        ("xl", "XL", 4000, 8192, 4800, "s-4vcpu-8gb"),
        ("xxl", "XXL", 8000, 16384, 9600, "s-8vcpu-16gb"),
    ]
    .into_iter()
    .map(
        |(key, name, millicpu, memory_mib, monthly_minor, slug)| Size {
            key: key.into(),
            name: name.into(),
            millicpu,
            memory_mib,
            monthly_minor,
            slug: slug.into(),
        },
    )
    .collect()
}

fn regions() -> Vec<Region> {
    [
        ("nyc3", "New York"),
        ("sfo3", "San Francisco"),
        ("tor1", "Toronto"),
        ("ams3", "Amsterdam"),
        ("fra1", "Frankfurt"),
        ("lon1", "London"),
        ("sgp1", "Singapore"),
        ("blr1", "Bangalore"),
        ("syd1", "Sydney"),
    ]
    .into_iter()
    .map(|(key, name)| Region {
        key: key.into(),
        name: name.into(),
    })
    .collect()
}

fn upstream(message: impl Into<String>) -> OneError {
    OneError::Upstream {
        service: "digitalocean".into(),
        message: message.into(),
    }
}

/// The provider.
pub struct DigitalOcean {
    http: reqwest::Client,
    base: String,
    image: String,
    platform: Option<String>,
    per_page: u32,
    snapshot_inventory: bool,
}

impl DigitalOcean {
    /// A provider calling `api_base` (the manifest's host, or a test double) through the
    /// plugin's outbound client, listing `per_page` objects a page, with the installation's own
    /// `platform` token if it has one.
    ///
    /// # Errors
    /// The HTTP client cannot be built.
    pub fn new(
        api_base: &str,
        image: &str,
        per_page: u32,
        platform: Option<String>,
    ) -> Result<Self, String> {
        // R14: only the hosts the manifest declares, and the configured endpoint.
        let http = ever_one_outbound::builder(&MANIFEST, [api_base])
            // API requests carrying a bearer token only go to the requested endpoint.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            base: api_base.trim_end_matches('/').to_owned(),
            image: image.to_owned(),
            platform,
            per_page: per_page.clamp(1, 200),
            snapshot_inventory: false,
        })
    }

    /// Opt in to read-only snapshot metadata for connected accounts.
    #[must_use]
    pub fn with_snapshot_inventory(mut self, enabled: bool) -> Self {
        self.snapshot_inventory = enabled;
        self
    }

    fn token<'a>(&'a self, credentials: &'a Credentials) -> Result<&'a str, OneError> {
        match credentials {
            Credentials::Platform => self.platform.as_deref().ok_or_else(|| {
                OneError::NotConfigured("this installation has no DigitalOcean account".into())
            }),
            Credentials::Token(t) => Ok(t),
        }
    }

    async fn call(
        &self,
        credentials: &Credentials,
        request: reqwest::RequestBuilder,
    ) -> Result<(u16, Value), OneError> {
        let response = request
            .bearer_auth(self.token(credentials)?)
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        let body = match ever_one_outbound::json_capped::<Value>(
            response,
            ever_one_outbound::DEFAULT_BODY_CAP,
        )
        .await
        {
            Ok(body) => body,
            Err(ever_one_outbound::BodyError::TooLarge { cap }) => {
                return Err(upstream(format!("an answer larger than {cap} bytes")));
            }
            Err(_) => Value::Null,
        };
        Ok((status, body))
    }
}

fn message(body: &Value) -> String {
    body.get("message")
        .and_then(Value::as_str)
        .unwrap_or("request failed")
        .to_owned()
}

fn server_of(droplet: &Value) -> CloudServer {
    let ipv4 = droplet
        .get("networks")
        .and_then(|n| n.get("v4"))
        .and_then(Value::as_array)
        .and_then(|v4| {
            v4.iter()
                .find(|a| a.get("type").and_then(Value::as_str) == Some("public"))
                .and_then(|a| a.get("ip_address").and_then(Value::as_str))
        })
        .map(str::to_owned);
    CloudServer {
        id: droplet
            .get("id")
            .map(|v| v.as_i64().map_or_else(|| v.to_string(), |i| i.to_string()))
            .unwrap_or_default(),
        status: droplet
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("new")
            .to_owned(),
        ipv4,
    }
}

#[async_trait]
impl CloudProvider for DigitalOcean {
    fn id(&self) -> &'static str {
        "digitalocean"
    }

    fn name(&self) -> &'static str {
        "DigitalOcean"
    }

    fn has_platform_account(&self) -> bool {
        self.platform.is_some()
    }

    fn sizes(&self) -> Vec<Size> {
        catalogue()
    }

    fn regions(&self) -> Vec<Region> {
        regions()
    }

    async fn verify(&self, credentials: &Credentials) -> Result<(), OneError> {
        let (status, body) = self
            .call(
                credentials,
                self.http.get(format!("{}/v2/account", self.base)),
            )
            .await?;
        match status {
            200 => Ok(()),
            401 | 403 => Err(OneError::invalid("DigitalOcean refused this token")),
            _ => Err(upstream(format!("{status}: {}", message(&body)))),
        }
    }

    async fn create(
        &self,
        credentials: &Credentials,
        request: &ServerRequest,
    ) -> Result<CloudServer, OneError> {
        let size = catalogue()
            .into_iter()
            .find(|s| s.key == request.size)
            .ok_or_else(|| OneError::invalid(format!("unknown size `{}`", request.size)))?;
        if !regions().iter().any(|r| r.key == request.region) {
            return Err(OneError::invalid(format!(
                "unknown region `{}`",
                request.region
            )));
        }
        let (status, body) = self
            .call(
                credentials,
                self.http
                    .post(format!("{}/v2/droplets", self.base))
                    .json(&json!({
                        "name": request.name,
                        "region": request.region,
                        "size": size.slug,
                        "image": self.image,
                        "user_data": request.user_data,
                        "tags": request.tags,
                        "monitoring": true,
                    })),
            )
            .await?;
        match status {
            200..=202 => body
                .get("droplet")
                .map(server_of)
                .ok_or_else(|| upstream("a droplet response without a droplet")),
            401 | 403 => Err(OneError::invalid("DigitalOcean refused this token")),
            422 => Err(OneError::invalid(format!(
                "DigitalOcean: {}",
                message(&body)
            ))),
            _ => Err(upstream(format!("{status}: {}", message(&body)))),
        }
    }

    async fn get(
        &self,
        credentials: &Credentials,
        id: &str,
    ) -> Result<Option<CloudServer>, OneError> {
        let (status, body) = self
            .call(
                credentials,
                self.http.get(format!("{}/v2/droplets/{id}", self.base)),
            )
            .await?;
        match status {
            200 => Ok(body.get("droplet").map(server_of)),
            404 => Ok(None),
            _ => Err(upstream(format!("{status}: {}", message(&body)))),
        }
    }

    async fn delete(&self, credentials: &Credentials, id: &str) -> Result<(), OneError> {
        let (status, body) = self
            .call(
                credentials,
                self.http.delete(format!("{}/v2/droplets/{id}", self.base)),
            )
            .await?;
        match status {
            200..=204 | 404 => Ok(()),
            _ => Err(upstream(format!("{status}: {}", message(&body)))),
        }
    }

    fn inventory(&self) -> Option<&dyn CloudInventory> {
        Some(self)
    }
}

/// The plugin.
#[derive(Default)]
pub struct DigitalOceanPlugin;

impl DigitalOceanPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for DigitalOceanPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s = settings(cx.config())?;
        if !s.enabled {
            return Ok(());
        }
        let provider: Arc<dyn CloudProvider> = Arc::new(
            DigitalOcean::new(
                &s.api_base,
                &s.image,
                s.per_page,
                ever_one_plugin_api::env::operator_named(&crate::MANIFEST, &s.token_env)
                    .ok()
                    .filter(|t| !t.trim().is_empty()),
            )
            .map_err(|e| PluginError::init(MANIFEST.id, e))?
            .with_snapshot_inventory(s.snapshot_inventory),
        );
        let r = cx.resources();
        if let Some(clouds) = r.get::<Clouds>() {
            clouds.register(provider.clone());
        }
        // Connected accounts (spec 081): the same provider, read-only, as an account provider,
        // its discovery source and the kinds it reports.
        if let (Some(accounts), Some(scans), Some(sources), Some(kinds)) = (
            r.get::<AccountProviders>(),
            r.get::<AccountScans>(),
            r.get::<Sources>(),
            r.get::<ItemKinds>(),
        ) && let Some(account) = account_provider(provider)
        {
            let account = Arc::new(account);
            accounts
                .register(account.clone())
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
            sources.register(Arc::new(AccountSource::new(account.as_ref(), scans)));
            ever_one_account_api::kinds::register(&kinds);
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn the_catalogue_is_labs_on_digitalocean() {
        let sizes = super::catalogue();
        assert_eq!(sizes.len(), 6);
        let small = sizes.iter().find(|s| s.key == "small").unwrap();
        assert_eq!(
            (small.monthly_minor, small.slug.as_str()),
            (600, "s-1vcpu-1gb")
        );
    }

    #[test]
    fn droplets_read_their_public_address() {
        let d = json!({ "id": 3_164_444, "status": "active", "networks": { "v4": [
            { "ip_address": "10.0.0.2", "type": "private" },
            { "ip_address": "104.131.186.241", "type": "public" } ] } });
        let s = super::server_of(&d);
        assert_eq!(s.id, "3164444");
        assert_eq!(s.ipv4.as_deref(), Some("104.131.186.241"));
        assert_eq!(s.status, "active");
    }
}
