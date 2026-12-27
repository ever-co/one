//! `notify-paging` (spec 038 / H17 decision 6): a paging channel over the Events API v2
//! (`trigger`, `acknowledge`, `resolve`). On-call rotations are not built (decision 26): the
//! channel hands notices to an external paging service, which pages whoever is on call. Events go
//! through `ever_one_outbound::public` (decision 4); the routing key is a secret field.
//!
//! The plugin registers the kind `paging` into the `NotifyChannels` registry at init when
//! `notifications` is composed; plugin configuration `{"enabled": false}` leaves it out.

mod events;
mod send;

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_http_api::PublicUrl;
use ever_one_notify_api::{NotifyChannel, NotifyChannels};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::Value;

use crate::send::Reach;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("notify-paging"),
    name: "Paging notification channel",
    version: "0.1.0",
    description: "A notification channel for paging services (Events API v2), sent through the outbound guard.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["*"],
    env: &[],
    storage: &[],
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Register the kind (on by default).
    enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// The kind this plugin provides, reaching what `reach` allows.
fn channel(reach: &Reach) -> Arc<dyn NotifyChannel> {
    Arc::new(events::Paging {
        reach: reach.clone(),
    })
}

/// The plugin.
#[derive(Debug, Default)]
pub struct NotifyPagingPlugin;

impl NotifyPagingPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for NotifyPagingPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        if !settings(cx.config())?.enabled {
            return Ok(());
        }
        let r = cx.resources();
        // Without `notifications` there is nothing to route to this kind.
        let Some(registry) = r.get::<NotifyChannels>() else {
            return Ok(());
        };
        let loopback = on_loopback(r.get::<PublicUrl>().as_ref());
        registry.register(channel(&Reach {
            loopback,
            open: loopback,
            hosts: registry.private_hosts(),
        }));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

