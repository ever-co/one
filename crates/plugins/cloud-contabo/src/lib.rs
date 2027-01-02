//! Read-only Contabo accounts. Snapshot inventory is a separate opt-in.
//! The caller supplies a temporary access token and the expected tenant and customer.

mod snapshots;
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
    ConnectMethod, Credential, Described, Family, Field, ListPage, Method, ProviderObject,
    RateBudget, SecretValue, Verified, kinds,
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
    id: PluginId::new("cloud-contabo"),
    name: "Contabo",
    version: "0.1.0",
    description: "Discover existing Contabo instances for one tenant and customer.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["api.contabo.com"],
    env: &[],
    storage: &[],
};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    enabled: bool,
    snapshot_inventory: bool,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value::<Settings>(config.clone())
        .map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// Inventory plugin for one Contabo account per connection.
pub struct ContaboPlugin;

#[async_trait]
impl Plugin for ContaboPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let config = settings(cx.config())?;
        if !config.enabled {
            return Ok(());
        }
        let r = cx.resources();
        if let (Some(accounts), Some(scans), Some(sources), Some(items)) = (
            r.get::<AccountProviders>(),
            r.get::<AccountScans>(),
            r.get::<Sources>(),
            r.get::<ItemKinds>(),
        ) {
            let provider = Arc::new(Contabo::new(
                "https://api.contabo.com",
                config.snapshot_inventory,
            )?);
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

const INSTANCES: &str = "/v1/compute/instances";
const PAGE_SIZE: u32 = 100;
const FIELDS: &[Field] = &[
    Field {
        name: "tenant_id",
        label: "Tenant ID",
        secret: false,
        multiline: false,
        help: "Use tenantId from a Contabo instance record.",
    },
    Field {
        name: "customer_id",
        label: "Customer ID",
        secret: false,
        multiline: false,
        help: "Use customerId from the same instance record.",
    },
    Field {
        name: "token",
        label: "Temporary OAuth access token",
        secret: true,
        multiline: false,
        help: "Enter the access token alone. Reconnect with a new token when it expires.",
    },
];

struct Scope<'a> {
    tenant: &'a str,
    customer: &'a str,
    token: &'a str,
}

fn scope(credential: &Credential) -> Result<Scope<'_>, AccountError> {
    let field = |key| {
        credential
            .get(key)
            .map(SecretValue::expose)
            .unwrap_or_default()
    };
    let tenant = field("tenant_id");
    let customer = field("customer_id");
    for id in [tenant, customer] {
        if !(1..=64).contains(&id.len())
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !id.bytes().any(|b| b.is_ascii_alphanumeric())
        {
            return Err(AccountError::Invalid(
                "invalid Contabo tenant or customer ID".into(),
            ));
        }
    }
    // Match both selectors to the verified connection before sending a bearer.
    if credential
        .external_id()
        .is_some_and(|expected| expected.split_once(':') != Some((tenant, customer)))
    {
        return Err(AccountError::Unauthorized(
            "the credential selects a different Contabo account".into(),
        ));
    }
    let token = field("token");
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(AccountError::Invalid(
            "expected the OAuth access token alone".into(),
        ));
    }
    Ok(Scope {
        tenant,
        customer,
        token,
    })
}

// Contabo requires a fresh UUID v4 for each request, including retries.
fn request_id() -> String {
    let mut bytes = rand::random::<[u8; 16]>();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = hex::encode(bytes);
    for position in [20, 16, 12, 8] {
        id.insert(position, '-');
    }
    id
}

struct Contabo {
    http: reqwest::Client,
    base: String,
    snapshot_inventory: bool,
}

impl Contabo {
    // The operator cannot override the API host. Tests substitute their loopback server.
    fn new(base: &str, snapshot_inventory: bool) -> PluginResult<Self> {
        let http = ever_one_outbound::builder(&MANIFEST, [base])
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        Ok(Self {
            http,
            base: base.into(),
            snapshot_inventory,
        })
    }

