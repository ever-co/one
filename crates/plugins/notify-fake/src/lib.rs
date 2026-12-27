//! `notify-fake` (spec 038 / H17): a notification channel of kind `fake` that keeps what it is sent
//! in memory, for end-to-end tests and offline development. It is opt-in: plugin configuration
//! `{"enabled": true}` or `ONE_NOTIFY_FAKE=1`.
//!
//! A channel's configuration may name a fault profile (`fault`: `rate_limited`, `unavailable`,
//! `unauthorized`, `gone`, `timeout`) that every send answers with, so the delivery path's retries,
//! failing and disabling can be driven end to end. Tests read what arrived with
//! [`FakeChannel::shared`] and [`FakeChannel::received`].
//!
//! A second kind, `fake_paging` ([`FakePager`]), is the same fake for a destination that tracks
//! conditions itself (a paging service): the router sends it each notice alone and tells it of
//! acknowledgements.
//!
//! Enabled, it also declares [`TEST_EVENTS`] in the event catalogue: a condition and its
//! resolution and a plain warning, told apart by `subject`, for tests of routing and noise control
//! before the producers of such events are built.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use ever_one_notify_api::{
    EventSpec, Notice, NotifyChannel, NotifyChannels, NotifyError, NotifyEvents, Payload, RenderCx,
    ResolvedConfig, Sent, Severity, http, render,
};
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginId, PluginManifest, PluginResult, Registrar, Registration,
};
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("notify-fake"),
    name: "Fake notification channel",
    version: "0.1.0",
    description: "An in-memory notification channel for tests and offline development (opt-in).",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_NOTIFY_FAKE"],
    storage: &[],
};

/// The fault profiles a channel may name, and the status each answers with.
const FAULTS: [(&str, u16); 5] = [
    ("rate_limited", 429),
    ("unavailable", 503),
    ("unauthorized", 401),
    ("gone", 410),
    ("timeout", 504),
];

/// One send the fake received.
#[derive(Debug, Clone, PartialEq)]
pub struct Received {
    /// The delivery's idempotency key.
    pub key: String,
    /// The channel's `label` (to tell channels apart in a test).
    pub label: Option<String>,
    /// What was sent.
    pub payload: Payload,
    /// The status it answered.
    pub status: u16,
    /// When it arrived (A-H17-14's load test measures sends by it).
    pub at: SystemTime,
}

#[derive(Default)]
struct Store {
    received: Vec<Received>,
    next: VecDeque<(u16, Option<String>)>,
}

/// The fake channel. Every instance shares one store (the process's), as the plugin and the tests
/// that read it are in one process.
#[derive(Clone)]
pub struct FakeChannel(Arc<Mutex<Store>>);

impl std::fmt::Debug for FakeChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeChannel").finish_non_exhaustive()
    }
}

impl FakeChannel {
    /// The process's fake.
    #[must_use]
    pub fn shared() -> Self {
        static STORE: OnceLock<Arc<Mutex<Store>>> = OnceLock::new();
        Self(STORE.get_or_init(Arc::default).clone())
    }

    /// A fake with a store of its own (unit tests).
    #[must_use]
    pub fn isolated() -> Self {
        Self(Arc::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Everything received, oldest first (every attempt, accepted or not).
    #[must_use]
    pub fn received(&self) -> Vec<Received> {
        self.lock().received.clone()
    }

    /// What channels labelled `label` received.
    #[must_use]
    pub fn received_by(&self, label: &str) -> Vec<Received> {
        self.lock()
            .received
            .iter()
            .filter(|r| r.label.as_deref() == Some(label))
            .cloned()
            .collect()
    }

    /// Answers the next send with `status` (and `Retry-After`), whatever the profile says.
    pub fn answer_next(&self, status: u16, retry_after: Option<&str>) {
        self.lock()
            .next
            .push_back((status, retry_after.map(str::to_owned)));
    }
}

fn severity_word(notice: &Notice) -> &'static str {
    notice.severity.as_str()
}

#[async_trait]
impl NotifyChannel for FakeChannel {
    fn kind(&self) -> &'static str {
        "fake"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "label": { "type": "string", "maxLength": 64 },
                "fault": { "type": "string", "enum": FAULTS.map(|(name, _)| name) },
                "token": { "type": "string", "description": "A secret the fake checks nothing with." }
            },
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["token"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        match config.text("fault") {
            Some(fault) if !FAULTS.iter().any(|(name, _)| *name == fault) => {
                Err(format!("`{fault}` is not a fault profile"))
            }
            _ => Ok(()),
        }
    }

