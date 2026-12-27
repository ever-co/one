//! `flow-steps-core` — the workflow step kinds every installation has (spec 082 / H61), registered
//! into the `FlowSteps` slot:
//!
//! - `check`: an HTTP (`GET`, the status as expected), TCP (a connection opens) or certificate (a
//!   trusted handshake, at least `days` left) probe; with `for`, it keeps looking every 10 s and
//!   every look must pass;
//! - `wait`: a duration, or until a check passes;
//! - `notify`: tells the saver, named members or every member with a role through the inbox
//!   (`notify.requested`), until notification channels register their own `notify`;
//! - `http_request`: a call to one of the document's `settings.hosts`, the step's key sent as
//!   `Idempotency-Key`, a 4 KiB excerpt of the answer in the step's log (redacted there).
//!
//! Every address goes through `crates/outbound::public`: `https` only, public addresses only (a
//! loopback installation may call itself over `http`), no redirect, no proxy. The operator may
//! allow private addresses for an on-premises installation (`allow_private`).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod kinds;
pub mod net;

use async_trait::async_trait;
use ever_one_flow_api::FlowSteps;
use ever_one_http_api::PublicUrl;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub use net::Net;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("flow-steps-core"),
    name: "Core workflow steps",
    version: "0.1.0",
    description: "Workflow steps check, wait, notify and http_request, to public addresses only.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    // Customer addresses: a workflow's own `settings.hosts`, checked at save, public only.
    outbound_hosts: &["*"],
    env: &[],
    storage: &[],
};

/// The plugin's settings (key `flow-steps-core`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// Probes and calls may reach private addresses (an on-premises installation).
    #[serde(default)]
    allow_private: bool,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// The plugin.
#[derive(Debug, Default)]
pub struct FlowStepsCorePlugin;

