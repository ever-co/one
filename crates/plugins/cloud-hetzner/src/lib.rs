//! One-shot Hetzner Cloud server inventory. A project token grants read access without
//! disclosing a stable project identity, so this plugin only registers a preview.

#[cfg(test)]
mod tests;

use std::net::Ipv4Addr;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_account_api::{
    AccountError, Credential, InventoryPreview, InventoryPreviews, ProviderObject, kinds,
};
use ever_one_discovery_api::State;
use ever_one_outbound::public::is_barred;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::{Number, Value};

static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("cloud-hetzner"),
    name: "Hetzner Cloud",
    version: "0.1.0",
    description: "Preview servers visible to a Hetzner Cloud project token.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["api.hetzner.cloud"],
    env: &[],
    storage: &[],
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    enabled: bool,
}

fn enabled(config: &Value) -> PluginResult<bool> {
    if config.is_null() {
        return Ok(false);
    }
    serde_json::from_value::<Settings>(config.clone())
        .map(|s| s.enabled)
        .map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// Opt-in, one-shot server inventory.
pub struct HetznerPlugin;

#[async_trait]
impl Plugin for HetznerPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        enabled(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        if enabled(cx.config())? {
            cx.resources()
                .require::<InventoryPreviews>(MANIFEST.id)?
                .register(Arc::new(Hetzner::new("https://api.hetzner.cloud")?))
                .map_err(|error| PluginError::init(MANIFEST.id, error))?;
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

const SERVERS: &str = "/v1/servers";
const PAGE_SIZE: usize = 50;
const MAX_PAGES: usize = 10;
const MAX_TIME: Duration = Duration::from_secs(15);
const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;

fn invalid() -> AccountError {
    AccountError::Invalid("incomplete or inconsistent Hetzner Cloud inventory".into())
}

fn too_large() -> AccountError {
    AccountError::Invalid("the inventory exceeds the preview limit of 500 servers".into())
}

fn token(credential: &Credential) -> Result<&str, AccountError> {
    let bad = || AccountError::Invalid("provide a single Hetzner Cloud read token".into());
    let token = credential.get("token").ok_or_else(bad)?.expose();
    if credential.len() != 1
        || !(1..=256).contains(&token.len())
        || !token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(bad());
    }
    Ok(token)
}

struct Hetzner {
    http: reqwest::Client,
    base: String,
}

impl Hetzner {
    // Production has a fixed host. Unit tests substitute a loopback stand-in.
    fn new(base: &str) -> PluginResult<Self> {
        let http = ever_one_outbound::builder(&MANIFEST, [base])
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        Ok(Self {
            http,
            base: base.into(),
        })
    }

    async fn page(
        &self,
        token: &str,
        page: usize,
        deadline: Instant,
    ) -> Result<Envelope, AccountError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(AccountError::Transient(
                "the inventory preview timed out".into(),
            ));
        }
        // Never follow Link. Both page numbers and sort order are local.
        let response = self
            .http
            .get(format!(
                "{}{SERVERS}?page={page}&per_page={PAGE_SIZE}&sort=id:asc",
                self.base
            ))
            .bearer_auth(token)
            .timeout(remaining)
            .send()
            .await
            .map_err(|_| AccountError::Transient("Hetzner Cloud did not answer".into()))?;
        match response.status().as_u16() {
            200 => ever_one_outbound::json_capped(response, MAX_PAGE_BYTES)
                .await
                .map_err(|error| match error {
                    ever_one_outbound::BodyError::Read(_) => {
                        AccountError::Transient("incomplete Hetzner Cloud response".into())
                    }
                    _ => invalid(),
                }),
            401 => Err(AccountError::Unauthorized(
                "Hetzner Cloud refused the token".into(),
            )),
            403 => Err(AccountError::Forbidden {
                kind: kinds::SERVER.into(),
            }),
            429 => Err(AccountError::RateLimited {
                retry_after: response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()?.trim().parse::<u32>().ok())
                    .map(|seconds| Duration::from_secs(seconds.into())),
            }),
            408 | 500..=599 => Err(AccountError::Transient(
                "Hetzner Cloud is unavailable".into(),
            )),
            _ => Err(AccountError::Invalid(
                "Hetzner Cloud refused the preview request".into(),
            )),
        }
    }
}

#[derive(Deserialize)]
struct Envelope {
    servers: Vec<Server>,
    meta: Meta,
}

#[derive(Deserialize)]
struct Meta {
    pagination: Pagination,
}

#[derive(Deserialize)]
struct Pagination {
    page: usize,
    per_page: usize,
    // These keys are required even when their values are null.
    #[serde(deserialize_with = "Option::deserialize")]
    previous_page: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    next_page: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    last_page: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    total_entries: Option<usize>,
}

#[derive(Default)]
struct Progress {
    last: Option<usize>,
    total: Option<usize>,
}

