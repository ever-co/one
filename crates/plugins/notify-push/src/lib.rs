//! `notify-push` (spec 038 / H17 decision 6): notification channels for push services. Each
//! kind renders a notice in its service's own shape and sends it through
//! `ever_one_outbound::public` (https, public addresses only, no redirects, no proxy, 10 s;
//! decision 4); a self-hosted server on the LAN is reached once the operator lists its range in
//! `notifications.private_hosts`. Credentials are secret fields: sealed at rest, never answered.
//!
//! Kinds: `ntfy`, `gotify`, `pushover`, `apprise`, and `webpush`, one of a person's browsers (a
//! personal channel per device, its subscription keys sealed; [`webpush`]). The
//! plugin registers the kinds into the `NotifyChannels` registry at init when `notifications` is
//! composed; plugin configuration `{"enabled": false}` leaves them out. Routing, retries, rate
//! limits and the delivery log are the `notifications` plugin's.

mod apprise;
mod gotify;
mod ntfy;
mod pushover;
mod send;
pub mod webpush;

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
    id: PluginId::new("notify-push"),
    name: "Push notification channels",
    version: "0.1.0",
    description: "Notification channels for push services, sent through the outbound guard.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["*"],
    env: &[],
    storage: &[],
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Register the kinds (on by default).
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

/// Every kind this plugin provides, reaching what `reach` allows.
fn channels(reach: &Reach) -> Vec<Arc<dyn NotifyChannel>> {
    let reach = || reach.clone();
    vec![
        Arc::new(ntfy::Ntfy { reach: reach() }),
        Arc::new(gotify::Gotify { reach: reach() }),
        Arc::new(pushover::Pushover { reach: reach() }),
        Arc::new(apprise::Apprise { reach: reach() }),
        Arc::new(webpush::WebPush { reach: reach() }),
    ]
}

/// The plugin.
#[derive(Debug, Default)]
pub struct NotifyPushPlugin;