    async fn read<T: serde::de::DeserializeOwned>(
        &self,
        cx: &AccountCx<'_>,
        selected: &Scope<'_>,
        kind: &str,
        suffix: &str,
    ) -> Result<Envelope<T>, AccountError> {
        let timeout = cx.remaining().min(Duration::from_secs(15));
        if timeout.is_zero() {
            return Err(AccountError::Transient(
                "the request deadline passed".into(),
            ));
        }
        let response = self
            .http
            .get(format!("{}{INSTANCES}{suffix}", self.base))
            .bearer_auth(selected.token)
            .header("x-request-id", request_id())
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| AccountError::Transient("Contabo did not answer".into()))?;
        match response.status().as_u16() {
            200 => {
                if response
                    .headers()
                    .contains_key(reqwest::header::CONTENT_RANGE)
                {
                    return Err(AccountError::Invalid("incomplete Contabo response".into()));
                }
                ever_one_outbound::json_capped(response, ever_one_outbound::DEFAULT_BODY_CAP)
                    .await
                    .map_err(|error| match error {
                        ever_one_outbound::BodyError::Read(_) => {
                            AccountError::Transient("incomplete Contabo response".into())
                        }
                        _ => {
                            AccountError::Invalid("malformed or oversized Contabo response".into())
                        }
                    })
            }
            401 => Err(AccountError::Unauthorized(
                "Contabo refused the token. Reconnect with a current access token.".into(),
            )),
            403 => Err(AccountError::Forbidden { kind: kind.into() }),
            404 => Err(AccountError::NotFound),
            429 => Err(AccountError::RateLimited {
                retry_after: response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()?.trim().parse::<u32>().ok())
                    .map(|seconds| Duration::from_secs(seconds.into())),
            }),
            408 | 500..=599 => Err(AccountError::Transient("Contabo is unavailable".into())),
            _ => Err(AccountError::Invalid(
                "Contabo refused the inventory request".into(),
            )),
        }
    }

    async fn instances(
        &self,
        cx: &AccountCx<'_>,
        selected: &Scope<'_>,
        page: u32,
        kind: &str,
    ) -> Result<Envelope<Instance>, AccountError> {
        // Only validated identifiers and locally generated page numbers. Never follow _links.
        let suffix = format!(
            "?tenantId={}&customerId={}&page={page}&size={PAGE_SIZE}",
            selected.tenant, selected.customer
        );
        let body = self.read(cx, selected, kind, &suffix).await?;
        body.check_identity(selected)?;
        Ok(body)
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: Vec<T>,
    #[serde(rename = "_pagination")]
    pagination: Option<Pagination>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pagination {
    page: u32,
    size: u32,
    total_pages: u32,
    total_elements: u32,
}

fn invalid_page() -> AccountError {
    AccountError::Invalid("inconsistent Contabo pagination".into())
}

impl<T> Envelope<T> {
    fn check_page(&self, requested: u32, total: Option<u32>) -> Result<&Pagination, AccountError> {
        let meta = self.pagination.as_ref().ok_or_else(invalid_page)?;
        if meta.size != PAGE_SIZE
            || requested == 0
            || meta.page != requested
            || (meta.total_pages != meta.total_elements.div_ceil(PAGE_SIZE)
                && !(meta.total_elements == 0 && meta.total_pages == 1))
            || meta.page > meta.total_pages.max(1)
            || total.is_some_and(|count| count != meta.total_elements)
        {
            return Err(invalid_page());
        }
        let expected = (meta.total_elements - (meta.page - 1) * PAGE_SIZE).min(PAGE_SIZE);
        if self.data.len() != expected as usize {
            return Err(invalid_page());
        }
        Ok(meta)
    }
}

impl Envelope<Instance> {
    // Empty data carries no account identity. Never complete an inventory scan or
    // bind a new connection using only the identifiers supplied by the caller.
    fn check_identity(&self, selected: &Scope<'_>) -> Result<(), AccountError> {
        if self.data.is_empty() {
            return Err(AccountError::Invalid(
                "no visible instance confirms the Contabo tenant and customer".into(),
            ));
        }
        let mut ids = BTreeSet::new();
        for row in &self.data {
            if row.tenant_id != selected.tenant || row.customer_id != selected.customer {
                return Err(AccountError::Invalid(
                    "Contabo returned a different tenant or customer".into(),
                ));
            }
            if !ids.insert(row.id) {
                return Err(AccountError::Invalid("duplicate Contabo instance".into()));
            }
        }
        Ok(())
    }

    fn listing(self, requested: u32, total: Option<u32>) -> Result<ListPage, AccountError> {
        let meta = self.check_page(requested, total)?;
        let next = (meta.page < meta.total_pages)
            .then(|| format!("{}:{}", meta.page + 1, meta.total_elements));
        Ok(ListPage {
            objects: self
                .data
                .into_iter()
                .map(Instance::object)
                .collect::<Result<_, _>>()?,
            next,
            calls: 1,
        })
    }
}

// Explicit input shape. Drop account links, access data and host internals on decode.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Instance {
    tenant_id: String,
    customer_id: String,
    #[serde(rename = "instanceId")]
    id: NonZeroU64,
    name: String,
    display_name: Option<String>,
    status: String,
    region: Option<String>,
    data_center: Option<String>,
    product_id: Option<String>,
    image_id: Option<String>,
    created_date: Option<String>,
    cpu_cores: Option<u32>,
    ram_mb: Option<Value>,
    ip_config: Option<Addresses>,
}

#[derive(Deserialize)]
struct Addresses {
    v4: Option<Address>,
    v6: Option<Address>,
}

#[derive(Deserialize)]
struct Address {
    ip: String,
}