    fn render(&self, notice: &Notice, _cx: &RenderCx) -> Payload {
        Payload {
            body: json!({
                "event_type": notice.event_type,
                "severity": severity_word(notice),
                "state": notice.state.as_str(),
                "title": notice.title,
                "summary": notice.summary,
                "fields": notice.fields,
                "links": notice.links,
            }),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let items: Vec<Value> = notices.iter().map(|n| self.render(n, cx).body).collect();
        let text = notices
            .iter()
            .map(|n| format!("[{}] {}", severity_word(n), n.title))
            .collect::<Vec<_>>()
            .join("\n");
        Payload {
            body: json!({ "digest": items }),
            text,
        }
    }

    async fn send(
        &self,
        payload: &Payload,
        config: &ResolvedConfig,
        idempotency_key: &str,
    ) -> Result<Sent, NotifyError> {
        let (status, retry_after) = {
            let mut store = self.lock();
            store.next.pop_front().unwrap_or_else(|| {
                let fault = config.text("fault");
                (
                    FAULTS
                        .iter()
                        .find(|(name, _)| Some(*name) == fault)
                        .map_or(200, |(_, status)| *status),
                    None,
                )
            })
        };
        self.lock().received.push(Received {
            key: idempotency_key.to_owned(),
            label: config.text("label").map(str::to_owned),
            payload: payload.clone(),
            status,
            at: SystemTime::now(),
        });
        http::classify(status, retry_after.as_deref())?;
        Ok(Sent {
            status: Some(status),
            provider_ref: Some(idempotency_key.to_owned()),
        })
    }
}

/// The fake as a destination that tracks conditions (kind `fake_paging`): what it is sent lands in
/// the same store as the `fake` kind's.
#[derive(Debug, Clone)]
pub struct FakePager(pub FakeChannel);

#[async_trait]
impl NotifyChannel for FakePager {
    fn kind(&self) -> &'static str {
        "fake_paging"
    }

    fn config_schema(&self) -> Value {
        self.0.config_schema()
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        self.0.secret_fields()
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        self.0.validate(config)
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        self.0.render(notice, cx)
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        self.0.render_digest(notices, cx)
    }

    async fn send(
        &self,
        payload: &Payload,
        config: &ResolvedConfig,
        idempotency_key: &str,
    ) -> Result<Sent, NotifyError> {
        self.0.send(payload, config, idempotency_key).await
    }

    fn tracks_conditions(&self) -> bool {
        true
    }
}

/// The event types declared when the plugin is enabled: `fake.down` opens a condition that
/// `fake.up` resolves, `fake.notice` is a plain warning; each is told apart by `subject`.
pub const TEST_EVENTS: [EventSpec; 3] = [
    EventSpec {
        event_type: "fake.down",
        category: "fake",
        default_severity: Severity::Critical,
        production_severity: None,
        severity_field: None,
        title: "{subject} is down",
        summary: "",
        link: None,
        fields: &[("subject", "Subject")],
        default_on: false,
        resolved_by: Some("fake.up"),
        dedupe_by: &["subject"],
        quiet_when: None,
        read_permission: None,
    },
    EventSpec {
        event_type: "fake.up",
        category: "fake",
        default_severity: Severity::Success,
        production_severity: None,
        severity_field: None,
        title: "{subject} is up",
        summary: "",
        link: None,
        fields: &[("subject", "Subject")],
        default_on: false,
        resolved_by: None,
        dedupe_by: &["subject"],
        quiet_when: None,
        read_permission: None,
    },
    EventSpec {
        event_type: "fake.notice",
        category: "fake",
        default_severity: Severity::Warning,
        production_severity: None,
        severity_field: None,
        title: "{subject} needs a look",
        summary: "",
        link: None,
        fields: &[("subject", "Subject")],
        default_on: false,
        resolved_by: None,
        dedupe_by: &["subject"],
        quiet_when: None,
        read_permission: None,
    },
];

