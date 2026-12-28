//! Read-only Linode accounts (spec 081). Existing guests can be adopted through
//! `accounts`. No provider mutations, installation token or provisioning registration.

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_account_api::{
    AccountCx, AccountError, AccountProvider, AccountProviders, AccountScans, AccountSource,
    ConnectMethod, Described, Family, Field, ListPage, Method, ProviderObject, RateBudget,
    Verified, kinds,
};
use ever_one_discovery_api::{ItemKinds, Sources, State};
use ever_one_outbound::public::is_reserved;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::Value;

static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("cloud-linode"),
    name: "Linode",
    version: "0.1.0",
    description: "Discover existing Linode instances in a connected account.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["api.linode.com"],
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

/// Linode inventory, enabled with `{"cloud-linode":{"enabled":true}}`.
pub struct LinodePlugin;

#[async_trait]
impl Plugin for LinodePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        enabled(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        if !enabled(cx.config())? {
            return Ok(());
        }
        let r = cx.resources();
        if let (Some(accounts), Some(scans), Some(sources), Some(items)) = (
            r.get::<AccountProviders>(),
            r.get::<AccountScans>(),
            r.get::<Sources>(),
            r.get::<ItemKinds>(),
        ) {
            let provider = Arc::new(Linode::new("https://api.linode.com")?);
            accounts
                .register(provider.clone())
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
            sources.register(Arc::new(AccountSource::new(provider.as_ref(), scans)));
            kinds::register(&items);
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

const INSTANCES: &str = "/v4/linode/instances";
const PAGE_SIZE: u32 = 100;

struct Linode {
    http: reqwest::Client,
    base: String,
}

impl Linode {
    // The host is fixed by the plugin. Only unit tests substitute a loopback stand-in.
    fn new(base: &str) -> PluginResult<Self> {
        let http = ever_one_outbound::builder(&MANIFEST, [base])
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        Ok(Self {
            http,
            base: base.to_owned(),
        })
    }

    async fn read(
        &self,
        cx: &AccountCx<'_>,
        suffix: &str,
    ) -> Result<reqwest::Response, AccountError> {
        let token = cx
            .credential
            .get("token")
            .filter(|t| !t.expose().trim().is_empty())
            .ok_or_else(|| AccountError::Invalid("missing Linode token".into()))?;
        let timeout = cx.remaining().min(Duration::from_secs(15));
        if timeout.is_zero() {
            return Err(AccountError::Transient(
                "the request deadline passed".into(),
            ));
        }
        let response = self
            .http
            .get(format!("{}{INSTANCES}{suffix}", self.base))
            .bearer_auth(token.expose())
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| AccountError::Transient("Linode did not answer".into()))?;
        // Never echo an error body. It can contain private account data or credentials.
        Err(match response.status().as_u16() {
            200 => return Ok(response),
            401 => AccountError::Unauthorized("Linode refused the token".into()),
            403 => AccountError::Forbidden {
                kind: kinds::SERVER.into(),
            },
            404 => AccountError::NotFound,
            429 => AccountError::RateLimited {
                retry_after: response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()?.trim().parse::<u32>().ok())
                    .map(|seconds| Duration::from_secs(seconds.into())),
            },
            408 | 500..=599 => AccountError::Transient("Linode is unavailable".into()),
            _ => AccountError::Invalid("Linode refused the inventory request".into()),
        })
    }
}

async fn decode<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, AccountError> {
    ever_one_outbound::json_capped(response, ever_one_outbound::DEFAULT_BODY_CAP)
        .await
        .map_err(|error| match error {
            ever_one_outbound::BodyError::Read(_) => {
                AccountError::Transient("incomplete Linode response".into())
            }
            _ => AccountError::Invalid("malformed or oversized Linode response".into()),
        })
}

// Linode returns the account UUID on authenticated requests. Unlike a token, this
// remains stable across rotations. No access to account contact or billing data is needed.
fn account_id(response: &reqwest::Response) -> Result<String, AccountError> {
    let identity = response
        .headers()
        .get("x-customer-uuid")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let segments: Vec<_> = identity.split('-').map(str::len).collect();
    let compact = identity.replace('-', "");
    if !matches!(segments.as_slice(), [8, 4, 4, 16] | [8, 4, 4, 4, 12] | [32])
        || !compact.bytes().all(|b| b.is_ascii_hexdigit())
        || compact.bytes().all(|b| b == b'0')
    {
        return Err(AccountError::Invalid(
            "Linode did not identify the account".into(),
        ));
    }
    Ok(compact.to_ascii_lowercase())
}

#[derive(Deserialize)]
struct Instances {
    page: u32,
    pages: u32,
    results: u32,
    data: Vec<Instance>,
}

#[derive(Deserialize)]
struct Instance {
    id: NonZeroU64,
    label: String,
    status: String,
    region: String,
    #[serde(rename = "type")]
    plan: Option<String>,
    image: Option<String>,
    created: Option<String>,
    specs: Option<Specs>,
    #[serde(default)]
    ipv4: Vec<Ipv4Addr>,
    ipv6: Option<String>,
}

#[derive(Deserialize)]
struct Specs {
    memory: u32,
    vcpus: u32,
}