impl Instance {
    fn object(self) -> Result<ProviderObject, AccountError> {
        let name = self
            .display_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(self.name);
        if name.trim().is_empty() || self.status.is_empty() {
            return Err(AccountError::Invalid("incomplete Contabo instance".into()));
        }
        let mut object = ProviderObject::new(kinds::SERVER, &self.id.to_string(), &name)
            .fact("region", self.region)
            .fact("zone", self.data_center)
            .fact("size", self.product_id)
            .fact("image", self.image_id)
            .fact("created_at", self.created_date)
            .fact("vcpus", self.cpu_cores);
        object.state = match self.status.as_str() {
            "running" => State::Running,
            "stopped" => State::Stopped,
            "error" => State::Failed,
            _ => State::Unknown,
        };
        object = object.fact("status", self.status);
        if let Some(memory) = self.ram_mb
            && let Some(mib) = memory.as_u64().or_else(|| memory.as_str()?.parse().ok())
        {
            object = object.fact("memory_mib", mib);
        }
        if let Some(addresses) = self.ip_config {
            if let Some(v4) = addresses.v4
                && let Ok(ip) = v4.ip.parse::<Ipv4Addr>()
            {
                if ip.is_private() {
                    object = object.fact("private_ipv4", ip.to_string());
                } else if !is_reserved(ip.into()) {
                    object = object.fact("ipv4", ip.to_string());
                }
            }
            if let Some(v6) = addresses.v6
                && let Ok(ip) = v6.ip.parse::<Ipv6Addr>()
                && !is_reserved(ip.into())
                && ip.to_ipv4_mapped().is_none()
            {
                object = object.fact("ipv6", ip.to_string());
            }
        }
        Ok(object)
    }
}

#[async_trait]
impl AccountProvider for Contabo {
    fn id(&self) -> &'static str {
        "contabo"
    }
    fn source_kind(&self) -> &'static str {
        "account.contabo"
    }
    fn title(&self) -> &'static str {
        MANIFEST.name
    }
    fn family(&self) -> Family {
        Family::Cloud
    }
    fn connect_methods(&self) -> Vec<ConnectMethod> {
        vec![ConnectMethod {
            method: Method::Token,
            fields: FIELDS,
            scopes: if self.snapshot_inventory {
                "Read access to at least one instance and its snapshots for this tenant and customer."
            } else {
                "Read access to at least one instance for this tenant and customer."
            },
        }]
    }
    fn capabilities(&self) -> Vec<&'static str> {
        if self.snapshot_inventory {
            vec![kinds::SERVER, kinds::SNAPSHOT]
        } else {
            vec![kinds::SERVER]
        }
    }
    fn inventory_read_cost(&self, kind: &str, page: Option<&str>) -> u32 {
        1 + u32::from(self.snapshot_inventory && kind == kinds::SNAPSHOT && page.is_none())
    }
    fn rate_budget(&self) -> RateBudget {
        // Local ceiling in addition to the provider's backoff.
        RateBudget {
            per_hour: 3600,
            burst: 60,
        }
    }

    async fn verify(&self, cx: &AccountCx<'_>) -> Result<Verified, AccountError> {
        let selected = scope(cx.credential)?;
        self.instances(cx, &selected, 1, kinds::SERVER)
            .await?
            .listing(1, None)?;
        Ok(Verified {
            external_id: format!("{}:{}", selected.tenant, selected.customer),
            external_name: "Contabo account".into(),
            notes: vec!["Reconnect when the temporary access token expires.".into()],
            ..Verified::default()
        })
    }

    async fn list(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        page: Option<&str>,
    ) -> Result<ListPage, AccountError> {
        if kind == kinds::SNAPSHOT && self.snapshot_inventory {
            let first = self.snapshots(cx, page).await?;
            if page.is_some() {
                return Ok(first);
            }
            // A successful instance listing alone cannot prove snapshot permission.
            // Include the first child page in the connect probe and the first scan page.
            let cursor = first.next.as_deref().ok_or_else(invalid_page)?;
            let mut children = self.snapshots(cx, Some(cursor)).await?;
            children.calls += first.calls;
            return Ok(children);
        }
        if kind != kinds::SERVER {
            return Err(AccountError::Unsupported(
                "unavailable Contabo inventory kind".into(),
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
        let selected = scope(cx.credential)?;
        self.instances(cx, &selected, page, kinds::SERVER)
            .await?
            .listing(page, total)
    }

    async fn describe(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        native_id: &str,
        values: bool,
    ) -> Result<Described, AccountError> {
        if kind == kinds::SNAPSHOT && self.snapshot_inventory && !values {
            return self.snapshot(cx, native_id).await;
        }
        if kind != kinds::SERVER || values {
            return Err(AccountError::Unsupported(
                "unavailable Contabo metadata".into(),
            ));
        }
        let invalid = || AccountError::Invalid("invalid Contabo instance ID".into());
        let id = native_id.parse::<NonZeroU64>().map_err(|_| invalid())?;
        if id.to_string() != native_id {
            return Err(invalid());
        }
        let selected = scope(cx.credential)?;
        let mut body = self.read(cx, &selected, kind, &format!("/{id}")).await?;
        body.check_identity(&selected)?;
        if body.data.len() != 1 {
            return Err(invalid());
        }
        let row = body.data.pop().ok_or_else(invalid)?;
        if row.id != id {
            return Err(invalid());
        }
        let object = row.object()?;
        Ok(Described {
            details: serde_json::to_value(&object.facts).map_err(|_| invalid())?,
            object,
            values: None,
        })
    }
}
