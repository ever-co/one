//! `dns-route53` — automatic DNS in Amazon Route 53 hosted zones (spec 027 / H06 decision 14).
//!
//! A DNS writer (`route53`) for the `domains` plugin's connections. The token is an access key as
//! JSON, `{"access_key_id": "…", "secret_access_key": "…"}` (`"session_token"` for temporary
//! ones), of an identity allowed to change one public hosted zone's records; it is handed in per
//! call and never kept here. A zone holds record sets (one per name and type); One adds and
//! removes single values in them, rewriting the set with the rest unchanged. Records are tagged
//! by companion `TXT` records ([`ever_one_dns_api::companion`]). Requests are signed with
//! Signature Version 4 and go only to the API host (`api_base`, a test double in tests).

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
use ever_one_crypto::sigv4;
use ever_one_dns_api::companion::{Companions, Listed, ZoneApi};
use ever_one_dns_api::zone::{DnsWriters, Record, ZoneAccess};
use ever_one_dns_api::{DnsError, RecordType, normalize};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::Value;

mod xml;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("dns-route53"),
    name: "Amazon Route 53",
    version: "0.1.0",
    description: "Writes the records automatic DNS manages into Amazon Route 53 hosted zones.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["route53.amazonaws.com"],
    env: &[],
    storage: &[],
};

/// The API version every path starts with.
const VERSION: &str = "/2013-04-01";

/// Record sets a page (the API's most).
const PER_PAGE: u32 = 300;

/// The most pages a zone is read in (15 000 record sets).
const MAX_PAGES: u32 = 50;

/// Route 53 is global; its requests are signed for this region.
const REGION: &str = "us-east-1";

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
            api_base: "https://route53.amazonaws.com".into(),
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Keys {
    access_key_id: String,
    secret_access_key: String,
    #[serde(default)]
    session_token: Option<String>,
}

fn amz_date(now: time::OffsetDateTime) -> String {
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

/// A refusal, by status and the error's code: the key (`Denied`), the change (`Invalid`), or the
/// service.
fn refused(status: u16, body: &str, what: &str) -> DnsError {
    let code = xml::text(body, "Code").unwrap_or_default();
    let why = xml::text(body, "Message").unwrap_or_else(|| "no reason given".into());
    match (status, code.as_str()) {
        (_, "Throttling" | "PriorRequestNotComplete" | "ServiceUnavailable") => {
            DnsError::Unavailable(format!("{what}: {code}: {why}"))
        }
        (401 | 403, _) | (404, "NoSuchHostedZone") => DnsError::Denied(format!("{what}: {why}")),
        (400 | 404 | 409, _) => DnsError::Invalid(format!("{what}: {why}")),
        _ => DnsError::Unavailable(format!("{what}: HTTP {status}: {why}")),
    }
}

/// A value as the zone holds it: a `TXT` quoted, a `CNAME` target in full with its dot.
fn wire(kind: RecordType, value: &str) -> String {
    match kind {
        RecordType::Txt => format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")),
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
            .map_or_else(
                || v.to_owned(),
                |v| v.replace("\\\"", "\"").replace("\\\\", "\\"),
            );
    }
    value.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// A name as Route 53 lists it (`\052` for `*`, a trailing dot), as One writes it.
fn name_of(listed: &str) -> String {
    let mut out = String::new();
    let mut chars = listed.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let code: String = chars.by_ref().take(3).collect();
            if let Ok(b) = u8::from_str_radix(&code, 8) {
                out.push(char::from(b));
            } else {
                out.push('\\');
                out.push_str(&code);
            }
        } else {
            out.push(c);
        }
    }
    normalize(&out)
}

/// A value's reference: its record set (`<name>/<TYPE>`) and the value as the zone holds it.
fn reference(name: &str, kind: &str, value: &str) -> String {
    format!("{name}/{kind}|{value}")
}

