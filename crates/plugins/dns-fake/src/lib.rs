//! `dns-fake` — an in-memory DNS for end-to-end tests and offline development.
//!
//! Registers only with `{"enabled": true}` (or `ONE_DNS_FAKE=1`); never in production. Records
//! are set over HTTP (`PUT /v1/dns-fake/records {name, type, values}`: the foreign records of that
//! name and type become `values`) and a name can be made to fail (`"unavailable": true`) to
//! exercise `verification-unavailable`. One zone per process, shared by every app instance (the
//! e2e tests run several side by side).
//!
//! It is also a DNS **writer** (`fake`, spec 027 / H06): a connection to any zone through it
//! writes records the resolver then answers, each tagged `ever-managed=<id>`; the token `denied`
//! is refused. `GET /v1/dns-fake/records?under=<zone>` lists what a zone holds, managed or not, so
//! a test can see that foreign records were left alone.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::put;
use axum::{Json, Router};
use ever_one_dns_api::zone::{DnsWriter, DnsWriters, Record, ZoneAccess, ZoneRecord};
use ever_one_dns_api::{DnsError, RecordType, Resolver, Resolvers, normalize};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("dns-fake"),
    name: "Fake DNS",
    version: "0.1.0",
    description: "An in-memory DNS for tests and offline development (opt-in).",
    capabilities: &[Capability::PluginRoute],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_DNS_FAKE"],
    storage: &[],
};

/// The token the fake refuses.
pub const DENIED_TOKEN: &str = "denied";

/// One record the fake zone holds.
#[derive(Debug, Clone)]
struct Entry {
    reference: String,
    name: String,
    kind: RecordType,
    value: String,
    ttl: u32,
    managed: Option<String>,
}

#[derive(Default)]
struct Zone {
    entries: Vec<Entry>,
    unavailable: Vec<String>,
    next: u64,
}

impl Zone {
    fn reference(&mut self) -> String {
        self.next += 1;
        format!("fake-{}", self.next)
    }
}

fn zone() -> Arc<Mutex<Zone>> {
    static ZONE: OnceLock<Arc<Mutex<Zone>>> = OnceLock::new();
    ZONE.get_or_init(|| Arc::new(Mutex::new(Zone::default())))
        .clone()
}

/// The resolver and the writer.
#[derive(Clone)]
pub struct Fake(Arc<Mutex<Zone>>);

impl Fake {
    /// The process's fake zone.
    #[must_use]
    pub fn shared() -> Self {
        Self(zone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Zone> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reach(&self, access: &ZoneAccess) -> Result<(), DnsError> {
        if access.token.expose() == DENIED_TOKEN || access.token.expose().is_empty() {
            return Err(DnsError::Denied(format!(
                "the token may not edit {}",
                access.zone
            )));
        }
        if self.lock().unavailable.contains(&access.zone) {
            return Err(DnsError::Unavailable(
                "the provider did not answer (fake)".into(),
            ));
        }
        Ok(())
    }
}

fn shown(e: &Entry) -> ZoneRecord {
    ZoneRecord {
        reference: e.reference.clone(),
        name: e.name.clone(),
        kind: Some(e.kind),
        kind_name: e.kind.as_str().to_owned(),
        value: e.value.clone(),
        managed: e.managed.clone(),
    }
}

fn value_of(kind: RecordType, value: &str) -> String {
    if kind == RecordType::Txt {
        value.to_owned()
    } else {
        normalize(value)
    }
}

#[async_trait]
impl Resolver for Fake {
    fn id(&self) -> &'static str {
        "fake"
    }

    async fn lookup(&self, name: &str, kind: RecordType) -> Result<Vec<String>, DnsError> {
        let name = normalize(name);
        let zone = self.lock();
        if zone.unavailable.contains(&name) {
            return Err(DnsError::Unavailable("SERVFAIL (fake)".into()));
        }
        Ok(zone
            .entries
            .iter()
            .filter(|e| e.name == name && e.kind == kind)
            .map(|e| e.value.clone())
            .collect())
    }
}

#[async_trait]
impl DnsWriter for Fake {
    fn id(&self) -> &'static str {
        "fake"
    }