impl NotifyPushPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for NotifyPushPlugin {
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
        // Without `notifications` there is nothing to route to these kinds.
        let Some(registry) = r.get::<NotifyChannels>() else {
            return Ok(());
        };
        let loopback = on_loopback(r.get::<PublicUrl>().as_ref());
        let reach = Reach {
            loopback,
            open: loopback,
            hosts: registry.private_hosts(),
        };
        for channel in channels(&reach) {
            registry.register(channel);
        }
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
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test")]

    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Arc, Mutex, PoisonError};

    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, Uri};
    use axum::response::{IntoResponse, Response};
    use ever_one_notify_api::conformance::{self, Fixture};
    use ever_one_notify_api::{NotifyChannel, NotifyError, ResolvedConfig};
    use serde_json::{Value, json};

    use super::{Reach, Settings, channels, settings, webpush};

    /// Every kind, in registration order.
    const KINDS: [&str; 5] = ["ntfy", "gotify", "pushover", "apprise", "webpush"];

    /// One request the local server received.
    #[derive(Debug, Clone)]
    struct Request {
        path: String,
        headers: BTreeMap<String, String>,
        body: String,
        raw: Vec<u8>,
    }

    impl Request {
        fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or(Value::Null)
        }

        fn form(&self) -> BTreeMap<String, String> {
            url::form_urlencoded::parse(self.body.as_bytes())
                .into_owned()
                .collect()
        }

        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }
    }

    /// The next answer: status, `Retry-After`, body.
    type Next = (u16, Option<String>, Option<String>);

    #[derive(Default)]
    struct Store {
        next: VecDeque<Next>,
        received: Vec<Request>,
    }

    /// A local server shaped like a push service: it records every request and answers with the
    /// queued status and body (200 when none is queued).
    #[derive(Clone)]
    struct Server {
        store: Arc<Mutex<Store>>,
        base: String,
        kind: &'static str,
    }

    async fn answer(
        State(store): State<Arc<Mutex<Store>>>,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
        store.received.push(Request {
            path: uri.path().to_owned(),
            headers: headers
                .iter()
                .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
                .collect(),
            body: String::from_utf8_lossy(&body).into_owned(),
            raw: body.to_vec(),
        });
        let (status, retry_after, body) = store.next.pop_front().unwrap_or((200, None, None));
        let status = StatusCode::from_u16(status).unwrap();
        let body = body.unwrap_or_else(|| r#"{"id":"msg_1","status":1,"request":"req_1"}"#.into());
        match retry_after {
            Some(after) => (status, [("retry-after", after)], body).into_response(),
            None => (status, body).into_response(),
        }
    }

    impl Server {
        async fn start(kind: &'static str) -> Self {
            let store = Arc::new(Mutex::new(Store::default()));
            let app = Router::new().fallback(answer).with_state(store.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            Self { store, base, kind }
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
            self.store.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn last(&self) -> Request {
            self.lock().received.last().cloned().unwrap()
        }

        fn answer_with(&self, status: u16, body: &str) {
            self.lock()
                .next
                .push_back((status, None, Some(body.to_owned())));
        }
    }

    const TOPIC: &str = "planted-topic-7f3a";
    const TOKEN: &str = "planted-token-7f3a";
    const USER_KEY: &str = "planteduserkey7f3aplanteduser0";
    const APP_TOKEN: &str = "plantedapptoken7f3aplantedapp0";
    const URLS: &str = "mailto://ops:planted-pass-7f3a@example.test";

    fn secrets(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// A configuration of `kind` that reaches `base`, its secrets included.
    fn setup(kind: &str, base: &str) -> ResolvedConfig {
        let (config, secrets) = match kind {
            "ntfy" => (
                json!({ "server": base }),
                secrets(&[("topic", TOPIC), ("token", TOKEN)]),
            ),
            "gotify" => (json!({ "server": base }), secrets(&[("token", TOKEN)])),
            "pushover" => (
                json!({ "api_url": base, "sound": "siren" }),
                secrets(&[("user_key", USER_KEY), ("app_token", APP_TOKEN)]),
            ),
            "webpush" => (
                json!({ "endpoint": format!("{base}/push/abc"), "min_severity": "warning" }),
                secrets(&[
                    ("p256dh", webpush::tests::UA_PUBLIC),
                    ("auth", webpush::tests::AUTH),
                ]),
            ),
            _ => (
                json!({ "server": base, "key": "ops", "tag": "oncall" }),
                secrets(&[("username", "planted-user"), ("password", "planted-pass")]),
            ),
        };
        ResolvedConfig { config, secrets }
    }

    impl Fixture for Server {
        /// What a send is handed: for `webpush`, with the installation's VAPID key too.
        fn config(&self) -> ResolvedConfig {
            let config = setup(self.kind, &self.base);
            if self.kind == "webpush" {
                webpush::tests::with_vapid(config)
            } else {
                config
            }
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

    fn kind(name: &str) -> Arc<dyn NotifyChannel> {
        channels(&local())
            .into_iter()
            .find(|c| c.kind() == name)
            .unwrap()
    }

    /// A-H17-2: every kind against a local fixture.
    #[tokio::test]
    async fn every_kind_passes_the_conformance_scenarios() {
        let kinds: Vec<&str> = channels(&local()).iter().map(|c| c.kind()).collect();
        assert_eq!(kinds, KINDS);
        for name in KINDS {
            let server = Server::start(name).await;
            conformance::run(kind(name).as_ref(), &server)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
        }
    }

    /// What each kind's send of the critical sample must look like on the wire.
    fn check_wire(name: &str, request: &Request, sent: &Value) {
        match name {
            "ntfy" => {
                assert_eq!(request.path, "/");
                assert_eq!(
                    request.header("authorization"),
                    Some("Bearer planted-token-7f3a")
                );
                let body = request.json();
                assert_eq!(body["topic"], TOPIC);
                assert_eq!(body["priority"], 5);
                assert_eq!(body["tags"], json!(["rotating_light", "deployments"]));
                assert_eq!(
                    body["click"],
                    "https://app.example.test/projects/shop/deployments/dpl_1"
                );
                assert_eq!(body["title"], sent["title"]);
            }
            "gotify" => {
                assert_eq!(request.path, "/message");
                assert_eq!(request.header("x-gotify-key"), Some(TOKEN));
                assert_eq!(&request.json(), sent);
                assert_eq!(sent["priority"], 8);
            }
            "pushover" => {
                assert_eq!(request.path, "/1/messages.json");
                let form = request.form();
                assert_eq!(form["token"], APP_TOKEN);
                assert_eq!(form["user"], USER_KEY);
                assert_eq!(form["priority"], "2");
                assert_eq!(form["retry"], "60");
                assert_eq!(form["expire"], "3600");
                assert_eq!(form["sound"], "siren");
                assert_eq!(form["title"], sent["title"].as_str().unwrap());
                assert_eq!(form["timestamp"], sent["timestamp"].to_string());
            }
            "webpush" => {
                assert_eq!(request.path, "/push/abc");
                assert_eq!(request.header("content-encoding"), Some("aes128gcm"));
                assert_eq!(
                    request.header("content-type"),
                    Some("application/octet-stream")
                );
                assert_eq!(request.header("ttl"), Some("86400"));
                assert_eq!(request.header("urgency"), Some("high"));
                assert!(
                    request
                        .header("authorization")
                        .is_some_and(|a| a.starts_with("vapid t=") && a.contains(", k=B"))
                );
                let plain = webpush::browser::decrypt(
                    &request.raw,
                    webpush::tests::UA_PRIVATE,
                    webpush::tests::AUTH,
                )
                .unwrap();
                let got: Value = serde_json::from_slice(&plain).unwrap();
                assert_eq!(&got, sent);
                assert!(!request.body.contains("shop"), "the body is encrypted");
            }
            _ => {
                assert_eq!(request.path, "/notify/ops");
                assert_eq!(
                    request.header("authorization"),
                    Some(super::send::basic("planted-user", "planted-pass").as_str())
                );
                let body = request.json();
                assert_eq!(body["type"], "failure");
                assert_eq!(body["tag"], "oncall");
                assert_eq!(body["body"], sent["body"]);
            }
        }
    }

    #[tokio::test]
    async fn sends_carry_the_rendered_body_and_the_settings() {
        let notice = &conformance::samples()[3];
        let cx = conformance::render_cx();
        for name in KINDS {
            let channel = kind(name);
            let server = Server::start(name).await;
            let payload = channel.render(notice, &cx);
            channel
                .send(&payload, &server.config(), "dlv_1")
                .await
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            check_wire(name, &server.last(), &payload.body);
        }
    }

    #[tokio::test]
    async fn ntfy_takes_basic_credentials_and_apprise_takes_urls() {
        let cx = conformance::render_cx();
        let notice = &conformance::samples()[0];
        let server = Server::start("ntfy").await;
        let config = ResolvedConfig {
            config: json!({ "server": server.base }),
            secrets: secrets(&[("topic", TOPIC), ("username", "ops"), ("password", "pw")]),
        };
        let ntfy = kind("ntfy");
        ntfy.validate(&config).unwrap();
        ntfy.send(&ntfy.render(notice, &cx), &config, "dlv_b")
            .await
            .unwrap();
        assert_eq!(
            server.last().header("authorization"),
            Some("Basic b3BzOnB3")
        );

        let server = Server::start("apprise").await;
        let config = ResolvedConfig {
            config: json!({ "server": server.base }),
            secrets: secrets(&[("urls", URLS)]),
        };
        let apprise = kind("apprise");
        apprise.validate(&config).unwrap();
        apprise
            .send(&apprise.render(notice, &cx), &config, "dlv_u")
            .await
            .unwrap();
        let last = server.last();
        assert_eq!(last.path, "/notify/");
        assert_eq!(last.json()["urls"], URLS);
        assert_eq!(last.header("authorization"), None);
    }

    #[tokio::test]
    async fn answers_in_the_body_are_read() {
        let cx = conformance::render_cx();
        let notice = &conformance::samples()[3];
        let pushover = kind("pushover");
        let payload = pushover.render(notice, &cx);
        let server = Server::start("pushover").await;
        server.answer_with(
            400,
            r#"{"user":"invalid","errors":["user identifier is invalid"],"status":0}"#,
        );
        assert_eq!(
            pushover.send(&payload, &server.config(), "dlv_p").await,
            Err(NotifyError::Unauthorized)
        );
        server.answer_with(400, r#"{"message":"cannot be blank","status":0}"#);
        assert!(matches!(
            pushover.send(&payload, &server.config(), "dlv_p").await,
            Err(NotifyError::Permanent(_))
        ));
        server.answer_with(200, r#"{"status":1,"request":"req_9","receipt":"rcpt_9"}"#);
        let sent = pushover
            .send(&payload, &server.config(), "dlv_p")
            .await
            .unwrap();
        assert_eq!(sent.provider_ref.as_deref(), Some("rcpt_9"));

        let apprise = kind("apprise");
        let server = Server::start("apprise").await;
        server.answer_with(424, "{}");
        assert!(matches!(
            apprise
                .send(&apprise.render(notice, &cx), &server.config(), "dlv_a")
                .await,
            Err(NotifyError::Permanent(_))
        ));

        let gotify = kind("gotify");
        let server = Server::start("gotify").await;
        server.answer_with(200, r#"{"id":25,"appid":5}"#);
        let sent = gotify
            .send(&gotify.render(notice, &cx), &server.config(), "dlv_g")
            .await
            .unwrap();
        assert_eq!(sent.provider_ref.as_deref(), Some("25"));
    }

    /// A-H17-5's control for push servers: a public installation refuses a LAN server until the
    /// operator lists its range; then the same channel reaches it.
    #[tokio::test]
    async fn an_allow_listed_range_reaches_a_lan_server() {
        let server = Server::start("gotify").await;
        let reach = Reach::default();
        let channel = channels(&reach)
            .into_iter()
            .find(|c| c.kind() == "gotify")
            .unwrap();
        let config = server.config();
        let payload = channel.render(&conformance::samples()[3], &conformance::render_cx());
        assert!(channel.validate(&config).is_err());
        assert!(matches!(
            channel.send(&payload, &config, "dlv_lan").await,
            Err(NotifyError::Permanent(_))
        ));
        assert_eq!(server.received(), 0);
        reach.hosts.set(vec!["127.0.0.1/32".into()]).unwrap();
        channel.validate(&config).unwrap();
        channel.send(&payload, &config, "dlv_lan").await.unwrap();
        assert_eq!(server.received(), 1);
    }

    #[test]
    fn public_installations_refuse_local_and_plain_http_servers() {
        for channel in channels(&Reach::default()) {
            let name = channel.kind();
            for base in [
                "http://push.example.test",
                "https://127.0.0.1",
                "https://10.1.2.3",
                "https://[::1]",
                "https://169.254.169.254",
            ] {
                assert!(
                    channel.validate(&setup(name, base)).is_err(),
                    "{name} {base}"
                );
            }
            channel
                .validate(&setup(name, "https://push.example.test"))
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                channel.validate(&ResolvedConfig::default()).is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn every_credential_is_a_secret_field() {
        for channel in channels(&local()) {
            let config = setup(channel.kind(), "https://push.example.test");
            for key in config.secrets.keys() {
                assert!(
                    channel.secret_fields().contains(&key.as_str()),
                    "{}: `{key}` is not declared secret",
                    channel.kind()
                );
            }
            for key in channel.secret_fields() {
                assert!(
                    config.config.get(*key).is_none(),
                    "{}: `{key}` is in the plain configuration",
                    channel.kind()
                );
            }
        }
    }

    #[test]
    fn bad_settings_are_refused() {
        let base = "https://push.example.test";
        let with_secret = |name: &str, key: &str, value: &str| {
            let mut config = setup(name, base);
            config.secrets.insert(key.into(), value.into());
            kind(name).validate(&config)
        };
        let with_plain = |name: &str, key: &str, value: Value| {
            let mut config = setup(name, base);
            config.config[key] = value;
            kind(name).validate(&config)
        };
        assert!(with_secret("ntfy", "topic", "a b").is_err());
        assert!(
            with_secret("ntfy", "username", "ops").is_err(),
            "a token and a user name at once"
        );
        assert!(with_secret("gotify", "token", "short").is_err());
        assert!(with_secret("pushover", "user_key", "too-short").is_err());
        assert!(with_plain("pushover", "sound", json!("a b")).is_err());
        assert!(with_plain("apprise", "key", json!("a/b")).is_err());
        assert!(
            with_secret("apprise", "urls", URLS).is_err(),
            "a key and URLs at once"
        );
        let mut half = setup("apprise", base);
        half.secrets.remove("password");
        assert!(kind("apprise").validate(&half).is_err());
    }

    /// Every kind's rendering of the sample notices and their digest, against
    /// `tests/goldens/<kind>.json` (`UPDATE_GOLDEN=1 cargo test -p ever-one-plugin-notify-push`
    /// rewrites them).
    #[test]
    fn renders_match_the_goldens() {
        let cx = conformance::render_cx();
        let notices = conformance::samples();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/goldens");
        let update = std::env::var("UPDATE_GOLDEN").is_ok_and(|v| v == "1");
        let mut stale = Vec::new();
        for channel in channels(&local()) {
            let rendered = json!({
                "notices": notices.iter().map(|n| channel.render(n, &cx)).collect::<Vec<_>>(),
                "digest": channel.render_digest(&notices, &cx),
            });
            let path = dir.join(format!("{}.json", channel.kind()));
            if update {
                std::fs::create_dir_all(&dir).unwrap();
                let mut text = serde_json::to_string_pretty(&rendered).unwrap();
                text.push('\n');
                std::fs::write(&path, text).unwrap();
                continue;
            }
            let golden: Value = std::fs::read_to_string(&path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(Value::Null);
            if golden != rendered {
                stale.push(channel.kind());
            }
        }
        assert!(
            stale.is_empty(),
            "the goldens of {stale:?} are stale (UPDATE_GOLDEN=1 cargo test -p ever-one-plugin-notify-push)"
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