impl Instance {
    fn object(self) -> Result<ProviderObject, AccountError> {
        if self.label.trim().is_empty() || self.status.is_empty() || self.region.is_empty() {
            return Err(AccountError::Invalid("incomplete Linode instance".into()));
        }
        let mut object = ProviderObject::new(kinds::SERVER, &self.id.to_string(), &self.label)
            .fact("region", self.region)
            .fact("size", self.plan)
            .fact("image", self.image)
            .fact("created_at", self.created);
        object.state = match self.status.as_str() {
            "running" => State::Running,
            "offline" | "stopped" => State::Stopped,
            _ => State::Unknown,
        };
        object = object.fact("status", self.status);
        if let Some(specs) = self.specs {
            object = object
                .fact("memory_mib", specs.memory)
                .fact("vcpus", specs.vcpus);
        }
        // Adoption uses the public facts as SSH defaults. A subnet is not a host.
        if let Some(ip) = self.ipv4.iter().find(|ip| !is_reserved((**ip).into())) {
            object = object.fact("ipv4", ip.to_string());
        }
        if let Some(ip) = self.ipv4.iter().find(|ip| ip.is_private()) {
            object = object.fact("private_ipv4", ip.to_string());
        }
        if let Some(raw) = self.ipv6
            && let Ok(ip) = raw.strip_suffix("/128").unwrap_or(&raw).parse::<Ipv6Addr>()
            && !is_reserved(ip.into())
            && ip.to_ipv4_mapped().is_none()
        {
            object = object.fact("ipv6", ip.to_string());
        }
        Ok(object)
    }
}

fn invalid_page() -> AccountError {
    AccountError::Invalid("inconsistent Linode pagination".into())
}

impl Instances {
    // Carry the result count into the next page. Incomplete listings must not mark
    // earlier discoveries gone when machines appear or disappear during a scan.
    fn listing(self, requested: u32, total: Option<u32>) -> Result<ListPage, AccountError> {
        let expected_pages = self.results.div_ceil(PAGE_SIZE);
        if requested == 0
            || self.page != requested
            || self.page > expected_pages.max(1)
            || (self.pages != expected_pages && !(self.results == 0 && self.pages == 1))
            || total.is_some_and(|count| count != self.results)
        {
            return Err(invalid_page());
        }
        let expected_rows = (self.results - (self.page - 1) * PAGE_SIZE).min(PAGE_SIZE);
        let mut ids = BTreeSet::new();
        if self.data.len() != expected_rows as usize
            || self.data.iter().any(|row| !ids.insert(row.id))
        {
            return Err(invalid_page());
        }
        Ok(ListPage {
            objects: self
                .data
                .into_iter()
                .map(Instance::object)
                .collect::<Result<_, _>>()?,
            next: (self.page < self.pages).then(|| format!("{}:{}", self.page + 1, self.results)),
            calls: 1,
        })
    }
}

#[async_trait]
impl AccountProvider for Linode {
    fn id(&self) -> &'static str {
        "linode"
    }
    fn source_kind(&self) -> &'static str {
        "account.linode"
    }
    fn title(&self) -> &'static str {
        "Linode"
    }
    fn family(&self) -> Family {
        Family::Cloud
    }

    fn connect_methods(&self) -> Vec<ConnectMethod> {
        vec![ConnectMethod {
            method: Method::Token,
            fields: &[Field {
                name: "token",
                label: "Personal access token",
                secret: true,
                multiline: false,
                help: "Create a token with read-only access to Linodes.",
            }],
            scopes: "Use linodes:read_only to list and inspect existing instances.",
        }]
    }

    fn capabilities(&self) -> Vec<&'static str> {
        vec![kinds::SERVER]
    }

    fn rate_budget(&self) -> RateBudget {
        // Paginated GETs allow 200 per minute. Respect Retry-After across clients.
        RateBudget {
            per_hour: 12_000,
            burst: 200,
        }
    }

    async fn verify(&self, cx: &AccountCx<'_>) -> Result<Verified, AccountError> {
        let response = self.read(cx, "?page=1&page_size=100").await?;
        Ok(Verified {
            external_id: account_id(&response)?,
            external_name: "Linode account".into(),
            ..Verified::default()
        })
    }

    async fn list(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        page: Option<&str>,
    ) -> Result<ListPage, AccountError> {
        if kind != kinds::SERVER {
            return Err(AccountError::Unsupported(
                "Linode lists servers only".into(),
            ));
        }
        let (page, total) = if let Some(cursor) = page {
            let (page, total) = cursor.split_once(':').ok_or_else(invalid_page)?;
            let page = page.parse::<u32>().map_err(|_| invalid_page())?;
            let total = total.parse::<u32>().map_err(|_| invalid_page())?;
            if page < 2 || page > total.div_ceil(PAGE_SIZE) {
                return Err(invalid_page());
            }
            (page, Some(total))
        } else {
            (1, None)
        };
        let response = self
            .read(cx, &format!("?page={page}&page_size={PAGE_SIZE}"))
            .await?;
        decode::<Instances>(response).await?.listing(page, total)
    }

    async fn describe(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        native_id: &str,
        values: bool,
    ) -> Result<Described, AccountError> {
        if kind != kinds::SERVER || values {
            return Err(AccountError::Unsupported(
                "Linode only describes server metadata".into(),
            ));
        }
        let invalid = || AccountError::Invalid("invalid Linode instance ID".into());
        let id = native_id.parse::<NonZeroU64>().map_err(|_| invalid())?;
        if id.to_string() != native_id {
            return Err(invalid());
        }
        let instance: Instance = decode(self.read(cx, &format!("/{id}")).await?).await?;
        if instance.id != id {
            return Err(invalid());
        }
        let object = instance.object()?;
        Ok(Described {
            details: serde_json::to_value(&object.facts).map_err(|_| invalid())?,
            object,
            values: None,
        })
    }
}