    async fn check(&self, access: &ZoneAccess) -> Result<(), DnsError> {
        self.reach(access)
    }

    async fn records(&self, access: &ZoneAccess, name: &str) -> Result<Vec<ZoneRecord>, DnsError> {
        self.reach(access)?;
        let name = normalize(name);
        Ok(self
            .lock()
            .entries
            .iter()
            .filter(|e| e.name == name)
            .map(shown)
            .collect())
    }

    async fn upsert_record(
        &self,
        access: &ZoneAccess,
        record: &Record,
        managed: &str,
    ) -> Result<String, DnsError> {
        self.reach(access)?;
        if !access.holds(&record.name) {
            return Err(DnsError::Invalid(format!(
                "{} is not in {}",
                record.name, access.zone
            )));
        }
        let name = normalize(&record.name);
        let value = value_of(record.kind, &record.value);
        let mut zone = self.lock();
        if let Some(e) = zone
            .entries
            .iter_mut()
            .find(|e| e.managed.as_deref() == Some(managed))
        {
            e.name = name;
            e.kind = record.kind;
            e.value = value;
            e.ttl = record.ttl;
            return Ok(e.reference.clone());
        }
        let reference = zone.reference();
        zone.entries.push(Entry {
            reference: reference.clone(),
            name,
            kind: record.kind,
            value,
            ttl: record.ttl,
            managed: Some(managed.to_owned()),
        });
        Ok(reference)
    }

    async fn delete_record(&self, access: &ZoneAccess, reference: &str) -> Result<(), DnsError> {
        self.reach(access)?;
        self.lock()
            .entries
            .retain(|e| e.reference != reference || !access.holds(&e.name));
        Ok(())
    }

    async fn list_managed(&self, access: &ZoneAccess) -> Result<Vec<ZoneRecord>, DnsError> {
        self.reach(access)?;
        Ok(self
            .lock()
            .entries
            .iter()
            .filter(|e| e.managed.is_some() && access.holds(&e.name))
            .map(shown)
            .collect())
    }
}

/// The plugin.
#[derive(Default)]
pub struct FakeDnsPlugin {
    fake: OnceLock<Option<Fake>>,
}

impl FakeDnsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for FakeDnsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = cx
            .config()
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_DNS_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            let _ = self.fake.set(None);
            return Ok(());
        }
        // Loopback installations only.
        ever_one_http_api::PublicUrl::loopback_only(cx.resources(), MANIFEST.id, "ONE_DNS_FAKE")?;
        let fake = Fake::shared();
        cx.resources()
            .require::<Resolvers>(MANIFEST.id)?
            .install(Arc::new(fake.clone()))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        if let Some(writers) = cx.resources().get::<DnsWriters>() {
            writers.register(Arc::new(fake.clone()));
        }
        let _ = self.fake.set(Some(fake));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetRecords {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    values: Vec<String>,
    #[serde(default)]
    unavailable: bool,
}

async fn set(State(fake): State<Fake>, Json(body): Json<SetRecords>) -> ApiResult<StatusCode> {
    let kind =
        RecordType::parse(&body.kind).ok_or_else(|| ApiError::invalid("unknown record type"))?;
    let name = normalize(&body.name);
    let mut zone = fake.lock();
    zone.unavailable.retain(|n| n != &name);
    if body.unavailable {
        zone.unavailable.push(name.clone());
    }
    zone.entries
        .retain(|e| !(e.name == name && e.kind == kind && e.managed.is_none()));
    for v in &body.values {
        let reference = zone.reference();
        zone.entries.push(Entry {
            reference,
            name: name.clone(),
            kind,
            value: value_of(kind, v),
            ttl: 300,
            managed: None,
        });
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Under {
    under: String,
}

#[derive(Serialize)]
struct Listed {
    name: String,
    #[serde(rename = "type")]
    kind: &'static str,
    value: String,
    managed: Option<String>,
}

async fn list(State(fake): State<Fake>, Query(q): Query<Under>) -> Json<Vec<Listed>> {
    let under = normalize(&q.under);
    let suffix = format!(".{under}");
    let zone = fake.lock();
    Json(
        zone.entries
            .iter()
            .filter(|e| e.name == under || e.name.ends_with(&suffix))
            .map(|e| Listed {
                name: e.name.clone(),
                kind: e.kind.as_str(),
                value: e.value.clone(),
                managed: e.managed.clone(),
            })
            .collect(),
    )
}

impl HttpSurface for FakeDnsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(Some(fake)) = self.fake.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/records", put(set).get(list))
            .with_state(fake)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "assertions in tests are the point")]