/// Whether the installation answers on loopback, by its own rule of "this machine"
/// (`PublicUrl::is_loopback`): a user name in front of the host is not loopback, so
/// `http://localhost:80@evil.example.com` is not.
fn on_loopback(public_url: Option<&PublicUrl>) -> bool {
    public_url.is_some_and(PublicUrl::is_loopback)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]

    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Arc, Mutex, PoisonError};

    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{StatusCode, Uri};
    use axum::response::{IntoResponse, Response};
    use ever_one_notify_api::conformance::{self, Fixture};
    use ever_one_notify_api::{ACKNOWLEDGED_EVENT, NotifyError, ResolvedConfig};
    use serde_json::{Value, json};

    use super::{Reach, Settings, channel, settings};

    /// One request the local server received: its path and JSON body.
    type Request = (String, Value);

    /// The next answer: status, `Retry-After`, body.
    type Next = (u16, Option<String>, Option<String>);

    #[derive(Default)]
    struct Store {
        next: VecDeque<Next>,
        received: Vec<Request>,
    }

    /// A local server shaped like an Events API v2 endpoint.
    #[derive(Clone)]
    struct Server {
        store: Arc<Mutex<Store>>,
        base: String,
    }

    async fn answer(State(store): State<Arc<Mutex<Store>>>, uri: Uri, body: Bytes) -> Response {
        let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
        let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let key = json["dedup_key"].clone();
        store.received.push((uri.path().to_owned(), json));
        let (status, retry_after, body) = store.next.pop_front().unwrap_or((202, None, None));
        let status = StatusCode::from_u16(status).unwrap();
        let body = body.unwrap_or_else(|| {
            json!({ "status": "success", "message": "Event processed", "dedup_key": key })
                .to_string()
        });
        match retry_after {
            Some(after) => (status, [("retry-after", after)], body).into_response(),
            None => (status, body).into_response(),
        }
    }

    impl Server {
        async fn start() -> Self {
            let store = Arc::new(Mutex::new(Store::default()));
            let app = Router::new().fallback(answer).with_state(store.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            Self { store, base }
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
            self.store.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn last(&self) -> Request {
            self.lock().received.last().cloned().unwrap()
        }
    }

    const KEY: &str = "plantedroutingkey7f3aplantedkey0";

    fn setup(base: &str) -> ResolvedConfig {
        ResolvedConfig {
            config: json!({ "endpoint": format!("{base}/v2/enqueue") }),
            secrets: BTreeMap::from([("routing_key".to_owned(), KEY.to_owned())]),
        }
    }

    impl Fixture for Server {
        fn config(&self) -> ResolvedConfig {
            setup(&self.base)
        }
        fn answer_next(&self, status: u16, retry_after: Option<&str>) {
            self.lock()
                .next
                .push_back((status, retry_after.map(str::to_owned), None));
        }
        fn received(&self) -> usize {
            self.lock().received.len()
        }
    }

    fn local() -> Reach {
        Reach {
            loopback: true,
            open: true,
            ..Reach::default()
        }
    }

    /// A-H17-2 against a local Events API fixture.
    #[tokio::test]
    async fn the_channel_passes_the_conformance_scenarios() {
        let server = Server::start().await;
        let paging = channel(&local());
        assert_eq!(paging.kind(), "paging");
        assert!(paging.tracks_conditions());
        conformance::run(paging.as_ref(), &server)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
    }

    /// A condition's opening triggers, its acknowledgement acknowledges and its resolution
    /// resolves, all under the dedupe key they share; the routing key is added at the send.
    #[tokio::test]
    async fn a_condition_triggers_then_is_acknowledged_then_resolved() {
        let server = Server::start().await;
        let paging = channel(&local());
        let cx = conformance::render_cx();
        let samples = conformance::samples();
        let opened = &samples[2];
        assert_eq!(opened.event_type, "alert.firing");
        let mut acknowledged = opened.clone();
        acknowledged.id = "ntc_ack".into();
        acknowledged.event_type = ACKNOWLEDGED_EVENT.into();
        let resolved = &samples[4];
        assert_eq!(resolved.dedupe_key, "ws_1:alert.resolved:res_1");
        let mut resolved = resolved.clone();
        resolved.dedupe_key = opened.dedupe_key.clone();
        let mut sent = Vec::new();
        for notice in [opened, &acknowledged, &resolved] {
            let payload = paging.render(notice, &cx);
            let answer = paging
                .send(&payload, &server.config(), "dlv_1")
                .await
                .unwrap();
            assert_eq!(answer.status, Some(202));
            assert_eq!(
                answer.provider_ref.as_deref(),
                Some(opened.dedupe_key.as_str())
            );
            let (path, body) = server.last();
            assert_eq!(path, "/v2/enqueue");
            assert_eq!(body["routing_key"], KEY);
            assert_eq!(body["dedup_key"], opened.dedupe_key.as_str());
            assert!(payload.body.get("routing_key").is_none());
            sent.push(body["event_action"].as_str().unwrap().to_owned());
        }
        assert_eq!(sent, ["trigger", "acknowledge", "resolve"]);
        let trigger = paging.render(opened, &cx).body;
        assert_eq!(trigger["payload"]["severity"], "warning");
        assert_eq!(trigger["payload"]["source"], "res_1");
        assert_eq!(trigger["payload"]["group"], "prj_1");
        assert_eq!(trigger["payload"]["class"], "alert.firing");
        assert_eq!(trigger["payload"]["timestamp"], "2026-11-23T10:00:00Z");
        assert_eq!(trigger["payload"]["custom_details"]["Project"], "shop");
        assert_eq!(
            trigger["links"][0]["href"],
            "https://app.example.test/projects/shop/deployments/dpl_1"
        );
        assert_eq!(trigger["client_url"], "https://app.example.test");
        assert!(
            paging
                .render(&acknowledged, &cx)
                .text
                .starts_with("Acknowledged: ")
        );
    }

    #[tokio::test]
    async fn a_refused_event_is_permanent() {
        let server = Server::start().await;
        server.lock().next.push_back((
            400,
            None,
            Some(r#"{"status":"invalid event","message":"Event object is invalid"}"#.into()),
        ));
        let paging = channel(&local());
        let payload = paging.render(&conformance::samples()[3], &conformance::render_cx());
        assert!(matches!(
            paging.send(&payload, &server.config(), "dlv_x").await,
            Err(NotifyError::Permanent(_))
        ));
    }

    #[test]
    fn public_installations_refuse_local_endpoints_and_bad_keys() {
        let paging = channel(&Reach::default());
        for base in [
            "http://events.example.test",
            "https://127.0.0.1",
            "https://10.0.0.1",
        ] {
            assert!(paging.validate(&setup(base)).is_err(), "{base}");
        }
        paging
            .validate(&setup("https://events.example.test"))
            .unwrap();
        let mut short = setup("https://events.example.test");
        short.secrets.insert("routing_key".into(), "short".into());
        assert!(paging.validate(&short).is_err());
        assert!(paging.validate(&ResolvedConfig::default()).is_err());
        assert_eq!(paging.secret_fields(), ["routing_key"]);
    }

    /// The renders of the sample notices and a digest, against `tests/goldens/paging.json`
    /// (`UPDATE_GOLDEN=1 cargo test -p ever-one-plugin-notify-paging` rewrites it).
    #[test]
    fn renders_match_the_golden() {
        let cx = conformance::render_cx();
        let notices = conformance::samples();
        let paging = channel(&local());
        let rendered = json!({
            "notices": notices.iter().map(|n| paging.render(n, &cx)).collect::<Vec<_>>(),
            "digest": paging.render_digest(&notices, &cx),
        });
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/goldens/paging.json");
        if std::env::var("UPDATE_GOLDEN").is_ok_and(|v| v == "1") {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut text = serde_json::to_string_pretty(&rendered).unwrap();
            text.push('\n');
            std::fs::write(&path, text).unwrap();
            return;
        }
        let golden: Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        assert_eq!(
            golden, rendered,
            "the golden is stale (UPDATE_GOLDEN=1 cargo test -p ever-one-plugin-notify-paging)"
        );
    }

    #[test]
    fn settings_default_on_and_refuse_unknown_fields() {
        assert!(settings(&Value::Null).unwrap().enabled);
        assert!(!settings(&json!({ "enabled": false })).unwrap().enabled);
        assert!(settings(&json!({ "enable": true })).is_err());
        assert!(Settings::default().enabled);
    }

    /// The installation's own rule of "this machine" (`PublicUrl::is_loopback`)
    /// decides what this plugin's loopback branch unlocks. A user name in front of the host is not
    /// loopback (`http://localhost:80@evil.example.com` is `evil.example.com`); any `127/8`
    /// address and a `.localhost` name are.
    #[test]
    fn only_a_loopback_installation_is_on_loopback() {
        assert!(!super::on_loopback(None));
        for (public_url, loopback) in [
            ("http://localhost:80@evil.example.com", false),
            ("http://admin@localhost", false),
            ("http://localhost.evil.example.com", false),
            ("https://one.example.com", false),
            ("http://localhost:8970", true),
            ("http://127.0.0.2:8970", true),
            ("http://one.localhost:8970", true),
        ] {
            let url = ever_one_http_api::PublicUrl(public_url.into());
            assert_eq!(super::on_loopback(Some(&url)), loopback, "{public_url}");
        }
    }
}
