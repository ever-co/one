//! `OVHcloud` Public Cloud project inventory. The caller supplies an already issued
//! bearer. Only three read endpoints are used, all under the same verified project.

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::net::IpAddr;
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
    id: PluginId::new("cloud-ovhcloud"),
    name: "OVHcloud Public Cloud",
    version: "0.1.0",
    description: "Discover existing instances in one OVHcloud Public Cloud project.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &[
        "api.eu.ovhcloud.com",
        "api.ca.ovhcloud.com",
        "api.us.ovhcloud.com",
    ],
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

/// Inventory plugin for one `OVHcloud` Public Cloud project per connection.
pub struct OvhcloudPlugin;

#[async_trait]
impl Plugin for OvhcloudPlugin {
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
            let provider = Arc::new(Ovhcloud::new()?);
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

const FIELDS: &[Field] = &[
    Field {
        name: "region",
        label: "Account region",
        secret: false,
        multiline: false,
        help: "Enter eu, ca or us for the API that manages your account.",
    },
    Field {
        name: "project",
        label: "Public Cloud project ID",
        secret: false,
        multiline: false,
        help: "Copy the 32-character ID from the Public Cloud project selector.",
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
    region: &'a str,
    base: &'static str,
    project: &'a str,
    token: &'a str,
}

fn scope(credential: &Credential) -> Result<Scope<'_>, AccountError> {
    let field = |key| {
        credential
            .get(key)
            .map(SecretValue::expose)
            .unwrap_or_default()
    };
    let region = field("region");
    let base = match region {
        "eu" => "https://api.eu.ovhcloud.com",
        "ca" => "https://api.ca.ovhcloud.com",
        "us" => "https://api.us.ovhcloud.com",
        _ => {
            return Err(AccountError::Invalid(
                "choose an account region of eu, ca or us".into(),
            ));
        }
    };
    let project = field("project");
    if project.len() != 32
        || !project
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || project.bytes().all(|b| b == b'0')
    {
        return Err(AccountError::Invalid(
            "expected a lowercase Public Cloud project ID".into(),
        ));
    }
    // The region selects the API host and is part of the verified project identity.
    if credential
        .external_id()
        .is_some_and(|expected| expected.split_once(':') != Some((region, project)))
    {
        return Err(AccountError::Unauthorized(
            "the credential selects a different OVHcloud project".into(),
        ));
    }
    let token = field("token");
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(AccountError::Invalid(
            "expected the OAuth access token alone".into(),
        ));
    }
    Ok(Scope {
        region,
        base,
        project,
        token,
    })
}

struct Ovhcloud {
    http: reqwest::Client,
    #[cfg(test)]
    stand_in: Option<String>,
}

impl Ovhcloud {
    fn new() -> PluginResult<Self> {
        let http = ever_one_outbound::builder(&MANIFEST, std::iter::empty::<&str>())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        Ok(Self {
            http,
            #[cfg(test)]
            stand_in: None,
        })
    }

    async fn read<T: serde::de::DeserializeOwned>(
        &self,
        cx: &AccountCx<'_>,
        selected: &Scope<'_>,
        suffix: &str,
    ) -> Result<T, AccountError> {
        let timeout = cx.remaining().min(Duration::from_secs(15));
        if timeout.is_zero() {
            return Err(AccountError::Transient(
                "the request deadline passed".into(),
            ));
        }
        let base = selected.base;
        #[cfg(test)]
        let base = self.stand_in.as_deref().unwrap_or(base);
        let url = format!("{base}/1.0/cloud/project/{}{suffix}", selected.project);
        let response = self
            .http
            .get(url)
            .bearer_auth(selected.token)
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| AccountError::Transient("OVHcloud did not answer".into()))?;
        // Never keep upstream error payloads, IAM records or rescue credentials.
        match response.status().as_u16() {
            200 => {
                // v1 returns the entire array. A partial page must not expire earlier discoveries.
                if response.headers().contains_key("x-pagination-cursor-next")
                    || response
                        .headers()
                        .contains_key(reqwest::header::CONTENT_RANGE)
                {
                    return Err(AccountError::Invalid("incomplete OVHcloud response".into()));
                }
                ever_one_outbound::json_capped(response, ever_one_outbound::DEFAULT_BODY_CAP)
                    .await
                    .map_err(|error| match error {
                        ever_one_outbound::BodyError::Read(_) => {
                            AccountError::Transient("incomplete OVHcloud response".into())
                        }
                        _ => {
                            AccountError::Invalid("malformed or oversized OVHcloud response".into())
                        }
                    })
            }
            401 => Err(AccountError::Unauthorized(
                "OVHcloud refused the token. Reconnect with a current access token.".into(),
            )),
            403 => Err(AccountError::Forbidden {
                kind: if suffix.is_empty() {
                    "project"
                } else {
                    kinds::SERVER
                }
                .into(),
            }),
            404 => Err(AccountError::NotFound),
            429 => Err(AccountError::RateLimited {
                retry_after: response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()?.trim().parse::<u32>().ok())
                    .map(|seconds| Duration::from_secs(seconds.into())),
            }),
            408 | 500..=599 => Err(AccountError::Transient("OVHcloud is unavailable".into())),
            _ => Err(AccountError::Invalid(
                "OVHcloud refused the inventory request".into(),
            )),
        }
    }
}