mod tests {
    use ever_one_dns_api::zone::{DnsWriter, Record, Token, ZoneAccess};
    use ever_one_dns_api::{DnsError, RecordType, Resolver};

    use super::Fake;

    /// Switched on through a copy of the resolver slot the server bound to
    /// another plugin, the fake's install is refused and its `init` fails, naming the refusal.
    /// Control: through the provider's copy it starts, and its resolver is the one every copy
    /// reaches.
    #[tokio::test]
    async fn the_fake_starts_only_through_the_providers_copy_of_the_resolver() {
        use ever_one_core::SingleProvider as _;
        use ever_one_dns_api::Resolvers;
        use ever_one_plugin_api::{Plugin as _, PluginContext, Resources};

        let on = serde_json::json!({ "enabled": true });
        let root = Resolvers::new();
        // A loopback installation: elsewhere the fake is refused first.
        let local = ever_one_http_api::PublicUrl("http://localhost:8970".into());
        let theirs = Resources::new()
            .with(root.bound_to("domains").unwrap())
            .with(local.clone());
        let cx = PluginContext::with_resources(super::MANIFEST.id, on.clone(), theirs);
        let failed = super::FakeDnsPlugin::new().init(&cx).await.unwrap_err();
        assert!(failed.to_string().contains("not-the-provider"), "{failed}");
        assert!(root.current().is_none(), "nothing was installed");

        let own = Resources::new()
            .with(root.bound_as_provider("dns-fake").unwrap())
            .with(local);
        let cx = PluginContext::with_resources(super::MANIFEST.id, on, own);
        super::FakeDnsPlugin::new().init(&cx).await.unwrap();
        let current = root.current().map(|r| r.id().to_owned());
        assert_eq!(current.as_deref(), Some("fake"));
    }

    fn access(zone: &str, token: &str) -> ZoneAccess {
        ZoneAccess {
            zone: zone.into(),
            token: Token::new(token),
        }
    }

    #[tokio::test]
    async fn a_written_record_is_tagged_answered_and_removed_by_its_reference() {
        let fake = Fake(std::sync::Arc::default());
        let zone = access("fakewrite.test", "ok");
        let record = Record {
            name: "Shop.FakeWrite.test".into(),
            kind: RecordType::A,
            value: "192.0.2.10".into(),
            ttl: 300,
        };
        let reference = fake.upsert_record(&zone, &record, "dnr_1").await.unwrap();
        assert_eq!(
            fake.upsert_record(&zone, &record, "dnr_1").await.unwrap(),
            reference,
            "the same managed record is updated, not doubled"
        );
        assert_eq!(
            fake.lookup("shop.fakewrite.test", RecordType::A)
                .await
                .unwrap(),
            vec!["192.0.2.10"]
        );
        let managed = fake.list_managed(&zone).await.unwrap();
        assert_eq!(managed.len(), 1);
        assert_eq!(managed[0].managed.as_deref(), Some("dnr_1"));
        fake.delete_record(&zone, &reference).await.unwrap();
        assert_eq!(
            fake.list_managed(&zone).await.unwrap(),
            Vec::<ever_one_dns_api::ZoneRecord>::new()
        );

        let outside = Record {
            name: "shop.other.test".into(),
            ..record
        };
        assert!(matches!(
            fake.upsert_record(&zone, &outside, "dnr_2").await,
            Err(DnsError::Invalid(_))
        ));
        assert!(matches!(
            fake.check(&access("fakewrite.test", super::DENIED_TOKEN))
                .await,
            Err(DnsError::Denied(_))
        ));
    }
}
