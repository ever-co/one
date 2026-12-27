//! `notify-chat` (spec 038 / H17 decision 6): notification channels for team chat. Each kind
//! renders a notice in its service's own shape and sends it through `ever_one_outbound::public`
//! (https, public addresses only, no redirects, no proxy, 10 s; decision 4). The destination URL or
//! token is the credential, so it is a secret field: sealed at rest, never answered.
//!
//! Kinds: `slack`, `mattermost`, `rocketchat`, `discord`, `teams`, `googlechat`, `lark`, `zulip`,
//! `matrix`, `telegram`. The plugin registers them into
//! the `NotifyChannels` registry at init when `notifications` is composed; plugin configuration
//! `{"enabled": false}` leaves them out. Routing, retries, rate limits and the delivery log are
//! the `notifications` plugin's.

mod compat;
mod discord;
mod googlechat;
mod lark;
mod matrix;
mod send;
mod slack;
mod teams;
mod telegram;
mod zulip;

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

use crate::compat::{Flavour, SlackCompatible};
use crate::send::Reach;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("notify-chat"),
    name: "Chat notification channels",
    version: "0.1.0",
    description: "Notification channels for team chat services, sent through the outbound guard.",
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
        Arc::new(slack::Slack { reach: reach() }),
        Arc::new(SlackCompatible {
            flavour: Flavour::Mattermost,
            reach: reach(),
        }),
        Arc::new(SlackCompatible {
            flavour: Flavour::RocketChat,
            reach: reach(),
        }),
        Arc::new(discord::Discord { reach: reach() }),
        Arc::new(teams::Teams { reach: reach() }),
        Arc::new(googlechat::GoogleChat { reach: reach() }),
        Arc::new(lark::Lark { reach: reach() }),
        Arc::new(zulip::Zulip { reach: reach() }),
        Arc::new(matrix::Matrix { reach: reach() }),
        Arc::new(telegram::Telegram { reach: reach() }),
    ]
}

/// The plugin.
#[derive(Debug, Default)]
pub struct NotifyChatPlugin;

impl NotifyChatPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for NotifyChatPlugin {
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

    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::{RawQuery, State};
    use axum::http::{HeaderMap, Method, StatusCode, Uri};
    use axum::response::{IntoResponse, Response};
    use base64::Engine as _;
    use ever_one_notify_api::conformance::{self, Fixture};
    use ever_one_notify_api::{NotifyChannel, NotifyError, ResolvedConfig};
    use serde_json::{Value, json};

    use super::{Reach, Settings, channels, settings};

    /// Every kind, in registration order.
    const KINDS: [&str; 10] = [
        "slack",
        "mattermost",
        "rocketchat",
        "discord",
        "teams",
        "googlechat",
        "lark",
        "zulip",
        "matrix",
        "telegram",
    ];

    /// One request the local server received.
    #[derive(Debug, Clone)]
    struct Request {
        method: Method,
        path: String,
        query: Option<String>,
        authorization: Option<String>,
        body: String,
    }

