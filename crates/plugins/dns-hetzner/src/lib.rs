//! `dns-hetzner` — automatic DNS in Hetzner DNS zones (spec 027 / H06 decision 14).
//!
//! A DNS writer (`hetzner`) for the `domains` plugin's connections, on the Hetzner Cloud API's
//! zones (the older DNS API is gone): the token is a Cloud project API token with write access,
//! handed in per call and never kept here. A zone holds record sets (one per name and type); One
//! adds and removes single values in them, so the rest of a set is never touched. Records are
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
    id: PluginId::new("dns-hetzner"),
    name: "Hetzner DNS",
    version: "0.1.0",
    description: "Writes the records automatic DNS manages into Hetzner DNS zones.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["api.hetzner.cloud"],
    env: &[],
    storage: &[],
};

/// Record sets a page.
const PER_PAGE: u32 = 100;

/// The most pages a zone is read in (5 000 record sets).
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
            api_base: "https://api.hetzner.cloud/v1".into(),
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
    let why = body["error"]["message"]
        .as_str()
        .unwrap_or("no reason given");
    match status {
        401 | 403 => DnsError::Denied(format!("{what}: {why}")),
        400 | 404 | 409 | 422 => DnsError::Invalid(format!("{what}: {why}")),
        _ => DnsError::Unavailable(format!("{what}: HTTP {status}: {why}")),
    }
}

/// A name relative to the zone, as the API takes it (`@` for the apex).
fn relative(name: &str, zone: &str) -> String {
    let name = normalize(name);
    if name == zone {
        "@".into()
    } else {
        name.strip_suffix(&format!(".{zone}"))
            .map_or(name.clone(), str::to_owned)
    }
}

/// The full name of a record set the API lists by its relative name.
fn absolute(name: &str, zone: &str) -> String {
    match name.trim() {
        "" | "@" => zone.to_owned(),
        n => normalize(&format!("{n}.{zone}")),
    }
}

/// A value as the zone holds it: a `TXT` quoted, a `CNAME` target in full with its dot.
fn wire(kind: RecordType, value: &str) -> String {
    match kind {
        RecordType::Txt => format!("\"{}\"", value.replace('"', "\\\"")),
        RecordType::Cname => format!("{}.", value.trim_end_matches('.')),
        RecordType::A | RecordType::Aaaa => value.to_owned(),
    }
}

/// A value as One compares it: a `TXT` unquoted, a name without the trailing dot.
fn plain(kind: &str, value: &str) -> String {
    if kind.eq_ignore_ascii_case("TXT") {
        let v = value.trim();
        return v
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .map_or_else(|| v.to_owned(), |v| v.replace("\\\"", "\""));
    }
    value.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// A value's reference: its record set (`<name>/<TYPE>`) and the value as the zone holds it.
fn reference(set: &str, value: &str) -> String {
    format!("{set}|{value}")
}

/// The record set and the held value a reference names.
fn parse(reference: &str) -> Option<(&str, &str, &str)> {
    let (set, value) = reference.split_once('|')?;
    let (name, kind) = set.rsplit_once('/')?;
    (!name.is_empty() && RecordType::parse(kind).is_some()).then_some((name, kind, value))
}

/// The provider.
pub struct Hetzner {
    http: reqwest::Client,
    base: String,
}

impl Hetzner {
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

    fn set_url(&self, access: &ZoneAccess, name: &str, kind: &str, action: &str) -> String {
        format!(
            "{}/zones/{}/rrsets/{name}/{kind}/actions/{action}",
            self.base, access.zone
        )
    }
}

#[async_trait]
impl ZoneApi for Hetzner {
    fn id(&self) -> &'static str {
        "hetzner"
    }

    async fn check(&self, access: &ZoneAccess) -> Result<(), DnsError> {
        let (status, body) = self
            .call(
                access,
                self.http
                    .get(format!("{}/zones/{}", self.base, access.zone)),
            )
            .await?;
        match status {
            200 => Ok(()),
            404 => Err(DnsError::Denied(format!(
                "the token does not reach {}",
                access.zone
            ))),
            _ => Err(refused(status, &body, "reading the zone")),
        }
    }

    async fn list(&self, access: &ZoneAccess) -> Result<Vec<Listed>, DnsError> {
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let (status, body) = self
                .call(
                    access,
                    self.http
                        .get(format!("{}/zones/{}/rrsets", self.base, access.zone))
                        .query(&[("per_page", PER_PAGE), ("page", page)]),
                )
                .await?;
            if status != 200 {
                return Err(refused(status, &body, "reading the zone's records"));
            }
            for set in body["rrsets"].as_array().into_iter().flatten() {
                let (Some(name), Some(kind)) = (set["name"].as_str(), set["type"].as_str()) else {
                    continue;
                };
                let id = format!("{name}/{}", kind.to_ascii_uppercase());
                for r in set["records"].as_array().into_iter().flatten() {
                    let Some(value) = r["value"].as_str() else {
                        continue;
                    };
                    out.push(Listed {
                        reference: reference(&id, value),
                        name: absolute(name, &access.zone),
                        kind_name: kind.to_ascii_uppercase(),
                        value: plain(kind, value),
                    });
                }
            }
            if body["meta"]["pagination"]["next_page"].is_null() {
                return Ok(out);
            }
        }
        Err(DnsError::Unavailable(format!(
            "{} holds more than {} record sets",
            access.zone,
            PER_PAGE * MAX_PAGES
        )))
    }

    async fn add(&self, access: &ZoneAccess, record: &Record) -> Result<String, DnsError> {
        let name = relative(&record.name, &access.zone);
        let kind = record.kind.as_str();
        let value = wire(record.kind, &record.value);
        let url = self.set_url(access, &name, kind, "add_records");
        let records = json!([{ "value": value }]);
        let (mut status, mut answer) = self
            .call(
                access,
                self.http
                    .post(&url)
                    .json(&json!({ "records": records, "ttl": record.ttl })),
            )
            .await?;
        if matches!(status, 400 | 409 | 422) {
            // A set that exists keeps its own TTL (someone's TXT beside One's): add without one.
            (status, answer) = self
                .call(
                    access,
                    self.http.post(&url).json(&json!({ "records": records })),
                )
                .await?;
        }
        if !(200..300).contains(&status) {
            return Err(refused(status, &answer, "writing a record"));
        }
        Ok(reference(&format!("{name}/{kind}"), &value))
    }

    async fn remove(&self, access: &ZoneAccess, reference: &str) -> Result<(), DnsError> {
        let (name, kind, value) = parse(reference)
            .ok_or_else(|| DnsError::Invalid(format!("not a record reference: {reference}")))?;
        let (status, body) = self
            .call(
                access,
                self.http
                    .post(self.set_url(access, name, kind, "remove_records"))
                    .json(&json!({ "records": [{ "value": value }] })),
            )
            .await?;
        match status {
            // The set or the value is gone already.
            200..=299 | 404 => Ok(()),
            _ => Err(refused(status, &body, "removing a record")),
        }
    }
}

/// The plugin.
#[derive(Default)]
pub struct HetznerDnsPlugin;

impl HetznerDnsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for HetznerDnsPlugin {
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
                Hetzner::new(&s.api_base).map_err(|e| PluginError::init(MANIFEST.id, e))?;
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
