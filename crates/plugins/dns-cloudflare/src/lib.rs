//! `dns-cloudflare` — automatic DNS in Cloudflare zones (spec 027 / H06 decision 14).
//!
//! A DNS writer (`cloudflare`) for the `domains` plugin's connections: the token is an API token
//! that may edit one zone's DNS (least scope), handed in per call and never kept here. Records
//! are tagged by companion `TXT` records ([`ever_one_dns_api::companion`]); records One writes
//! are never proxied. HTTP goes only to the API host (`api_base`, a test double in tests).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_dns_api::companion::{Companions, Listed, ZoneApi};
use ever_one_dns_api::zone::{DnsWriters, Record, ZoneAccess};
use ever_one_dns_api::{DnsError, RecordType, normalize};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("dns-cloudflare"),
    name: "Cloudflare DNS",
    version: "0.1.0",
    description: "Writes the records automatic DNS manages into Cloudflare zones.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["api.cloudflare.com"],
    env: &[],
    storage: &[],
};

/// Records a page.
const PER_PAGE: u32 = 100;

/// The most pages a zone is read in (5 000 records).
const MAX_PAGES: u32 = 50;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// The API base (a test double in tests).
    api_base: String,
    /// Offer the provider to connections.
    enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            api_base: "https://api.cloudflare.com/client/v4".into(),
            enabled: true,
        }
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// The provider.
pub struct Cloudflare {
    http: reqwest::Client,
    base: String,
}

/// What Cloudflare says went wrong, from its `errors` list.
fn reason(body: &Value) -> String {
    body["errors"]
        .as_array()
        .and_then(|e| e.first())
        .and_then(|e| e["message"].as_str())
        .unwrap_or("no reason given")
        .to_owned()
}

/// A refusal, by status: the token (`Denied`), the request (`Invalid`), or the service.
fn refused(status: u16, body: &Value, what: &str) -> DnsError {
    let why = reason(body);
    match status {
        401 | 403 => DnsError::Denied(format!("{what}: {why}")),
        400 | 404 | 409 | 422 => DnsError::Invalid(format!("{what}: {why}")),
        _ => DnsError::Unavailable(format!("{what}: HTTP {status}: {why}")),
    }
}

/// A value as One compares it: a `TXT` unquoted, a name without the trailing dot.
fn plain(kind: &str, value: &str) -> String {
    if kind.eq_ignore_ascii_case("TXT") {
        let v = value.trim();
        v.strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(v)
            .to_owned()
    } else {
        value.trim().trim_end_matches('.').to_ascii_lowercase()
    }
}