/// The record set and the held value a reference names.
fn parse(reference: &str) -> Option<(&str, RecordType, &str)> {
    let (set, value) = reference.split_once('|')?;
    let (name, kind) = set.rsplit_once('/')?;
    let kind = RecordType::parse(kind)?;
    (!name.is_empty()).then_some((name, kind, value))
}

/// One record set as Route 53 holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Set {
    name: String,
    kind: String,
    ttl: Option<u32>,
    values: Vec<String>,
    /// An alias (no values of its own): never rewritten.
    alias: Option<String>,
}

fn sets(body: &str) -> Vec<Set> {
    xml::all(body, "ResourceRecordSet")
        .into_iter()
        .filter_map(|set| {
            Some(Set {
                name: name_of(&xml::text(set, "Name")?),
                kind: xml::text(set, "Type")?.to_ascii_uppercase(),
                ttl: xml::text(set, "TTL").and_then(|t| t.parse().ok()),
                values: xml::all(set, "ResourceRecord")
                    .into_iter()
                    .filter_map(|r| xml::text(r, "Value"))
                    .collect(),
                alias: xml::first(set, "AliasTarget").and_then(|a| xml::text(a, "DNSName")),
            })
        })
        .collect()
}

/// A change of one record set: `UPSERT` with its values, or `DELETE` as it stands.
fn change(action: &str, set: &Set) -> String {
    let mut values = String::new();
    for v in &set.values {
        values.push_str("<ResourceRecord><Value>");
        values.push_str(&xml::escape(v));
        values.push_str("</Value></ResourceRecord>");
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <ChangeResourceRecordSetsRequest xmlns=\"https://route53.amazonaws.com/doc/2013-04-01/\">\
         <ChangeBatch><Comment>Ever One automatic DNS</Comment><Changes><Change>\
         <Action>{action}</Action><ResourceRecordSet><Name>{}.</Name><Type>{}</Type>\
         <TTL>{}</TTL><ResourceRecords>{values}</ResourceRecords></ResourceRecordSet>\
         </Change></Changes></ChangeBatch></ChangeResourceRecordSetsRequest>",
        xml::escape(&set.name),
        set.kind,
        set.ttl.unwrap_or(300),
    )
}

/// The provider.
pub struct Route53 {
    http: reqwest::Client,
    base: reqwest::Url,
}