impl FlowStepsCorePlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for FlowStepsCorePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "allow_private": { "type": "boolean", "description": "Let check, wait and http_request reach private addresses (an on-premises installation); default false." }
            },
            "additionalProperties": false
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = settings(cx.config())?;
        let r = cx.resources();
        let public_url = r.get::<PublicUrl>().map(|u| u.0).unwrap_or_default();
        let net = Net {
            loopback: net::is_loopback(&public_url),
            allow_private: settings.allow_private,
        };
        if net.allow_private {
            tracing::warn!("flow-steps-core may reach private addresses (allow_private)");
        }
        kinds::register(&r.require::<FlowSteps>(MANIFEST.id)?, net);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use async_trait::async_trait;
    use ever_one_core::{AccountId, OneError, WorkspaceId};
    use ever_one_flow_api::testing::{EffectLog, TestEnv, conformance, sample_input};
    use ever_one_flow_api::{
        FlowSteps, Lookup, Polled, ProgramState, Runner, Started, StepEnv, StepFault, StepInput,
        StepKind, StepKindSpec, StepRun,
    };
    use serde_json::{Map, Value, json};
    use time::OffsetDateTime;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::Net;

    /// What a trigger fills may reach a child's `notify` title and
    /// body (only shown), never whom it tells or where it links; `http_request`'s address stays a
    /// host it calls.
    #[test]
    fn notify_shows_its_title_and_body_only() {
        let notify = crate::kinds::NOTIFY;
        assert!(notify.is_data("/title") && notify.is_data("/body"));
        for at in ["/to", "/to/accounts/0", "/to/role", "/href"] {
            assert!(!notify.is_data(at), "{at}");
        }
        assert!(!crate::kinds::HTTP_REQUEST.is_data("/url"));
    }

    const LOOPBACK: Net = Net {
        loopback: true,
        allow_private: false,
    };
    const PUBLIC: Net = Net {
        loopback: false,
        allow_private: false,
    };

    /// A local HTTP service that answers `status` and keeps one effect per `Idempotency-Key`, as
    /// a well-behaved API does.
    #[derive(Clone, Default)]
    struct Service {
        effects: Arc<Mutex<BTreeMap<String, usize>>>,
        requests: Arc<Mutex<usize>>,
    }

    impl Service {
        async fn start(status: u16) -> (Self, u16) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let service = Self::default();
            let seen = service.clone();
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let seen = seen.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0_u8; 16 * 1024];
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        let text = String::from_utf8_lossy(&buf[..n]).to_string();
                        *seen.requests.lock().unwrap_or_else(PoisonError::into_inner) += 1;
                        let key = text.lines().find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("idempotency-key: ")
                                .map(|k| k.trim().to_owned())
                        });
                        if !text.starts_with("GET ") && !text.starts_with("HEAD ") {
                            let key = key.unwrap_or_default();
                            let mut effects =
                                seen.effects.lock().unwrap_or_else(PoisonError::into_inner);
                            // A key already seen is the same request: no second effect.
                            effects.entry(key).or_insert(1);
                        }
                        let body = "the answer password=hunter2";
                        let answer = format!(
                            "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(answer.as_bytes()).await;
                    });
                }
            });
            (service, port)
        }

        fn requests(&self) -> usize {
            *self.requests.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl EffectLog for Service {
        fn effects(&self, key: &str) -> usize {
            self.effects
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(key)
                .copied()
                .unwrap_or(0)
        }
    }

    /// A kind that changes nothing (`check`, `wait`): its one effect is the answer.
    struct Reads;

    impl EffectLog for Reads {
        fn effects(&self, _key: &str) -> usize {
            1
        }
    }

    /// The engine's side of a step: a saver, the members, and the events a step emits by key.
    struct Run {
        env: TestEnv,
        saver: AccountId,
        events: Mutex<Vec<(String, Value)>>,
    }

    impl Run {
        fn new(members: &[(AccountId, &str)]) -> Self {
            let env = TestEnv::new();
            env.answer(
                "teams.members",
                json!(
                    members
                        .iter()
                        .map(|(id, role)| json!({ "account_id": id.to_string(), "role": role }))
                        .collect::<Vec<_>>()
                ),
            );
            Self {
                env,
                saver: members[0].0,
                events: Mutex::new(Vec::new()),
            }
        }

        fn events(&self) -> Vec<(String, Value)> {
            self.events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    #[async_trait]
    impl StepEnv for Run {
        async fn invoke(&self, action: &str, input: Value) -> Result<Value, OneError> {
            self.env.invoke(action, input).await
        }
        async fn program(&self, id: &str) -> Result<Option<ProgramState>, OneError> {
            self.env.program(id).await
        }
        async fn signal(&self, id: &str, name: &str) -> Result<(), OneError> {
            self.env.signal(id, name).await
        }
        fn log(&self, line: &str) {
            self.env.log(line);
        }
        fn now(&self) -> OffsetDateTime {
            self.env.now()
        }
        fn workspace(&self) -> WorkspaceId {
            self.env.workspace()
        }
        fn saver(&self) -> Option<AccountId> {
            Some(self.saver)
        }
        fn emit(&self, event_type: &str, data: Value) {
            self.events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((event_type.to_owned(), data));
        }
    }

    /// `notify`'s effect is its event, published by the engine's outbox with the step's
    /// transaction: the events of the transaction the key last started in, counted.
    impl EffectLog for Run {
        fn effects(&self, key: &str) -> usize {
            self.events()
                .iter()
                .filter(|(_, d)| d["request_key"] == key)
                .count()
        }

        fn begin(&self, key: &str) {
            self.events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(_, d)| d["request_key"] != key);
        }
    }

    fn steps(net: Net) -> FlowSteps {
        let steps = FlowSteps::new();
        super::kinds::register(&steps, net);
        steps
    }

    fn kind(steps: &FlowSteps, id: &str) -> StepKind {
        steps.get(id).unwrap()
    }

    #[tokio::test]
    async fn the_kit_passes_on_every_core_kind() {
        let (service, port) = Service::start(200).await;
        let url = format!("http://127.0.0.1:{port}/");
        let steps = steps(LOOPBACK);
        assert_eq!(steps.ids().len(), 4);
        let env = TestEnv::new();
        for (id, with) in [
            ("check", json!({ "http": { "url": url } })),
            (
                "check",
                json!({ "tcp": { "host": "127.0.0.1", "port": port } }),
            ),
            ("wait", json!({ "for": "0s" })),
            ("wait", json!({ "until": { "http": { "url": url } } })),
        ] {
            let input = sample_input(with.clone(), &format!("{id}{with}"));
            conformance(&kind(&steps, id), &env, &input, &Reads)
                .await
                .unwrap_or_else(|broken| panic!("{id} {with}: {broken:?}"));
            ever_one_plugin_api::schema::validate(&(kind(&steps, id).spec.inputs)(), &with)
                .unwrap();
        }
        // A call that changes something: the service sees one effect for the key, however many
        // times it is sent.
        let with = json!({ "url": url, "method": "POST", "body": { "a": 1 } });
        let input = sample_input(with.clone(), "post");
        conformance(&kind(&steps, "http_request"), &env, &input, &service)
            .await
            .unwrap();
        ever_one_plugin_api::schema::validate(&(kind(&steps, "http_request").spec.inputs)(), &with)
            .unwrap();
        // Notify: one event for the key.
        let owner = AccountId::new();
        let run = Run::new(&[(owner, "owner")]);
        let with = json!({ "title": "Rolled back" });
        let input = sample_input(with.clone(), "notify");
        conformance(&kind(&steps, "notify"), &run, &input, &run)
            .await
            .unwrap();
        ever_one_plugin_api::schema::validate(&(kind(&steps, "notify").spec.inputs)(), &with)
            .unwrap();
    }

    /// The kit's count of published events can fail: a kind that publishes twice for one
    /// start breaks rule 1 (control: `notify`, which publishes once, passes the kit above).
    #[tokio::test]
    async fn the_kit_fails_a_kind_that_publishes_twice_for_one_start() {
        struct Twice;
        #[async_trait]
        impl StepRun for Twice {
            async fn start(
                &self,
                cx: &dyn StepEnv,
                input: &StepInput,
            ) -> Result<Started, StepFault> {
                for _ in 0..2 {
                    cx.emit(
                        "notify.requested",
                        json!({ "request_key": input.key, "title": "told" }),
                    );
                }
                Ok(Started::Done(Map::new()))
            }
            async fn poll(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<Polled, StepFault> {
                Ok(Polled::Done(Map::new()))
            }
            async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
                Ok(())
            }
        }
        let run = Run::new(&[(AccountId::new(), "owner")]);
        let twice = StepKind::new(
            StepKindSpec::new("twice", "test", "Twice"),
            Runner::Code(Arc::new(Twice)),
        );
        let input = sample_input(json!({}), "twice");
        let broken = conformance(&twice, &run, &input, &run).await.unwrap_err();
        assert!(broken[0].contains("2 effects"), "{broken:?}");
    }

    /// A lookup never starts work. `check`, `wait` and `notify` answer that nothing runs
    /// (their work is a look, a wait, or the event their step commits), with no request sent and
    /// no event emitted; `http_request` cannot know what the called service did and says so.
    /// Control: the same `notify` input's `start` does tell, and `http_request`'s does send.
    #[tokio::test]
    async fn a_lookup_never_starts_work() {
        let (service, port) = Service::start(200).await;
        let url = format!("http://127.0.0.1:{port}/");
        let steps = steps(LOOPBACK);
        let run = Run::new(&[(AccountId::new(), "owner")]);
        for (id, with, answer) in [
            ("check", json!({ "http": { "url": url } }), Lookup::None),
            ("wait", json!({ "for": "2h" }), Lookup::None),
            ("notify", json!({ "title": "Rolled back" }), Lookup::None),
            (
                "http_request",
                json!({ "url": url, "method": "POST" }),
                Lookup::Unknown,
            ),
        ] {
            let input = sample_input(with.clone(), id);
            let found = kind(&steps, id).lookup(&run, &input).await.unwrap();
            assert_eq!(found, answer, "{id}");
        }
        assert_eq!(service.requests(), 0, "a lookup sent nothing");
        assert!(run.events().is_empty(), "a lookup told nobody");
        // Control: starting is what tells and sends.
        let told = kind(&steps, "notify")
            .start(&run, &sample_input(json!({ "title": "Rolled back" }), "n"))
            .await
            .unwrap();
        assert!(matches!(told, Started::Done(o) if o["told"] == 1));
        assert_eq!(run.events().len(), 1);
        kind(&steps, "http_request")
            .start(
                &run,
                &sample_input(json!({ "url": url, "method": "POST" }), "h"),
            )
            .await
            .unwrap();
        assert_eq!(service.requests(), 1);
    }

    /// A span an input fills in that ends past the last date there is is refused, never a
    /// panic, and a check refuses it before it looks. Control: two hours wait two hours.
    #[tokio::test]
    async fn a_span_past_any_date_is_refused_not_a_panic() {
        let (service, port) = Service::start(200).await;
        let url = format!("http://127.0.0.1:{port}/");
        let steps = steps(LOOPBACK);
        let env = TestEnv::new();
        for (id, with) in [
            ("wait", json!({ "for": "3000000d" })),
            (
                "check",
                json!({ "http": { "url": url }, "for": "3000000d" }),
            ),
        ] {
            let fault = kind(&steps, id)
                .start(&env, &sample_input(with.clone(), id))
                .await
                .unwrap_err();
            assert!(!fault.retryable(), "{id}: {fault}");
            assert!(fault.to_string().contains("last date"), "{id}: {fault}");
        }
        assert_eq!(service.requests(), 0, "the check refused before it looked");
        // Control.
        let started = kind(&steps, "wait")
            .start(&env, &sample_input(json!({ "for": "2h" }), "w"))
            .await
            .unwrap();
        let Started::Running { handle, poll_after } = started else {
            panic!("{started:?}");
        };
        assert_eq!(poll_after, Duration::from_hours(2));
        let until = OffsetDateTime::parse(
            handle["until"].as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        assert_eq!(until - env.now(), time::Duration::hours(2));
    }

    /// A private address is refused before anything is sent; control: the same service, as the
    /// stand-in public address a loopback installation may call, answers.
    #[tokio::test]
    async fn a_private_address_is_refused_and_the_stand_in_answers() {
        let (service, port) = Service::start(200).await;
        let public = steps(PUBLIC);
        for (id, with) in [
            (
                "check",
                json!({ "http": { "url": format!("https://127.0.0.1:{port}/") } }),
            ),
            ("check", json!({ "http": { "url": "https://10.1.2.3/" } })),
            (
                "check",
                json!({ "tcp": { "host": "127.0.0.1", "port": port } }),
            ),
            (
                "check",
                json!({ "certificate": { "host": "192.168.1.10" } }),
            ),
            (
                "http_request",
                json!({ "url": format!("https://127.0.0.1:{port}/"), "method": "POST" }),
            ),
        ] {
            let env = TestEnv::new();
            let fault = kind(&public, id)
                .start(&env, &sample_input(with.clone(), "p"))
                .await
                .unwrap_err();
            assert!(!fault.retryable(), "{id} {with}: {fault}");
            assert!(
                fault.to_string().contains("private address"),
                "{id} {with}: {fault}"
            );
        }
        assert_eq!(service.requests(), 0, "nothing reached the private address");
        // Control.
        let stand_in = steps(LOOPBACK);
        let env = TestEnv::new();
        let (answer, _) = ever_one_flow_api::testing::drive(
            &kind(&stand_in, "check"),
            &env,
            &sample_input(
                json!({ "http": { "url": format!("http://127.0.0.1:{port}/") } }),
                "c",
            ),
        )
        .await
        .unwrap();
        assert!(
            matches!(&answer, Polled::Done(o) if o["status"] == 200),
            "{answer:?}"
        );
        assert_eq!(service.requests(), 1);
    }

    #[tokio::test]
    async fn a_check_fails_on_an_unexpected_status_and_a_call_logs_an_excerpt() {
        let (_, port) = Service::start(503).await;
        let steps = steps(LOOPBACK);
        let env = TestEnv::new();
        let url = format!("http://127.0.0.1:{port}/");
        let fault = kind(&steps, "check")
            .start(&env, &sample_input(json!({ "http": { "url": url } }), "s"))
            .await
            .unwrap_err();
        assert!(fault.retryable(), "a failing check may pass later: {fault}");
        assert!(fault.to_string().contains("503"));
        // Control: expecting a 5xx passes.
        let ok = kind(&steps, "check")
            .start(
                &env,
                &sample_input(json!({ "http": { "url": url, "expect": "5xx" } }), "t"),
            )
            .await;
        assert!(ok.is_ok(), "{ok:?}");
        // A call answering 503 may be tried again; the answer's excerpt is logged (the engine
        // redacts it).
        let fault = kind(&steps, "http_request")
            .start(&env, &sample_input(json!({ "url": url }), "u"))
            .await
            .unwrap_err();
        assert!(fault.retryable());
        assert!(
            env.logs()
                .iter()
                .any(|l| l == "answer: the answer password=hunter2"),
            "{:?}",
            env.logs()
        );
        // A header the call sets itself is refused.
        let refused = kind(&steps, "http_request")
            .start(
                &env,
                &sample_input(json!({ "url": url, "headers": { "Host": "x" } }), "v"),
            )
            .await
            .unwrap_err();
        assert!(!refused.retryable());
    }

    #[tokio::test]
    async fn a_check_for_a_while_keeps_looking_until_its_time_is_up() {
        let (service, port) = Service::start(200).await;
        let steps = steps(LOOPBACK);
        let env = TestEnv::new();
        let check = kind(&steps, "check");
        let started = check
            .start(
                &env,
                &sample_input(
                    json!({ "http": { "url": format!("http://127.0.0.1:{port}/") }, "for": "30s" }),
                    "f",
                ),
            )
            .await
            .unwrap();
        let ever_one_flow_api::Started::Running { handle, .. } = started else {
            panic!("a check for a while runs");
        };
        env.advance(Duration::from_secs(10));
        assert!(matches!(
            check.poll(&env, &handle).await.unwrap(),
            Polled::Running { .. }
        ));
        env.advance(Duration::from_secs(20));
        assert!(matches!(
            check.poll(&env, &handle).await.unwrap(),
            Polled::Done(_)
        ));
        assert_eq!(
            service.requests(),
            3,
            "one look at the start and one per poll"
        );
        // `wait` for a duration ends when it has passed, not before.
        let wait = kind(&steps, "wait");
        let started = wait
            .start(&env, &sample_input(json!({ "for": "1m" }), "w"))
            .await
            .unwrap();
        let ever_one_flow_api::Started::Running { handle, poll_after } = started else {
            panic!("a wait runs");
        };
        assert_eq!(poll_after, Duration::from_mins(1));
        env.advance(Duration::from_secs(30));
        assert!(matches!(
            wait.poll(&env, &handle).await.unwrap(),
            Polled::Running { .. }
        ));
        env.advance(Duration::from_secs(30));
        assert!(matches!(
            wait.poll(&env, &handle).await.unwrap(),
            Polled::Done(_)
        ));
    }

    #[tokio::test]
    async fn notify_tells_the_saver_named_members_or_a_role() {
        let (owner, admin, member) = (AccountId::new(), AccountId::new(), AccountId::new());
        let run = Run::new(&[(owner, "owner"), (admin, "admin"), (member, "member")]);
        let steps = steps(PUBLIC);
        let notify = kind(&steps, "notify");
        let told = |run: &Run| -> Vec<String> {
            let (kind, data) = run.events().last().cloned().unwrap();
            assert_eq!(kind, "notify.requested");
            assert_eq!(data["workspace_id"], run.workspace().to_string());
            data["account_ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        };
        notify
            .start(&run, &sample_input(json!({ "title": "t" }), "1"))
            .await
            .unwrap();
        assert_eq!(told(&run), [owner.to_string()]);
        notify
            .start(
                &run,
                &sample_input(json!({ "title": "t", "to": { "role": "admin" } }), "2"),
            )
            .await
            .unwrap();
        assert_eq!(told(&run), [admin.to_string()]);
        // A named account outside the workspace is left out.
        let stranger = AccountId::new();
        notify
            .start(&run, &sample_input(json!({ "title": "t", "to": { "accounts": [member.to_string(), stranger.to_string()] } }), "3"))
            .await
            .unwrap();
        assert_eq!(told(&run), [member.to_string()]);
        // Nobody matches: the step fails and nothing is published.
        let before = run.events().len();
        assert!(
            notify
                .start(
                    &run,
                    &sample_input(json!({ "title": "t", "to": { "role": "viewer" } }), "4")
                )
                .await
                .is_err()
        );
        assert_eq!(run.events().len(), before);
    }

    #[test]
    fn settings_take_allow_private_only() {
        assert!(
            super::settings(&json!({ "allow_private": true }))
                .unwrap()
                .allow_private
        );
        assert!(super::settings(&json!({ "other": 1 })).is_err());
        assert!(!super::settings(&Value::Null).unwrap().allow_private);
    }
}