impl Cloudflare {
    /// A provider calling `api_base` through the plugin's outbound client.
    ///
    /// # Errors
    /// The HTTP client cannot be built.
    pub fn new(api_base: &str) -> Result<Self, String> {
        let http = ever_one_outbound::builder(&MANIFEST, [api_base])
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            base: api_base.trim_end_matches('/').to_owned(),
        })
    }

    async fn call(
        &self,
        access: &ZoneAccess,
        request: reqwest::RequestBuilder,
    ) -> Result<(u16, Value), DnsError> {
        let response = request
            .bearer_auth(access.token.expose())
            .send()
            .await
            .map_err(|e| DnsError::Unavailable(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        let body = match ever_one_outbound::json_capped::<Value>(
            response,
            ever_one_outbound::DEFAULT_BODY_CAP,
        )
        .await
        {
            Ok(body) => body,
            Err(ever_one_outbound::BodyError::TooLarge { cap }) => {
                return Err(DnsError::Unavailable(format!(
                    "an answer larger than {cap} bytes"
                )));
            }
            Err(_) => Value::Null,
        };
        Ok((status, body))
    }

    /// The zone's id, which the token must reach.
    async fn zone(&self, access: &ZoneAccess) -> Result<String, DnsError> {
        let (status, body) = self
            .call(
                access,
                self.http
                    .get(format!("{}/zones", self.base))
                    .query(&[("name", access.zone.as_str())]),
            )
            .await?;
        if status != 200 {
            return Err(refused(status, &body, "reading the zone"));
        }
        body["result"]
            .as_array()
            .and_then(|zones| {
                zones.iter().find(|z| {
                    z["name"].as_str().map(normalize).as_deref() == Some(access.zone.as_str())
                })
            })
            .and_then(|z| z["id"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| DnsError::Denied(format!("the token does not reach {}", access.zone)))
    }
}

#[async_trait]
impl ZoneApi for Cloudflare {
    fn id(&self) -> &'static str {
        "cloudflare"
    }

    async fn check(&self, access: &ZoneAccess) -> Result<(), DnsError> {
        let zone = self.zone(access).await?;
        let (status, body) = self
            .call(
                access,
                self.http
                    .get(format!("{}/zones/{zone}/dns_records", self.base))
                    .query(&[("per_page", "1")]),
            )
            .await?;
        if status == 200 {
            Ok(())
        } else {
            Err(refused(status, &body, "reading the zone's records"))
        }
    }

    async fn list(&self, access: &ZoneAccess) -> Result<Vec<Listed>, DnsError> {
        let zone = self.zone(access).await?;
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let (status, body) = self
                .call(
                    access,
                    self.http
                        .get(format!("{}/zones/{zone}/dns_records", self.base))
                        .query(&[("per_page", PER_PAGE), ("page", page)]),
                )
                .await?;
            if status != 200 {
                return Err(refused(status, &body, "reading the zone's records"));
            }
            for r in body["result"].as_array().into_iter().flatten() {
                let (Some(id), Some(name), Some(kind), Some(value)) = (
                    r["id"].as_str(),
                    r["name"].as_str(),
                    r["type"].as_str(),
                    r["content"].as_str(),
                ) else {
                    continue;
                };
                out.push(Listed {
                    reference: id.to_owned(),
                    name: normalize(name),
                    kind_name: kind.to_ascii_uppercase(),
                    value: plain(kind, value),
                });
            }
            let pages = body["result_info"]["total_pages"].as_u64().unwrap_or(1);
            if u64::from(page) >= pages {
                return Ok(out);
            }
        }
        Err(DnsError::Unavailable(format!(
            "{} holds more than {} records",
            access.zone,
            PER_PAGE * MAX_PAGES
        )))
    }

    async fn add(&self, access: &ZoneAccess, record: &Record) -> Result<String, DnsError> {
        let zone = self.zone(access).await?;
        let mut body = json!({
            "type": record.kind.as_str(),
            "name": normalize(&record.name),
            "content": record.value,
            "ttl": record.ttl,
        });
        if record.kind != RecordType::Txt {
            // One's records answer for the node itself, never through Cloudflare's proxy.
            body["proxied"] = json!(false);
        }
        let (status, answer) = self
            .call(
                access,
                self.http
                    .post(format!("{}/zones/{zone}/dns_records", self.base))
                    .json(&body),
            )
            .await?;
        if !(200..300).contains(&status) {
            return Err(refused(status, &answer, "writing a record"));
        }
        answer["result"]["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| DnsError::Unavailable("a written record without an id".into()))
    }

    async fn remove(&self, access: &ZoneAccess, reference: &str) -> Result<(), DnsError> {
        let zone = self.zone(access).await?;
        let (status, body) = self
            .call(
                access,
                self.http.delete(format!(
                    "{}/zones/{zone}/dns_records/{reference}",
                    self.base
                )),
            )
            .await?;
        match status {
            200..=299 | 404 => Ok(()),
            _ => Err(refused(status, &body, "removing a record")),
        }
    }
}

/// The plugin.
#[derive(Default)]
pub struct CloudflareDnsPlugin;

impl CloudflareDnsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for CloudflareDnsPlugin {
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
        if let Some(writers) = cx.resources().get::<DnsWriters>() {
            let provider =
                Cloudflare::new(&s.api_base).map_err(|e| PluginError::init(MANIFEST.id, e))?;
            writers.register(Arc::new(Companions(provider)));
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests;