impl Route53 {
    /// A provider calling `api_base` through the plugin's outbound client.
    ///
    /// # Errors
    /// The base is not a URL, or the HTTP client cannot be built.
    pub fn new(api_base: &str) -> Result<Self, String> {
        let base = reqwest::Url::parse(api_base.trim_end_matches('/'))
            .map_err(|e| format!("api_base: {e}"))?;
        if base.host_str().is_none() {
            return Err("api_base has no host".into());
        }
        let http = ever_one_outbound::builder(&MANIFEST, [api_base])
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { http, base })
    }

    /// One signed call: `path` under the API version, `query` decoded, `body` XML.
    async fn call(
        &self,
        access: &ZoneAccess,
        method: &str,
        path: &str,
        query: &[(String, String)],
        body: Option<String>,
    ) -> Result<(u16, String), DnsError> {
        let key: Keys = serde_json::from_str(access.token.expose()).map_err(|_| {
            DnsError::Denied(
                "the token is not an access key: {\"access_key_id\": …, \"secret_access_key\": …}"
                    .into(),
            )
        })?;
        let prefix = self.base.path().trim_end_matches('/');
        let path = format!("{prefix}{VERSION}{path}");
        let host = match (self.base.host_str(), self.base.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_owned(),
            (None, _) => return Err(DnsError::Unavailable("the endpoint has no host".into())),
        };
        let payload = body.unwrap_or_default();
        let amz_date = amz_date(time::OffsetDateTime::now_utc());
        let mut headers = vec![
            ("host".to_owned(), host),
            ("x-amz-date".to_owned(), amz_date.clone()),
        ];
        if let Some(token) = &key.session_token {
            headers.push(("x-amz-security-token".to_owned(), token.clone()));
        }
        let encoded = sigv4::uri_encode(&path, true);
        let authorization = sigv4::Credentials {
            access_key: &key.access_key_id,
            secret_key: &key.secret_access_key,
            region: REGION,
        }
        .authorization_for(
            "route53",
            &sigv4::Request {
                method,
                path: &encoded,
                query,
                headers: &headers,
                payload_sha256: &sigv4::sha256_hex(payload.as_bytes()),
            },
            &amz_date,
        );
        let mut url = self.base.clone();
        url.set_path(&path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let mut request = match method {
            "POST" => self.http.post(url).body(payload),
            _ => self.http.get(url),
        }
        .header("authorization", authorization);
        for (name, value) in headers.iter().filter(|(name, _)| name != "host") {
            request = request.header(name, value);
        }
        let response = request
            .send()
            .await
            .map_err(|e| DnsError::Unavailable(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        let body = ever_one_outbound::read_capped(response, ever_one_outbound::DEFAULT_BODY_CAP)
            .await
            .map_err(|e| DnsError::Unavailable(e.to_string()))?;
        Ok((status, String::from_utf8_lossy(&body).into_owned()))
    }

    /// The public hosted zone of `access.zone`: its id (`Z…`).
    async fn zone(&self, access: &ZoneAccess) -> Result<String, DnsError> {
        let query = [
            ("dnsname".to_owned(), access.zone.clone()),
            ("maxitems".to_owned(), "1".to_owned()),
        ];
        let (status, body) = self
            .call(access, "GET", "/hostedzonesbyname", &query, None)
            .await?;
        if status != 200 {
            return Err(refused(status, &body, "reading the hosted zone"));
        }
        xml::all(&body, "HostedZone")
            .into_iter()
            .find(|z| {
                xml::text(z, "Name").map(|n| name_of(&n)).as_deref() == Some(access.zone.as_str())
                    && xml::text(z, "PrivateZone").as_deref() != Some("true")
            })
            .and_then(|z| xml::text(z, "Id"))
            .map(|id| id.trim_start_matches("/hostedzone/").to_owned())
            .ok_or_else(|| {
                DnsError::Denied(format!(
                    "the key does not reach a public zone {}",
                    access.zone
                ))
            })
    }

    /// The record sets of a zone, from `start` (name and type) on, `max` of them a page.
    async fn page(
        &self,
        access: &ZoneAccess,
        zone: &str,
        start: Option<(String, String)>,
        max: u32,
    ) -> Result<(Vec<Set>, Option<(String, String)>), DnsError> {
        let mut query = vec![("maxitems".to_owned(), max.to_string())];
        if let Some((name, kind)) = start {
            query.push(("name".to_owned(), name));
            query.push(("type".to_owned(), kind));
        }
        let (status, body) = self
            .call(
                access,
                "GET",
                &format!("/hostedzone/{zone}/rrset"),
                &query,
                None,
            )
            .await?;
        if status != 200 {
            return Err(refused(status, &body, "reading the zone's records"));
        }
        let next = (xml::text(&body, "IsTruncated").as_deref() == Some("true"))
            .then(|| {
                Some((
                    xml::text(&body, "NextRecordName")?,
                    xml::text(&body, "NextRecordType")?,
                ))
            })
            .flatten();
        Ok((sets(&body), next))
    }

    /// The record set `name` `kind`, if the zone holds one.
    async fn set(
        &self,
        access: &ZoneAccess,
        zone: &str,
        name: &str,
        kind: RecordType,
    ) -> Result<Option<Set>, DnsError> {
        let (found, _) = self
            .page(
                access,
                zone,
                Some((format!("{name}."), kind.as_str().to_owned())),
                1,
            )
            .await?;
        Ok(found
            .into_iter()
            .find(|s| s.name == name && s.kind == kind.as_str()))
    }

    async fn submit(&self, access: &ZoneAccess, zone: &str, body: String) -> Result<(), DnsError> {
        let (status, answer) = self
            .call(
                access,
                "POST",
                &format!("/hostedzone/{zone}/rrset"),
                &[],
                Some(body),
            )
            .await?;
        if status == 200 {
            Ok(())
        } else {
            Err(refused(status, &answer, "changing a record set"))
        }
    }
}

#[async_trait]
impl ZoneApi for Route53 {
    fn id(&self) -> &'static str {
        "route53"
    }

    async fn check(&self, access: &ZoneAccess) -> Result<(), DnsError> {
        let zone = self.zone(access).await?;
        self.page(access, &zone, None, 1).await.map(|_| ())
    }

    async fn list(&self, access: &ZoneAccess) -> Result<Vec<Listed>, DnsError> {
        let zone = self.zone(access).await?;
        let mut out = Vec::new();
        let mut start = None;
        for _ in 0..MAX_PAGES {
            let (found, next) = self.page(access, &zone, start, PER_PAGE).await?;
            for set in found {
                if let Some(target) = &set.alias {
                    // An alias answers like a record of its type: it is in the way of one.
                    out.push(Listed {
                        reference: String::new(),
                        name: set.name.clone(),
                        kind_name: set.kind.clone(),
                        value: format!("alias {}", plain("CNAME", target)),
                    });
                }
                for value in &set.values {
                    out.push(Listed {
                        reference: reference(&set.name, &set.kind, value),
                        name: set.name.clone(),
                        kind_name: set.kind.clone(),
                        value: plain(&set.kind, value),
                    });
                }
            }
            match next {
                Some(n) => start = Some(n),
                None => return Ok(out),
            }
        }
        Err(DnsError::Unavailable(format!(
            "{} holds more than {} record sets",
            access.zone,
            PER_PAGE * MAX_PAGES
        )))
    }

    async fn add(&self, access: &ZoneAccess, record: &Record) -> Result<String, DnsError> {
        let zone = self.zone(access).await?;
        let name = normalize(&record.name);
        let value = wire(record.kind, &record.value);
        let mut set = self
            .set(access, &zone, &name, record.kind)
            .await?
            .unwrap_or_else(|| Set {
                name: name.clone(),
                kind: record.kind.as_str().to_owned(),
                ttl: Some(record.ttl),
                values: Vec::new(),
                alias: None,
            });
        if set.alias.is_some() {
            return Err(DnsError::Invalid(format!(
                "{name} is an alias; a {} record cannot join it",
                record.kind.as_str()
            )));
        }
        if !set.values.contains(&value) {
            set.values.push(value.clone());
            self.submit(access, &zone, change("UPSERT", &set)).await?;
        }
        Ok(reference(&name, record.kind.as_str(), &value))
    }

    async fn remove(&self, access: &ZoneAccess, reference: &str) -> Result<(), DnsError> {
        let (name, kind, value) = parse(reference)
            .ok_or_else(|| DnsError::Invalid(format!("not a record reference: {reference}")))?;
        let zone = self.zone(access).await?;
        let Some(set) = self.set(access, &zone, name, kind).await? else {
            return Ok(());
        };
        if !set.values.iter().any(|v| v == value) || set.alias.is_some() {
            return Ok(());
        }
        if set.values.len() == 1 {
            return self.submit(access, &zone, change("DELETE", &set)).await;
        }
        let rest = Set {
            values: set.values.iter().filter(|v| *v != value).cloned().collect(),
            ..set
        };
        self.submit(access, &zone, change("UPSERT", &rest)).await
    }
}

/// The plugin.
#[derive(Default)]
pub struct Route53DnsPlugin;

impl Route53DnsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for Route53DnsPlugin {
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
                Route53::new(&s.api_base).map_err(|e| PluginError::init(MANIFEST.id, e))?;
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
