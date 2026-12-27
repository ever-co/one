//! `dns-doh` — DNS lookups over HTTPS (RFC 8484's JSON flavour), the default resolver.
//!
//! Config `{"endpoints": ["https://cloudflare-dns.com/dns-query", "https://dns.google/resolve"]}`
//! (those two are the default). Endpoints are tried in order; NXDOMAIN and NODATA are answers
//! (an empty list), SERVFAIL and transport failures move to the next endpoint and, when every one
//! fails, become [`DnsError::Unavailable`] — never "no record".

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_dns_api::{DnsError, RecordType, Resolver, Resolvers, normalize, valid_hostname};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("dns-doh"),
    name: "DNS over HTTPS",
    version: "0.1.0",
    description: "Read-only DNS lookups over HTTPS for domain verification.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["cloudflare-dns.com", "dns.google"],
    env: &[],
    storage: &[],
};

const DEFAULT_ENDPOINTS: [&str; 2] = [
    "https://cloudflare-dns.com/dns-query",
    "https://dns.google/resolve",
];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    endpoints: Vec<String>,
}

/// The resolver.
pub struct Doh {
    http: reqwest::Client,
    endpoints: Vec<String>,
}

const fn type_code(kind: RecordType) -> u64 {
    match kind {
        RecordType::A => 1,
        RecordType::Cname => 5,
        RecordType::Txt => 16,
        RecordType::Aaaa => 28,
    }
}

/// TXT data arrives quoted, possibly as several quoted chunks: `"abc" "def"` → `abcdef`.
fn unquote_txt(data: &str) -> String {
    let data = data.trim();
    if !data.starts_with('"') {
        return data.to_owned();
    }
    let mut out = String::new();
    let mut inside = false;
    let mut escaped = false;
    for c in data.chars() {
        match (inside, escaped, c) {
            (true, false, '\\') => escaped = true,
            (true, false, '"') => inside = false,
            (false, _, '"') => inside = true,
            (true, _, c) => {
                out.push(c);
                escaped = false;
            }
            _ => {}
        }
    }
    out
}

/// Parses one DoH JSON answer: `Ok(records)` for NOERROR/NXDOMAIN, `Err` for anything else.
fn parse(body: &Value, kind: RecordType) -> Result<Vec<String>, String> {
    match body.get("Status").and_then(Value::as_u64) {
        Some(0) => {}
        // NXDOMAIN: the name does not exist — an answer, not a failure.
        Some(3) => return Ok(Vec::new()),
        Some(code) => return Err(format!("rcode {code}")),
        None => return Err("malformed answer".into()),
    }
    let wanted = type_code(kind);
    Ok(body
        .get("Answer")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|a| a.get("type").and_then(Value::as_u64) == Some(wanted))
        .filter_map(|a| a.get("data").and_then(Value::as_str))
        .map(|d| match kind {
            RecordType::Txt => unquote_txt(d),
            _ => normalize(d),
        })
        .collect())
}

#[async_trait]
impl Resolver for Doh {
    fn id(&self) -> &'static str {
        "doh"
    }

    async fn lookup(&self, name: &str, kind: RecordType) -> Result<Vec<String>, DnsError> {
        let name = normalize(name);
        if !valid_hostname(&name) {
            return Err(DnsError::Invalid(name));
        }
        let mut last = String::from("no resolver configured");
        for endpoint in &self.endpoints {
            let res = self
                .http
                .get(endpoint)
                .query(&[("name", name.as_str()), ("type", kind.as_str())])
                .header("accept", "application/dns-json")
                .send()
                .await;
            let body: Value = match res {
                Ok(r) if r.status().is_success() => match r.json().await {
                    Ok(v) => v,
                    Err(e) => {
                        last = e.to_string();
                        continue;
                    }
                },
                Ok(r) => {
                    last = format!("status {}", r.status());
                    continue;
                }
                Err(e) => {
                    last = e.to_string();
                    continue;
                }
            };
            match parse(&body, kind) {
                Ok(records) => return Ok(records),
                Err(e) => last = e,
            }
        }
        Err(DnsError::Unavailable(last))
    }
}

/// The plugin.
#[derive(Default)]
pub struct DohPlugin;

impl DohPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for DohPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s: Settings = if cx.config().is_null() {
            Settings::default()
        } else {
            serde_json::from_value(cx.config().clone())
                .map_err(|e| PluginError::config(MANIFEST.id, e))?
        };
        let endpoints = if s.endpoints.is_empty() {
            DEFAULT_ENDPOINTS.iter().map(|e| (*e).to_owned()).collect()
        } else {
            s.endpoints
        };
        // R14: only the hosts the manifest declares, and the configured resolvers.
        let http = ever_one_outbound::builder(&MANIFEST, &endpoints)
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        cx.resources()
            .require::<Resolvers>(MANIFEST.id)?
            .install(Arc::new(Doh { http, endpoints }))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_dns_api::RecordType;
    use serde_json::json;

    use super::{parse, unquote_txt};

    #[test]
    fn txt_chunks_are_joined_and_unquoted() {
        assert_eq!(unquote_txt(r#""ever-verify=abc""#), "ever-verify=abc");
        assert_eq!(unquote_txt(r#""abc" "def""#), "abcdef");
        assert_eq!(unquote_txt(r#""a\"b""#), "a\"b");
        assert_eq!(unquote_txt("plain"), "plain");
    }

    #[test]
    fn nxdomain_is_an_answer_and_servfail_is_not() {
        assert_eq!(parse(&json!({"Status": 3}), RecordType::Txt), Ok(vec![]));
        assert!(parse(&json!({"Status": 2}), RecordType::Txt).is_err());
        let body = json!({"Status": 0, "Answer": [
            {"type": 5, "data": "Abc.DCV.ever.internal."},
            {"type": 16, "data": "\"x\""}
        ]});
        assert_eq!(
            parse(&body, RecordType::Cname),
            Ok(vec!["abc.dcv.ever.internal".to_owned()])
        );
        assert_eq!(parse(&body, RecordType::Txt), Ok(vec!["x".to_owned()]));
    }
}