#[derive(Deserialize)]
struct Project {
    project_id: String,
    status: String,
}

// The API may also return rescuePassword, sshKey, IAM fields or user-controlled
// metadata. Deserialize only the server facts we can publish.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Instance {
    id: String,
    name: String,
    status: String,
    region: String,
    availability_zone: Option<String>,
    flavor: Option<Flavor>,
    image_id: Option<String>,
    created: Option<String>,
    #[serde(default)]
    ip_addresses: Vec<Address>,
}

#[derive(Deserialize)]
struct Flavor {
    name: String,
    vcpus: u32,
}

#[derive(Deserialize)]
struct Address {
    #[serde(rename = "type")]
    kind: String,
    ip: String,
}

fn valid_instance_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, b)| match index {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit() && !b.is_ascii_uppercase(),
        })
        && id.bytes().any(|b| b != b'-' && b != b'0')
}

impl Instance {
    fn object(self) -> Result<ProviderObject, AccountError> {
        if !valid_instance_id(&self.id)
            || self.name.trim().is_empty()
            || self.status.is_empty()
            || self.region.is_empty()
        {
            return Err(AccountError::Invalid("incomplete OVHcloud instance".into()));
        }
        let mut object = ProviderObject::new(kinds::SERVER, &self.id, &self.name)
            .fact("region", self.region)
            .fact("zone", self.availability_zone)
            .fact("image", self.image_id)
            .fact("created_at", self.created);
        object.state = match self.status.as_str() {
            "ACTIVE" => State::Running,
            "SHUTOFF" | "STOPPED" | "PAUSED" | "SUSPENDED" | "SHELVED" | "SHELVED_OFFLOADED" => {
                State::Stopped
            }
            "ERROR" => State::Failed,
            _ => State::Unknown,
        };
        object = object.fact("status", self.status);
        if let Some(flavor) = self.flavor {
            object = object.fact("size", flavor.name).fact("vcpus", flavor.vcpus);
        }
        // Only fixed public addresses can become SSH defaults. A floating IP can move.
        for address in self.ip_addresses {
            let Ok(ip) = address.ip.parse::<IpAddr>() else {
                continue;
            };
            let key = match (address.kind.as_str(), ip) {
                ("public", IpAddr::V4(_)) if !is_reserved(ip) => "ipv4",
                ("public", IpAddr::V6(v6)) if !is_reserved(ip) && v6.to_ipv4_mapped().is_none() => {
                    "ipv6"
                }
                ("private", IpAddr::V4(v4)) if v4.is_private() => "private_ipv4",
                _ => continue,
            };
            object
                .facts
                .entry(key.to_owned())
                .or_insert_with(|| Value::String(ip.to_string()));
        }
        Ok(object)
    }
}

#[async_trait]
impl AccountProvider for Ovhcloud {
    fn id(&self) -> &'static str {
        "ovhcloud"
    }
    fn source_kind(&self) -> &'static str {
        "account.ovhcloud"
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
            scopes: "Grant publicCloudProject:apiovh:get and publicCloudProject:apiovh:instance/get for this project only.",
        }]
    }
    fn capabilities(&self) -> Vec<&'static str> {
        vec![kinds::SERVER]
    }
    fn rate_budget(&self) -> RateBudget {
        // Conservative local ceiling for an unpaginated inventory. Honor provider backoff too.
        RateBudget {
            per_hour: 3600,
            burst: 60,
        }
    }

    async fn verify(&self, cx: &AccountCx<'_>) -> Result<Verified, AccountError> {
        let selected = scope(cx.credential)?;
        let project: Project = self.read(cx, &selected, "").await?;
        if project.project_id != selected.project || project.status != "ok" {
            return Err(AccountError::Invalid(
                "OVHcloud did not confirm the requested active project".into(),
            ));
        }
        Ok(Verified {
            external_id: format!("{}:{}", selected.region, project.project_id),
            external_name: format!("OVHcloud Public Cloud ({})", selected.region),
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
        if kind != kinds::SERVER || page.is_some() {
            return Err(AccountError::Unsupported(
                "OVHcloud lists servers in one response".into(),
            ));
        }
        let selected = scope(cx.credential)?;
        let instances: Vec<Instance> = self.read(cx, &selected, "/instance").await?;
        let mut ids = BTreeSet::new();
        if instances.iter().any(|row| !ids.insert(&row.id)) {
            return Err(AccountError::Invalid("duplicate OVHcloud instance".into()));
        }
        Ok(ListPage {
            objects: instances
                .into_iter()
                .map(Instance::object)
                .collect::<Result<_, _>>()?,
            next: None,
            calls: 1,
        })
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
                "OVHcloud only describes server metadata".into(),
            ));
        }
        let invalid = || AccountError::Invalid("invalid OVHcloud instance ID".into());
        if !valid_instance_id(native_id) {
            return Err(invalid());
        }
        let selected = scope(cx.credential)?;
        let instance: Instance = self
            .read(cx, &selected, &format!("/instance/{native_id}"))
            .await?;
        if instance.id != native_id {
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