/// The plugin: registers the fake channel and [`TEST_EVENTS`] when enabled.
#[derive(Debug, Default)]
pub struct NotifyFakePlugin;

impl NotifyFakePlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for NotifyFakePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = cx
            .config()
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_NOTIFY_FAKE")
                .is_ok_and(|v| v == "1");
        if enabled {
            // Loopback installations only.
            ever_one_http_api::PublicUrl::loopback_only(
                cx.resources(),
                MANIFEST.id,
                "ONE_NOTIFY_FAKE",
            )?;
            let channels = cx.resources().require::<NotifyChannels>(MANIFEST.id)?;
            channels.register(Arc::new(FakeChannel::shared()));
            channels.register(Arc::new(FakePager(FakeChannel::shared())));
            let events = cx.resources().require::<NotifyEvents>(MANIFEST.id)?;
            for spec in TEST_EVENTS {
                events.register(spec).map_err(|e| {
                    ever_one_plugin_api::PluginError::config(MANIFEST.id, e.to_string())
                })?;
            }
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]

    use ever_one_notify_api::conformance::{self, Fixture};
    use ever_one_notify_api::{NotifyChannel, NotifyError, ResolvedConfig};
    use serde_json::json;

    use super::{FakeChannel, FakePager};

    struct Fake(FakeChannel);

    impl Fixture for Fake {
        fn config(&self) -> ResolvedConfig {
            ResolvedConfig {
                config: json!({ "label": "conformance" }),
                secrets: [("token".to_owned(), "fake-secret-token-1234".to_owned())].into(),
            }
        }
        fn answer_next(&self, status: u16, retry_after: Option<&str>) {
            self.0.answer_next(status, retry_after);
        }
        fn received(&self) -> usize {
            self.0.received().len()
        }
    }

    #[tokio::test]
    async fn the_fake_passes_the_conformance_scenarios() {
        let fake = FakeChannel::isolated();
        conformance::run(&fake, &Fake(fake.clone())).await.unwrap();
        assert!(fake.received_by("conformance").len() >= 7);
    }

    #[tokio::test]
    async fn the_pager_passes_them_too_and_tracks_conditions() {
        let fake = FakeChannel::isolated();
        let pager = FakePager(fake.clone());
        conformance::run(&pager, &Fake(fake.clone())).await.unwrap();
        assert!(pager.tracks_conditions());
        assert!(!fake.tracks_conditions());
        let body = pager
            .render(&conformance::samples()[4], &conformance::render_cx())
            .body;
        assert_eq!(body["state"], "resolved");
    }

    #[tokio::test]
    async fn a_fault_profile_answers_every_send() {
        let fake = FakeChannel::isolated();
        let config = ResolvedConfig {
            config: json!({ "fault": "unauthorized" }),
            ..ResolvedConfig::default()
        };
        let payload = fake.render(&conformance::samples()[0], &conformance::render_cx());
        assert_eq!(
            fake.send(&payload, &config, "k").await,
            Err(NotifyError::Unauthorized)
        );
        let bad = ResolvedConfig {
            config: json!({ "fault": "melted" }),
            ..ResolvedConfig::default()
        };
        assert!(fake.validate(&bad).is_err());
    }
}