    impl Request {
        fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or(Value::Null)
        }
    }

    /// The next answer: status, `Retry-After`, body.
    type Next = (u16, Option<String>, Option<String>);

    #[derive(Default)]
    struct Store {
        next: VecDeque<Next>,
        received: Vec<Request>,
    }

    /// A local server shaped like a chat service: it records every request and answers with the
    /// queued status and body (200 when none is queued).
    #[derive(Clone)]
    struct Server {
        store: Arc<Mutex<Store>>,
        base: String,
        kind: &'static str,
    }

    async fn answer(
        State(store): State<Arc<Mutex<Store>>>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        RawQuery(query): RawQuery,
        body: Bytes,
    ) -> Response {
        let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
        store.received.push(Request {
            method,
            path: uri.path().to_owned(),
            query,
            authorization: headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            body: String::from_utf8_lossy(&body).into_owned(),
        });
        let (status, retry_after, body) = store.next.pop_front().unwrap_or((200, None, None));
        let status = StatusCode::from_u16(status).unwrap();
        let body = body.unwrap_or_else(|| "{}".to_owned());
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

    /// The webhook path every URL-configured fixture uses (the credential is planted in it).
    const HOOK: &str = "/hooks/T0001/B0002/planted-credential-7f3a";
    const BOT_TOKEN: &str = "123456:planted-bot-token-ABCDEFGHIJ";

    /// A configuration of `kind` that reaches `base`, its secrets included.
    fn setup(kind: &str, base: &str) -> ResolvedConfig {
        let secrets = |pairs: &[(&str, String)]| {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect()
        };
        let url = format!("{base}{HOOK}");
        let (config, secrets) = match kind {
            "mattermost" | "rocketchat" => (
                json!({ "channel": "#deploys", "username": "Ever One" }),
                secrets(&[("url", url)]),
            ),
            "discord" => (
                json!({ "thread_id": "1234567890" }),
                secrets(&[("url", url)]),
            ),
            "lark" => (
                json!({}),
                secrets(&[("url", url), ("secret", "planted-signing-secret".into())]),
            ),
            "zulip" => (
                json!({ "site": base, "bot_email": "bot@example.test", "stream": "deploys" }),
                secrets(&[("api_key", "planted-api-key-7f3a".into())]),
            ),
            "matrix" => (
                json!({ "homeserver": base, "room_id": "!room:example.test" }),
                secrets(&[("access_token", "planted-access-token-7f3a".into())]),
            ),
            "telegram" => (
                json!({
                    "chat_id": "-1001234567890",
                    "topics": { "deployments": 7 },
                    "api_url": base,
                }),
                secrets(&[("token", BOT_TOKEN.into())]),
            ),
            _ => (json!({}), secrets(&[("url", url)])),
        };
        ResolvedConfig { config, secrets }
    }

    impl Fixture for Server {
        fn config(&self) -> ResolvedConfig {
            setup(self.kind, &self.base)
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

    /// What each kind's send must look like on the wire.
    fn check_wire(name: &str, request: &Request, sent: &Value) {
        let body = request.json();
        match name {
            "mattermost" | "rocketchat" => {
                assert_eq!(request.path, HOOK);
                assert_eq!(body["channel"], "#deploys");
                let field = if name == "mattermost" {
                    "username"
                } else {
                    "alias"
                };
                assert_eq!(body[field], "Ever One");
            }
            "discord" => {
                assert_eq!(request.query.as_deref(), Some("thread_id=1234567890"));
                assert_eq!(&body, sent);
            }
            "googlechat" => {
                assert_eq!(
                    request.query.as_deref(),
                    Some("messageReplyOption=REPLY_MESSAGE_FALLBACK_TO_NEW_THREAD")
                );
                assert_eq!(body["thread"]["threadKey"], "ws_1:deployment.failed");
            }
            "lark" => {
                let timestamp: i64 = body["timestamp"].as_str().unwrap().parse().unwrap();
                assert_eq!(
                    body["sign"],
                    super::lark::sign("planted-signing-secret", timestamp)
                );
                assert_eq!(body["card"], sent["card"]);
            }
            "zulip" => {
                assert_eq!(request.path, "/api/v1/messages");
                let auth = base64::engine::general_purpose::STANDARD
                    .encode("bot@example.test:planted-api-key-7f3a");
                assert_eq!(request.authorization, Some(format!("Basic {auth}")));
                let form: std::collections::BTreeMap<String, String> =
                    url::form_urlencoded::parse(request.body.as_bytes())
                        .into_owned()
                        .collect();
                assert_eq!(form["type"], "stream");
                assert_eq!(form["to"], "deploys");
                assert_eq!(form["topic"], "deployments");
                assert_eq!(form["content"], sent["content"].as_str().unwrap());
            }
            "matrix" => {
                assert_eq!(request.method, Method::PUT);
                assert!(
                    request
                        .path
                        .ends_with("/rooms/!room:example.test/send/m.room.message/dlv_1"),
                    "{}",
                    request.path
                );
                assert_eq!(
                    request.authorization.as_deref(),
                    Some("Bearer planted-access-token-7f3a")
                );
                assert_eq!(&body, sent);
            }
            "telegram" => {
                assert_eq!(request.path, format!("/bot{BOT_TOKEN}/sendMessage"));
                assert_eq!(body["chat_id"], "-1001234567890");
                assert_eq!(body["message_thread_id"], 7);
                assert!(body.get("category").is_none());
            }
            _ => {
                assert_eq!(request.path, HOOK, "{name}");
                assert_eq!(&body, sent, "{name}");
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

    /// Sends the critical sample through `name` to a server that answers `status` and `body`.
    async fn answered(
        name: &'static str,
        status: u16,
        body: &str,
    ) -> Result<ever_one_notify_api::Sent, NotifyError> {
        let server = Server::start(name).await;
        server.answer_with(status, body);
        let channel = kind(name);
        let payload = channel.render(&conformance::samples()[3], &conformance::render_cx());
        channel.send(&payload, &server.config(), "dlv_2").await
    }

    #[tokio::test]
    async fn answers_in_the_body_are_read() {
        assert_eq!(
            answered("lark", 200, r#"{"code":19021,"msg":"sign match fail"}"#).await,
            Err(NotifyError::Unauthorized)
        );
        assert!(
            answered("lark", 200, r#"{"code":0,"msg":"success"}"#)
                .await
                .is_ok()
        );
        match answered("matrix", 429, r#"{"retry_after_ms":2500}"#).await {
            Err(NotifyError::Transient { retry_after, .. }) => {
                assert_eq!(retry_after, Some(Duration::from_secs(3)));
            }
            other => panic!("matrix 429: {other:?}"),
        }
        let sent = answered("matrix", 200, r#"{"event_id":"$abc"}"#)
            .await
            .unwrap();
        assert_eq!(sent.provider_ref.as_deref(), Some("$abc"));
        match answered(
            "telegram",
            429,
            r#"{"ok":false,"parameters":{"retry_after":9}}"#,
        )
        .await
        {
            Err(NotifyError::Transient { retry_after, .. }) => {
                assert_eq!(retry_after, Some(Duration::from_secs(9)));
            }
            other => panic!("telegram 429: {other:?}"),
        }
    }

    /// A-H17-5's control: a public installation refuses a LAN server until the operator lists its
    /// range in `notifications.private_hosts`; then the same channel reaches it.
    #[tokio::test]
    async fn an_allow_listed_range_reaches_a_lan_server() {
        let server = Server::start("mattermost").await;
        let reach = Reach::default();
        let channel = channels(&reach)
            .into_iter()
            .find(|c| c.kind() == "mattermost")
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
        reach.hosts.set(vec!["10.0.0.0/8".into()]).unwrap();
        assert!(
            channel.validate(&config).is_err(),
            "another range admits nothing"
        );
    }

    #[test]
    fn public_installations_refuse_local_and_plain_http_destinations() {
        for channel in channels(&Reach::default()) {
            let name = channel.kind();
            for base in [
                "http://chat.example.test",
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
                .validate(&setup(name, "https://chat.example.test"))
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
            let config = setup(channel.kind(), "https://chat.example.test");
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
        let base = "https://chat.example.test";
        let with = |name: &str, key: &str, value: Value| {
            let mut config = setup(name, base);
            config.config[key] = value;
            kind(name).validate(&config)
        };
        assert!(with("mattermost", "channel", json!("a b")).is_err());
        assert!(with("discord", "thread_id", json!("abc")).is_err());
        assert!(with("zulip", "topic", json!("weekly")).is_err());
        assert!(with("zulip", "bot_email", json!("bot")).is_err());
        assert!(with("matrix", "room_id", json!("#ops:example.test")).is_err());
        assert!(with("telegram", "chat_id", json!("ops")).is_err());
        assert!(with("telegram", "topics", json!({ "deployments": "seven" })).is_err());
        let mut short = setup("telegram", base);
        short.secrets.insert("token".into(), "123:short".into());
        assert!(kind("telegram").validate(&short).is_err());
    }

    /// Every `mrkdwn` text object's text inside `value`.
    fn collect_mrkdwn(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(object) => {
                if object.get("type") == Some(&json!("mrkdwn"))
                    && let Some(text) = object.get("text").and_then(Value::as_str)
                {
                    out.push(text.to_owned());
                }
                object.values().for_each(|v| collect_mrkdwn(v, out));
            }
            Value::Array(items) => items.iter().for_each(|v| collect_mrkdwn(v, out)),
            _ => {}
        }
    }

    #[test]
    fn values_cannot_mention_or_format() {
        let mut notice = conformance::samples()[0].clone();
        notice.title = "@channel <!here> *bold*".into();
        notice.fields[0].value = "@everyone".into();
        let cx = conformance::render_cx();
        // Slack parses mentions only in mrkdwn (a header's `plain_text` shows them as typed).
        let slack = kind("slack").render(&notice, &cx).body;
        let mut mrkdwn = vec![slack["text"].as_str().unwrap().to_owned()];
        collect_mrkdwn(&slack, &mut mrkdwn);
        assert!(mrkdwn.len() > 2);
        assert!(mrkdwn.iter().all(|t| !t.contains("<!here>")), "{mrkdwn:?}");
        for name in [
            "mattermost",
            "rocketchat",
            "discord",
            "teams",
            "zulip",
            "telegram",
        ] {
            let body = kind(name).render(&notice, &cx).body.to_string();
            assert!(!body.contains("@everyone"), "{name}");
        }
        let matrix = kind("matrix").render(&notice, &cx).body;
        assert!(!matrix["body"].as_str().unwrap().contains("@everyone"));
        assert_eq!(matrix["m.mentions"], json!({}));
        let discord = kind("discord").render(&notice, &cx).body;
        assert_eq!(discord["allowed_mentions"]["parse"], json!([]));
        // Markup in a value stays text: Google Chat's `<users/all>`, HTML in Telegram and in
        // Matrix's formatted body (its plain `body` is not parsed).
        notice.title = "<users/all> <b>bold</b>".into();
        for name in ["googlechat", "telegram"] {
            let body = kind(name).render(&notice, &cx).body.to_string();
            assert!(!body.contains("<users/all>"), "{name}");
            assert!(!body.contains("<b>bold"), "{name}");
        }
        let matrix = kind("matrix").render(&notice, &cx).body;
        assert!(
            !matrix["formatted_body"]
                .as_str()
                .unwrap()
                .contains("<b>bold")
        );
    }

    /// Every kind's rendering of the sample notices and their digest, against
    /// `tests/goldens/<kind>.json` (`UPDATE_GOLDEN=1 cargo test -p ever-one-plugin-notify-chat`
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
            "the goldens of {stale:?} are stale (UPDATE_GOLDEN=1 cargo test -p ever-one-plugin-notify-chat)"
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