// Some responses omit totals by sending null. Honor any known bounds across later pages.
impl Progress {
    fn check(&mut self, p: &Pagination, page: usize, count: usize) -> Result<(), AccountError> {
        let more = p.next_page.is_some();
        let scanned = (page - 1) * PAGE_SIZE + count;
        if page != p.page
            || p.per_page != PAGE_SIZE
            || p.previous_page != (page > 1).then_some(page - 1)
            || p.next_page != more.then_some(page + 1)
            || count > PAGE_SIZE
            || (page > 1 && count == 0)
            || (more && count != PAGE_SIZE)
        {
            return Err(invalid());
        }
        if p.total_entries.is_some_and(|n| n > MAX_PAGES * PAGE_SIZE)
            || p.last_page.is_some_and(|n| n > MAX_PAGES)
            || (more && page == MAX_PAGES)
        {
            return Err(too_large());
        }
        self.total = self.total.or(p.total_entries);
        self.last = self
            .last
            .or(p.last_page)
            .or(self.total.map(|n| n.div_ceil(PAGE_SIZE).max(1)));
        if p.total_entries.is_some() && self.total != p.total_entries
            || p.last_page.is_some() && self.last != p.last_page
            || self.total.is_some_and(|total| {
                total < scanned
                    || (total > scanned) != more
                    || self.last != Some(total.div_ceil(PAGE_SIZE).max(1))
            })
            || self
                .last
                .is_some_and(|last| last < page || (last > page) != more)
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Server {
    id: NonZeroU64,
    name: String,
    status: String,
    location: Location,
    #[serde(rename = "server_type")]
    flavor: Flavor,
    primary_disk_size: Number,
    public_net: PublicNet,
}

#[derive(Deserialize)]
struct Location {
    name: String,
}

#[derive(Deserialize)]
struct Flavor {
    name: String,
    cores: NonZeroU64,
    memory: Number,
    architecture: String,
}

#[derive(Deserialize)]
struct PublicNet {
    ipv4: Option<PrimaryIp>,
}

#[derive(Deserialize)]
struct PrimaryIp {
    ip: String,
    blocked: bool,
}

fn label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Server {
    fn object(self, token: &str) -> Result<ProviderObject, AccountError> {
        let id = self.id.to_string();
        let name = if self.name.len() <= 253
            && self.name.split('.').all(label)
            && self.name.parse::<Ipv4Addr>().is_err()
            && !self.name.contains(token)
        {
            &self.name
        } else {
            &id
        };
        let flavor = self.flavor;
        if !label(&flavor.name)
            || !label(&self.location.name)
            || flavor.name.contains(token)
            || self.location.name.contains(token)
            || !matches!(flavor.architecture.as_str(), "arm" | "x86")
            || !flavor.memory.as_f64().is_some_and(|v| v > 0.0)
            || !self.primary_disk_size.as_f64().is_some_and(|v| v > 0.0)
        {
            return Err(invalid());
        }
        let (state, status) = match self.status.as_str() {
            "running" => (State::Running, "running"),
            "off" => (State::Stopped, "off"),
            status @ ("initializing" | "starting" | "stopping" | "deleting" | "migrating"
            | "rebuilding") => (State::Unknown, status),
            _ => (State::Unknown, "unknown"),
        };
        let mut object = ProviderObject::new(kinds::SERVER, &id, name)
            .fact("region", self.location.name)
            .fact("size", flavor.name)
            .fact("vcpus", flavor.cores.get())
            .fact("memory_gb", flavor.memory)
            .fact("disk_gb", self.primary_disk_size)
            .fact("architecture", flavor.architecture)
            .fact("status", status);
        object.state = state;
        if let Some(v4) = self.public_net.ipv4
            && !v4.blocked
            && let Ok(ip) = v4.ip.parse::<Ipv4Addr>()
            && !is_barred(ip.into(), false)
        {
            object = object.fact("ipv4", ip.to_string());
        }
        Ok(object)
    }
}

#[async_trait]
impl InventoryPreview for Hetzner {
    fn id(&self) -> &'static str {
        "hetzner"
    }
    fn title(&self) -> &'static str {
        MANIFEST.name
    }

    async fn preview(
        &self,
        credential: &Credential,
        deadline: Instant,
    ) -> Result<Vec<ProviderObject>, AccountError> {
        let token = token(credential)?;
        let deadline = deadline.min(Instant::now() + MAX_TIME);
        let mut progress = Progress::default();
        let mut objects = Vec::new();
        let mut previous = 0;
        for page in 1..=MAX_PAGES {
            let response = self.page(token, page, deadline).await?;
            let metadata = response.meta.pagination;
            progress.check(&metadata, page, response.servers.len())?;
            for server in response.servers {
                if server.id.get() <= previous {
                    return Err(invalid());
                }
                previous = server.id.get();
                objects.push(server.object(token)?);
            }
            if Instant::now() >= deadline {
                return Err(AccountError::Transient(
                    "the inventory preview timed out".into(),
                ));
            }
            if metadata.next_page.is_none() {
                return Ok(objects);
            }
        }
        Err(too_large())
    }
}
