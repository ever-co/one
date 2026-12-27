//! `dns-digitalocean` — automatic DNS in DigitalOcean domains (spec 027 / H06 decision 14).
//!
//! A DNS writer (`digitalocean`) for the `domains` plugin's connections: the token is a personal
//! access token scoped to domain read/write, handed in per call and never kept here. Records are
//! tagged by companion `TXT` records ([`ever_one_dns_api::companion`]). HTTP goes only to the API
//! host (`api_base`, a test double in tests).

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
    id: PluginId::new("dns-digitalocean"),
    name: "DigitalOcean DNS",
    version: "0.1.0",
    description: "Writes the records automatic DNS manages into DigitalOcean domains.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["api.digitalocean.com"],
    env: &[],
    storage: &[],
};

/// Records a page (the API's most).
const PER_PAGE: u32 = 200;

/// The most pages a domain is read in (10 000 records).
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
            api_base: "https://api.digitalocean.com/v2".into(),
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

/// A refusal, by status: the token (`Denied`), the request (`Invalid`), or the service.
fn refused(status: u16, body: &Value, what: &str) -> DnsError {
    let why = body["message"].as_str().unwrap_or("no reason given");
    match status {
        401 | 403 => DnsError::Denied(format!("{what}: {why}")),
        400 | 404 | 409 | 422 => DnsError::Invalid(format!("{what}: {why}")),
        _ => DnsError::Unavailable(format!("{what}: HTTP {status}: {why}")),
    }
}

/// A name relative to the domain, as the API takes it (`@` for the apex).
fn relative(name: &str, zone: &str) -> String {
    let name = normalize(name);
    if name == zone {
        "@".into()
    } else {
        name.strip_suffix(&format!(".{zone}"))
            .map_or(name.clone(), str::to_owned)
    }
}

/// The full name of a record the API lists by its relative name.
fn absolute(name: &str, zone: &str) -> String {
    match name.trim() {
        "" | "@" => zone.to_owned(),
        n => normalize(&format!("{n}.{zone}")),
    }
}

/// A value as One compares it: a `TXT` as it is, a name in full without the trailing dot.
fn plain(kind: &str, value: &str, zone: &str) -> String {
    if kind.eq_ignore_ascii_case("TXT") {
        return value.to_owned();
    }
    if kind.eq_ignore_ascii_case("CNAME") && value == "@" {
        return zone.to_owned();
    }
    value.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// The provider.
pub struct DigitalOcean {
    http: reqwest::Client,
    base: String,
}

impl DigitalOcean {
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

    fn records_url(&self, access: &ZoneAccess) -> String {
        format!("{}/domains/{}/records", self.base, access.zone)
    }
}

#[async_trait]
impl ZoneApi for DigitalOcean {
    fn id(&self) -> &'static str {
        "digitalocean"
    }

    async fn check(&self, access: &ZoneAccess) -> Result<(), DnsError> {
        let (status, body) = self
            .call(
                access,
                self.http
                    .get(format!("{}/domains/{}", self.base, access.zone)),
            )
            .await?;
        match status {
            200 => Ok(()),
            404 => Err(DnsError::Denied(format!(
                "the token does not reach {}",
                access.zone
            ))),
            _ => Err(refused(status, &body, "reading the domain")),
        }
    }

    async fn list(&self, access: &ZoneAccess) -> Result<Vec<Listed>, DnsError> {
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let (status, body) = self
                .call(
                    access,
                    self.http
                        .get(self.records_url(access))
                        .query(&[("per_page", PER_PAGE), ("page", page)]),
                )
                .await?;
            if status != 200 {
                return Err(refused(status, &body, "reading the domain's records"));
            }
            for r in body["domain_records"].as_array().into_iter().flatten() {
                let (Some(id), Some(name), Some(kind), Some(value)) = (
                    r["id"].as_u64(),
                    r["name"].as_str(),
                    r["type"].as_str(),
                    r["data"].as_str(),
                ) else {
                    continue;
                };
                out.push(Listed {
                    reference: id.to_string(),
                    name: absolute(name, &access.zone),
                    kind_name: kind.to_ascii_uppercase(),
                    value: plain(kind, value, &access.zone),
                });
            }
            if body["links"]["pages"]["next"].as_str().is_none() {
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
        let data = if record.kind == RecordType::Cname {
            // A full name ends with a dot here, or it is read relative to the domain.
            format!("{}.", record.value.trim_end_matches('.'))
        } else {
            record.value.clone()
        };
        let (status, answer) = self
            .call(
                access,
                self.http.post(self.records_url(access)).json(&json!({
                    "type": record.kind.as_str(),
                    "name": relative(&record.name, &access.zone),
                    "data": data,
                    "ttl": record.ttl.max(30),
                })),
            )
            .await?;
        if !(200..300).contains(&status) {
            return Err(refused(status, &answer, "writing a record"));
        }
        answer["domain_record"]["id"]
            .as_u64()
            .map(|id| id.to_string())
            .ok_or_else(|| DnsError::Unavailable("a written record without an id".into()))
    }

    async fn remove(&self, access: &ZoneAccess, reference: &str) -> Result<(), DnsError> {
        if reference.is_empty() || !reference.bytes().all(|b| b.is_ascii_digit()) {
            return Err(DnsError::Invalid(format!("not a record id: {reference}")));
        }
        let (status, body) = self
            .call(
                access,
                self.http
                    .delete(format!("{}/{reference}", self.records_url(access))),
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
pub struct DigitalOceanDnsPlugin;

impl DigitalOceanDnsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for DigitalOceanDnsPlugin {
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
                DigitalOcean::new(&s.api_base).map_err(|e| PluginError::init(MANIFEST.id, e))?;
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
