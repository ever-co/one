//! Spec 017: the inference gateway v0 in the assembled application, on real Postgres, behind both
//! real mTLS listeners (callers on the platform listener, instances on the instance listener), with
//! fake model providers upstream and **the relay** in front. No live key: the providers are
//! `instance-fakes::FakeProvider` replaying the recorded answers, and their "key" is a variable
//! every process has (`PATH`, the doubles' rule).

#![allow(
    clippy::many_single_char_names,
    clippy::similar_names,
    clippy::needless_pass_by_value,
    reason = "test code: short names for the gateway, callers and tenant read best here"
)]

use std::sync::Arc;
use std::time::Duration;

use ever_one_instance_agent::identity::MtlsClient;
use ever_one_instance_agent::relay::{Relay, RelayEvent, RunRoute};
use ever_one_instance_fakes::{FakeProvider, ProviderStep};
use ever_one_instance_proto::routes::RuntimeKind;
use ever_one_platform_api::inference::{
    BudgetOverride, InferenceClientPolicy, InferenceTenantPolicy, InstanceRegistration, KillRequest,
};
use ever_one_platform_api::provisioner::Event;
use ever_one_platform_client::{ClientConfig, ClientError, PlatformClient, UsageQuery};
use rust_decimal::Decimal;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::platform::{DevCa, PeerMode};

const A: &str = "s107-a";
const B: &str = "s107-b";
/// The caller of the test that stops model providers: a stop holds for every instance of its
/// caller, so under `A` it would reach the tests that run meanwhile.
const STOPS: &str = "s107-stops";

/// The served app, its two listeners, the CAs and the fake providers.
struct Gateway {
    app: super::App,
    platform_base: String,
    instance_base: String,
    ca: DevCa,
    instance_ca: Arc<ever_one_instance_fakes::DevCa>,
    anthropic: FakeProvider,
    backup: FakeProvider,
    openai: FakeProvider,
    cancel: CancellationToken,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn path_key() -> String {
    std::env::var("PATH").unwrap_or_default()
}

async fn listener() -> (tokio::net::TcpListener, String) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("https://127.0.0.1:{}", l.local_addr().expect("addr").port());
    (l, base)
}

impl Gateway {
    async fn start(edit: impl FnOnce(&mut Value)) -> Option<Self> {
        let key = path_key();
        let anthropic = FakeProvider::start(&key).await.expect("anthropic");
        let backup = FakeProvider::start(&key).await.expect("backup");
        let openai = FakeProvider::start(&key).await.expect("openai");
        // Example prices for the test (not a price list).
        let mut gateway = json!({
            "callers": [A, B, STOPS],
            "model_providers": {
                "anthropic": { "wire": "anthropic", "base_url": anthropic.url(), "key_env": "PATH", "regions": ["us", "eu"] },
                "backup": { "wire": "anthropic", "base_url": backup.url(), "key_env": "PATH", "regions": ["eu"] },
                "openai": { "wire": "openai", "base_url": openai.url(), "key_env": "PATH", "regions": ["us"] },
                "wrongkey": { "wire": "anthropic", "base_url": anthropic.url(), "key_env": "CARGO", "regions": ["us"] }
            },
            "prices": [
                { "model": "anthropic/claude-sonnet-5-5", "input_per_m": "3", "output_per_m": "15", "cache_read_per_m": "0.3", "cache_write_per_m": "3.75" },
                { "model": "backup/claude-sonnet-5-5", "input_per_m": "3", "output_per_m": "15", "cache_read_per_m": "0.3", "cache_write_per_m": "3.75" },
                { "model": "anthropic/claude-haiku-5-5", "input_per_m": "1", "output_per_m": "5", "cache_read_per_m": "0.1", "cache_write_per_m": "1.25" },
                { "model": "openai/gpt-5-codex", "input_per_m": "1.25", "output_per_m": "10", "cache_read_per_m": "0.125" },
                { "model": "wrongkey/claude-sonnet-5-5", "input_per_m": "3", "output_per_m": "15" }
            ],
            "token_sink": { "kind": "memory" },
            "allow_memory_sink": true,
            "kill_check_ms": 200
        });
        edit(&mut gateway);
        let app = super::app_with(
            "http://localhost:8970",
            json!({ "inference-gateway": gateway }),
        )
        .await?;
        let ca = DevCa::new("e2e inference CA").expect("ca");
        let instance_ca = Arc::new(ever_one_instance_fakes::DevCa::new().expect("instance CA"));
        let server = ca
            .server(&["127.0.0.1".to_owned(), "localhost".to_owned()])
            .expect("server certificate");
        let cancel = CancellationToken::new();
        let (pl, platform_base) = listener().await;
        tokio::spawn(crate::platform::serve_on(
            pl,
            crate::platform::tls_config(
                server.cert_pem.as_bytes(),
                server.key_pem.as_bytes(),
                ca.pem().as_bytes(),
            )
            .expect("tls"),
            crate::platform::router(&app.assembled.composition),
            "one.ever.co".to_owned(),
            "dev".to_owned(),
            cancel.clone(),
        ));
        let (il, instance_base) = listener().await;
        tokio::spawn(crate::platform::serve_with(
            il,
            crate::platform::tls_config(
                server.cert_pem.as_bytes(),
                server.key_pem.as_bytes(),
                instance_ca.ca_pem().as_bytes(),
            )
            .expect("tls"),
            crate::platform::instance_router(&app.assembled.composition),
            PeerMode::Instance {
                trust_domain: "one.ever.co".to_owned(),
            },
            cancel.clone(),
        ));
        Some(Self {
            app,
            platform_base,
            instance_base,
            ca,
            instance_ca,
            anthropic,
            backup,
            openai,
            cancel,
        })
    }

    fn caller(&self, name: &str) -> PlatformClient {
        let issued = self.ca.caller("one.ever.co", name, "dev").expect("caller");
        PlatformClient::new(
            ClientConfig::new(&self.platform_base)
                .with_ca(self.ca.pem().as_bytes())
                .with_identity(issued.cert_pem.as_bytes(), issued.key_pem.as_bytes()),
        )
        .expect("client")
    }

    /// An HTTP client presenting `instance`'s certificate (or none).
    fn instance_http(&self, instance: Option<&str>) -> reqwest::Client {
        let mut roots = rustls::RootCertStore::empty();
        for c in CertificateDer::pem_slice_iter(self.ca.pem().as_bytes()) {
            roots.add(c.expect("ca")).expect("root");
        }
        let builder = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("tls")
        .with_root_certificates(roots);
        let config = match instance {
            None => builder.with_no_client_auth(),
            Some(id) => {
                let (cert, key) = self
                    .instance_ca
                    .issue_instance(id, Duration::from_secs(3600))
                    .expect("instance certificate");
                let chain = CertificateDer::pem_slice_iter(cert.as_bytes())
                    .collect::<Result<Vec<_>, _>>()
                    .expect("chain");
                builder
                    .with_client_auth_cert(
                        chain,
                        PrivateKeyDer::from_pem_slice(key.as_bytes()).expect("key"),
                    )
                    .expect("client auth")
            }
        };
        reqwest::Client::builder()
            .use_preconfigured_tls(config)
            .build()
            .expect("http")
    }

    /// The relay for `instance`, holding its token, with one run open.
    async fn relay(
        &self,
        instance: &str,
        run: &str,
        budget_micros: u64,
    ) -> (String, mpsc::Receiver<RelayEvent>) {
        let (tx, rx) = mpsc::channel(64);
        let relay = Relay::new(
            &self.instance_base,
            instance,
            MtlsClient::fixed(self.instance_http(Some(instance))),
            tx,
        );
        relay.set_token(ever_one_plugin_inference_gateway::memory_token(instance));
        relay.set_budget(budget_micros, 0.8);
        relay.open_run(
            run,
            RunRoute {
                task_id: format!("task-{run}"),
                class: "code".to_owned(),
                runtime: RuntimeKind::ClaudeCode,
                allowed: vec![
                    "anthropic/claude-sonnet-5-5".to_owned(),
                    "backup/claude-sonnet-5-5".to_owned(),
                    "openai/gpt-5-codex".to_owned(),
                    "anthropic/claude-haiku-5-5".to_owned(),
                ],
                cheap: vec!["anthropic/claude-haiku-5-5".to_owned()],
            },
        );
        let addr = ever_one_instance_agent::relay::serve(relay, "127.0.0.1:0")
            .await
            .expect("relay");
        (format!("http://{addr}"), rx)
    }
}

fn run_id() -> String {
    ulid::Ulid::new().to_string()[14..].to_lowercase()
}

fn registration(tenant: &str, extra: Value) -> InstanceRegistration {
    let mut v = json!({
        "tenant_id": tenant, "client_id": "client-1", "group_id": "eng-1",
        "labels": { "agent": "test-echo", "release": "test-echo@1.0.0" },
        "managed": false, "runtime": "claude-code",
        "models": {
            "code": { "primary": "anthropic/claude-sonnet-5-5", "fallbacks": ["backup/claude-sonnet-5-5", "openai/gpt-5-codex"] },
            "cheap": { "primary": "anthropic/claude-haiku-5-5", "fallbacks": [] }
        },
        "budget": { "usd_per_working_hour": "10", "warn_ratio": "0.8", "on_exhausted": "pause_task" },
        "cost_centre": "production", "runtime_providers_callable": []
    });
    if let (Some(base), Some(more)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in more {
            base.insert(k.clone(), val.clone());
        }
    }
    serde_json::from_value(v).expect("registration")
}

async fn tenant(client: &PlatformClient, tenant: &str, policy: InferenceTenantPolicy) {
    client
        .put_inference_tenant_policy(tenant, &policy, None)
        .await
        .expect("tenant policy");
}

/// Every event of the caller for `tenant` (paged from the start), those just written too: the
/// gateway lists one once every older transaction has ended, a parallel test's included.
async fn events_of(g: &Gateway, client: &PlatformClient, tenant: &str) -> Vec<Event> {
    super::wait_for_the_horizon(g.app.inspect()).await;
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = client
            .inference_events(after.as_deref(), 0)
            .await
            .expect("events");
        if page.events.is_empty() {
            return out;
        }
        out.extend(page.events.into_iter().filter(|e| e.tenant_id == tenant));
        after = Some(page.cursor);
    }
}

fn anthropic_stream(model: &str) -> Value {
    json!({ "model": model, "stream": true, "max_tokens": 16, "messages": [{ "role": "user", "content": "hi" }] })
}

async fn post(http: &reqwest::Client, url: &str, body: &Value) -> reqwest::Response {
    http.post(url)
        .header("anthropic-version", "2023-06-01")
        .json(body)
        .send()
        .await
        .expect("request")
}

fn code(e: &ClientError) -> String {
    match e {
        ClientError::Problem(p) => format!(
            "{}:{}",
            p.code.as_str(),
            p.reason.clone().unwrap_or_default()
        ),
        other => other.to_string(),
    }
}

/// The relay's next usage sample.
async fn next_usage(
    rx: &mut mpsc::Receiver<RelayEvent>,
) -> ever_one_instance_proto::link::UsageSample {
    loop {
        match tokio::time::timeout(super::GIVE_UP, rx.recv()).await {
            Ok(Some(RelayEvent::Usage(sample))) => return sample,
            Ok(Some(_)) => {}
            other => panic!("no usage sample: {other:?}"),
        }
    }
}

/// A7-3, A7-5, A7-7: a call through the relay reaches the provider with the provider's key and
/// never the instance token; it is metered at the price table's cost; the cost per hour is reported
/// (hourly feed, `group_by=hour`); the signed statement's per-provider totals equal the hourly
/// rows; the token exists only as a hash.
#[tokio::test(flavor = "multi_thread")]
#[allow(
    clippy::too_many_lines,
    reason = "one instance's calls and every report of them"
)]
async fn a_relayed_call_is_metered_at_cost_and_reported_per_hour() {
    let Some(g) = Gateway::start(|_| {}).await else {
        return;
    };
    let a = g.caller(A);
    let t = format!("t-{}", run_id());
    tenant(&a, &t, InferenceTenantPolicy::default()).await;
    let instance = format!("i-{}", run_id());
    let result = a
        .register_instance(&instance, &registration(&t, json!({})), None)
        .await
        .expect("register");
    assert_eq!(result.token_kv_path, format!("kv-instances/{instance}/llm"));
    let token =
        ever_one_plugin_inference_gateway::memory_token(&instance).expect("the sink holds a token");
    assert!(token.starts_with("etlp_"));
    assert!(
        !serde_json::to_string(&result)
            .expect("json")
            .contains(&token),
        "the token is never returned"
    );
    let (relay, mut events) = g.relay(&instance, "run-1", 10_000_000).await;
    let http = reqwest::Client::new();
    // Anthropic, streamed, through the relay.
    let r = post(
        &http,
        &format!("{relay}/anthropic/r/run-1/v1/messages?beta=true"),
        &anthropic_stream("claude-sonnet-5-5"),
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-ever-budget"], "ok");
    let text = r.text().await.expect("body");
    assert!(text.contains("message_stop"), "{text}");
    let sample = next_usage(&mut events).await;
    // 1200 × $3 + 42 × $15 + 4800 × $0.30 + 300 × $3.75 per million = $0.006795.
    assert_eq!(sample.cost_usd_micros, 6795, "{sample:?}");
    assert_eq!(
        (
            sample.input,
            sample.output,
            sample.cache_read,
            sample.cache_write
        ),
        (1200, 42, 4800, 300)
    );
    let seen = g
        .anthropic
        .requests()
        .pop()
        .expect("the provider was called");
    assert_eq!(seen.path, "/v1/messages");
    assert_eq!(
        seen.body["model"], "claude-sonnet-5-5",
        "the provider prefix is stripped"
    );
    assert_eq!(
        seen.headers.get("x-api-key"),
        Some(&path_key()),
        "the provider's key"
    );
    assert!(
        seen.headers.values().all(|v| !v.contains(&token)),
        "the instance token never reaches a provider"
    );
    // OpenAI chat, streamed, through the relay: usage asked for, cost from the closing comment.
    let r = http
        .post(format!("{relay}/openai/r/run-1/v1/chat/completions"))
        .json(&json!({ "model": "gpt-5-codex", "stream": true, "messages": [{ "role": "user", "content": "hi" }] }))
        .send()
        .await
        .expect("chat");
    assert_eq!(r.status(), 200);
    let _ = r.text().await;
    let sample = next_usage(&mut events).await;
    // (1500 − 1024) × $1.25 + 40 × $10 + 1024 × $0.125 per million = $0.001123.
    assert_eq!(sample.cost_usd_micros, 1123, "{sample:?}");
    let seen = g.openai.requests().pop().expect("openai");
    assert_eq!(seen.body["stream_options"]["include_usage"], true);
    assert!(seen.headers["authorization"].ends_with(&path_key()));
    // Not streamed, straight to the gateway: the cost is a header.
    let direct = g.instance_http(Some(&instance));
    let r = direct
        .post(format!("{}/v1/messages", g.instance_base))
        .bearer_auth(&token)
        .header("x-ever-task-class", "code")
        .json(&json!({ "model": "anthropic/claude-sonnet-5-5", "max_tokens": 16, "messages": [] }))
        .send()
        .await
        .expect("direct");
    assert_eq!(r.status(), 200);
    let header_cost: u64 = r.headers()["x-ever-cost-micros"]
        .to_str()
        .expect("text")
        .parse()
        .expect("micros");
    assert!(header_cost > 0);
    // Cost per hour.
    let per_hour = a
        .usage(&UsageQuery {
            tenant_id: Some(t.clone()),
            group_by: Some("hour".into()),
            ..UsageQuery::default()
        })
        .await
        .expect("usage by hour");
    assert_eq!(per_hour.len(), 1, "{per_hour:?}");
    let hour_cost = per_hour[0].cost_usd;
    assert_eq!(
        hour_cost,
        Decimal::new(i64::try_from(6795 + 1123 + header_cost).expect("small"), 6),
        "{per_hour:?}"
    );
    assert_eq!(per_hour[0].requests, 3);
    let by_provider = a
        .usage(&UsageQuery {
            tenant_id: Some(t.clone()),
            group_by: Some("model_provider".into()),
            ..UsageQuery::default()
        })
        .await
        .expect("usage by provider");
    assert_eq!(
        by_provider
            .iter()
            .map(|r| r.group["model_provider"].clone())
            .collect::<Vec<_>>(),
        vec!["anthropic", "openai"]
    );
    // The feed holds a row back like the events.
    super::wait_for_the_horizon(g.app.inspect()).await;
    let feed = a.usage_hourly(&t, None).await.expect("hourly feed");
    let fed: Decimal = feed.rows.iter().map(|r| r.cost_usd).sum();
    assert_eq!(fed, hour_cost);
    assert!(
        feed.rows
            .iter()
            .all(|r| r.instance_id == instance && !r.model_provider.is_empty())
    );
    let again = a
        .usage_hourly(&t, Some(&feed.cursor))
        .await
        .expect("after the cursor");
    assert!(again.rows.is_empty(), "nothing changed after the cursor");
    // The statement: lines → totals → per provider, equal to the hourly rows; signed.
    let period = time::OffsetDateTime::now_utc();
    let period = format!("{:04}-{:02}", period.year(), u8::from(period.month()));
    let statement = a.usage_statement(&t, &period).await.expect("statement");
    let lines: Decimal = statement.lines.iter().map(|l| l.cost_usd).sum();
    let providers: Decimal = statement.totals.by_model_provider.values().copied().sum();
    assert_eq!(lines, statement.totals.cost_usd);
    assert_eq!(providers, statement.totals.cost_usd);
    assert_eq!(statement.total_usd, hour_cost);
    assert_eq!(statement.status, "open");
    assert!(
        statement
            .lines
            .iter()
            .all(|l| !l.managed && l.labels["agent"] == "test-echo")
    );
    assert!(
        ever_one_plugin_inference_gateway::statement::verify(&statement),
        "the signature verifies"
    );
    // The token is stored as its hash only.
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_inference_gateway.tokens WHERE token_hash = $1 OR token_hash = $2",
    )
    .bind(&token)
    .bind(ever_one_plugin_inference_gateway::tokens::hash(&token))
    .fetch_one(g.app.inspect())
    .await
    .expect("tokens");
    assert_eq!(stored, 1, "one row, by hash");
    let anywhere: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_inference_gateway.usage u WHERE u::text LIKE '%' || $1 || '%'",
    )
    .bind(&token)
    .fetch_one(g.app.inspect())
    .await
    .expect("usage");
    assert_eq!(anywhere, 0);
}

/// A7-4: past 100 % the gateway refuses with `budget_exhausted`, `budget.soft` then `budget.hard`
/// (attention `needs_look`, `managed` false) reach the caller, and the relay raises `budget.100`
/// from the gateway (the supervisor parks the task: spec 016 contract scenario 7); an override serves
/// again; `downgrade_class` keeps serving the cheap class.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines, reason = "the whole budget story, in order")]
async fn a_budget_stop_flips_to_needs_a_look() {
    let Some(g) = Gateway::start(|_| {}).await else {
        return;
    };
    let a = g.caller(A);
    let t = format!("t-{}", run_id());
    tenant(&a, &t, InferenceTenantPolicy::default()).await;
    let instance = format!("i-{}", run_id());
    a.register_instance(
        &instance,
        &registration(
            &t,
            json!({ "budget": { "usd_per_working_hour": "0.01", "warn_ratio": "0.5", "on_exhausted": "pause_task" } }),
        ),
        None,
    )
    .await
    .expect("register");
    // The relay's own counter is off (0): the gateway is the authority here.
    let (relay, mut events) = g.relay(&instance, "run-b", 0).await;
    let http = reqwest::Client::new();
    let url = format!("{relay}/anthropic/r/run-b/v1/messages");
    for expected in ["ok", "soft"] {
        let r = post(&http, &url, &anthropic_stream("claude-sonnet-5-5")).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["x-ever-budget"], expected);
        let _ = r.text().await;
        let _ = next_usage(&mut events).await;
    }
    let refused = post(&http, &url, &anthropic_stream("claude-sonnet-5-5")).await;
    assert_eq!(refused.status(), 429);
    assert!(refused.headers().contains_key("retry-after"));
    assert!(
        refused
            .text()
            .await
            .expect("body")
            .contains("budget_exhausted")
    );
    let stop = loop {
        match tokio::time::timeout(super::GIVE_UP, events.recv()).await {
            Ok(Some(RelayEvent::Budget100 { source })) => break source,
            Ok(Some(_)) => {}
            other => panic!("no budget.100: {other:?}"),
        }
    };
    assert_eq!(
        stop, "gateway",
        "the relay raises budget.100 from the gateway's refusal"
    );
    let seen = events_of(&g, &a, &t).await;
    let kinds: Vec<&str> = seen.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == "budget.hard").count(),
        1,
        "once per bucket: {kinds:?}"
    );
    let soft = seen
        .iter()
        .find(|e| e.kind == "budget.soft")
        .expect("budget.soft");
    let hard = seen
        .iter()
        .find(|e| e.kind == "budget.hard")
        .expect("budget.hard");
    assert_eq!(soft.data["attention"], "info");
    assert_eq!(
        hard.data["attention"], "needs_look",
        "Ever Ops' needs-a-look"
    );
    assert_eq!(hard.data["managed"], false);
    assert_eq!(hard.data["group_id"], "eng-1");
    assert_eq!(hard.instance_id.as_deref(), Some(instance.as_str()));
    assert_eq!(hard.labels["agent"].as_deref(), Some("test-echo"));
    // The instance sees its state; an override for this hour serves again.
    let direct = g.instance_http(Some(&instance));
    let token = ever_one_plugin_inference_gateway::memory_token(&instance).expect("token");
    let budget: Value = direct
        .get(format!("{}/v1/budget", g.instance_base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("budget")
        .json()
        .await
        .expect("json");
    assert_eq!(budget["state"], "exhausted", "{budget}");
    let bucket = budget["hour_bucket"].as_str().expect("bucket").to_owned();
    a.budget_override(
        &instance,
        &BudgetOverride {
            hour_bucket: bucket,
            limit_usd: Decimal::ONE,
            approver_subject: "provider-admin@example.test".into(),
            approver_role: "provider_admin".into(),
            reason: "e2e".into(),
        },
        None,
    )
    .await
    .expect("override");
    let r = post(&http, &url, &anthropic_stream("claude-sonnet-5-5")).await;
    assert_eq!(r.status(), 200, "served again after the override");
    let _ = r.text().await;
    assert!(
        events_of(&g, &a, &t)
            .await
            .iter()
            .any(|e| e.kind == "budget.override_applied"),
        "the override is an event"
    );
    // `downgrade_class`: past the limit, the cheap class answers (substituted, flagged).
    let cheap = format!("i-{}", run_id());
    a.register_instance(
        &cheap,
        &registration(
            &t,
            // One sonnet call ($0.006795) lands between 100 % and the 200 % backstop.
            json!({ "budget": { "usd_per_working_hour": "0.005", "warn_ratio": "0.8", "on_exhausted": "downgrade_class" } }),
        ),
        None,
    )
    .await
    .expect("register");
    let http_c = g.instance_http(Some(&cheap));
    let token_c = ever_one_plugin_inference_gateway::memory_token(&cheap).expect("token");
    let call = || async {
        http_c
            .post(format!("{}/v1/messages", g.instance_base))
            .bearer_auth(&token_c)
            .json(&json!({ "model": "claude-sonnet-5-5", "max_tokens": 8, "messages": [] }))
            .send()
            .await
            .expect("call")
    };
    assert_eq!(
        call().await.status(),
        200,
        "the first call spends past the limit"
    );
    let downgraded = call().await;
    assert_eq!(downgraded.status(), 200);
    assert_eq!(downgraded.headers()["x-ever-budget"], "exhausted");
    assert_eq!(
        downgraded.headers()["x-ever-routed-from"],
        "claude-sonnet-5-5"
    );
    assert_eq!(
        g.anthropic.requests().pop().expect("call").body["model"],
        "claude-haiku-5-5",
        "the cheap class answered"
    );
}

/// A7-6: every rule has a known-bad control.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines, reason = "one control per rule")]
async fn every_rule_refuses_its_known_bad_control() {
    let Some(g) = Gateway::start(|_| {}).await else {
        return;
    };
    let a = g.caller(STOPS);
    let b = g.caller(B);
    let t = format!("t-{}", run_id());
    tenant(&a, &t, InferenceTenantPolicy::default()).await;
    let one = format!("i-{}", run_id());
    let two = format!("i-{}", run_id());
    a.register_instance(&one, &registration(&t, json!({})), None)
        .await
        .expect("register");
    a.register_instance(&two, &registration(&t, json!({ "group_id": null })), None)
        .await
        .expect("register without a group");
    let token = ever_one_plugin_inference_gateway::memory_token(&one).expect("token");
    let token_two = ever_one_plugin_inference_gateway::memory_token(&two).expect("token");
    let url = format!("{}/v1/messages", g.instance_base);
    let body = json!({ "model": "claude-sonnet-5-5", "max_tokens": 8, "messages": [] });
    let send = |http: reqwest::Client,
                bearer: Option<String>,
                body: Value,
                headers: Vec<(&'static str, String)>| {
        let url = url.clone();
        async move {
            let mut r = http.post(url).json(&body);
            if let Some(t) = bearer {
                r = r.bearer_auth(t);
            }
            for (k, v) in headers {
                r = r.header(k, v);
            }
            r.send().await.expect("call")
        }
    };
    let mine = g.instance_http(Some(&one));
    assert_eq!(
        send(mine.clone(), Some(token.clone()), body.clone(), vec![])
            .await
            .status(),
        200
    );
    // Authentication: no certificate, a wrong token, another instance's token, a mismatched header.
    assert_eq!(
        send(
            g.instance_http(None),
            Some(token.clone()),
            body.clone(),
            vec![]
        )
        .await
        .status(),
        401
    );
    assert_eq!(
        send(
            mine.clone(),
            Some("etlp_wrong".into()),
            body.clone(),
            vec![]
        )
        .await
        .status(),
        401
    );
    assert_eq!(
        send(mine.clone(), None, body.clone(), vec![])
            .await
            .status(),
        401
    );
    assert_eq!(
        send(mine.clone(), Some(token_two.clone()), body.clone(), vec![])
            .await
            .status(),
        401
    );
    assert_eq!(
        send(
            mine.clone(),
            Some(token.clone()),
            body.clone(),
            vec![("x-ever-instance", two.clone())]
        )
        .await
        .status(),
        401
    );
    // Policy: a model outside it is substituted; none on the wire is refused.
    let r = send(
        mine.clone(),
        Some(token.clone()),
        json!({ "model": "claude-opus-9", "max_tokens": 8, "messages": [] }),
        vec![],
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-ever-routed-from"], "claude-opus-9");
    let r = mine
        .post(format!("{}/v1/chat/completions", g.instance_base))
        .bearer_auth(&token)
        .header("x-ever-task-class", "cheap")
        .json(&json!({ "model": "gpt-5-codex", "messages": [] }))
        .send()
        .await
        .expect("chat");
    assert_eq!(r.status(), 403, "the cheap class has no OpenAI model");
    // A narrowed tenant layer applies to the next call.
    tenant(
        &a,
        &t,
        InferenceTenantPolicy {
            allowed_model_providers: Some(vec!["openai".into()]),
            ..InferenceTenantPolicy::default()
        },
    )
    .await;
    assert_eq!(
        send(mine.clone(), Some(token.clone()), body.clone(), vec![])
            .await
            .status(),
        403
    );
    tenant(&a, &t, InferenceTenantPolicy::default()).await;
    // Registration: an excluded or unpriced class is 422 with its reason.
    a.put_inference_client_policy(
        &t,
        "client-x",
        &InferenceClientPolicy {
            exclusions: vec!["anthropic".into(), "backup".into(), "openai".into()],
            ..InferenceClientPolicy::default()
        },
        None,
    )
    .await
    .expect("client layer");
    let excluded = a
        .register_instance(
            &format!("i-{}", run_id()),
            &registration(&t, json!({ "client_id": "client-x" })),
            None,
        )
        .await
        .expect_err("excluded");
    assert_eq!(code(&excluded), "class_unusable:excluded");
    let unpriced = a
        .register_instance(
            &format!("i-{}", run_id()),
            &registration(&t, json!({ "models": { "code": { "primary": "anthropic/claude-unpriced", "fallbacks": [] } } })),
            None,
        )
        .await
        .expect_err("unpriced");
    assert_eq!(code(&unpriced), "class_unusable:unpriced");
    // Kill switches: instance, then model providers (a stopped provider falls back to another).
    let kill = |scope: &str, id: &str| KillRequest {
        scope: scope.into(),
        id: id.into(),
        tenant_id: Some(t.clone()),
        reason: "e2e".into(),
        issued_by: "suite".into(),
    };
    let k = a.kill(&kill("instance", &one), None).await.expect("kill");
    let r = send(mine.clone(), Some(token.clone()), body.clone(), vec![]).await;
    assert_eq!(r.status(), 503);
    assert!(r.text().await.expect("body").contains("killed"));
    assert_eq!(
        send(
            g.instance_http(Some(&two)),
            Some(token_two.clone()),
            body.clone(),
            vec![]
        )
        .await
        .status(),
        200,
        "the other instance is untouched"
    );
    a.lift_kill(&k.kill_id, None).await.expect("lift");
    assert_eq!(
        send(mine.clone(), Some(token.clone()), body.clone(), vec![])
            .await
            .status(),
        200
    );
    let k1 = a
        .kill(&kill("model_provider", "anthropic"), None)
        .await
        .expect("kill provider");
    let before = g.backup.requests().len();
    let r = send(mine.clone(), Some(token.clone()), body.clone(), vec![]).await;
    assert_eq!(r.status(), 200, "served by the next provider");
    assert_eq!(g.backup.requests().len(), before + 1);
    let k2 = a
        .kill(&kill("model_provider", "backup"), None)
        .await
        .expect("kill backup");
    let r = send(mine.clone(), Some(token.clone()), body.clone(), vec![]).await;
    assert_eq!(r.status(), 503, "no Anthropic-wire provider left");
    for k in [k1, k2] {
        a.lift_kill(&k.kill_id, None).await.expect("lift");
    }
    // Tenancy: another caller sees nothing of this one's.
    assert_eq!(
        code(&b.kill(&kill("instance", &one), None).await.expect_err("B")),
        "not_found:"
    );
    assert_eq!(
        code(
            &b.usage(&UsageQuery {
                tenant_id: Some(t.clone()),
                ..UsageQuery::default()
            })
            .await
            .expect_err("B")
        ),
        "not_found:"
    );
    assert_eq!(
        code(
            &b.usage(&UsageQuery {
                instance_id: Some(one.clone()),
                ..UsageQuery::default()
            })
            .await
            .expect_err("B")
        ),
        "not_found:"
    );
    let global = KillRequest {
        scope: "global".into(),
        ..kill("instance", "all")
    };
    assert_eq!(
        code(&a.kill(&global, None).await.expect_err("global")),
        "forbidden:"
    );
    // A tenant's cap stops that tenant only.
    let capped = format!("t-{}", run_id());
    tenant(
        &a,
        &capped,
        InferenceTenantPolicy {
            daily_cap_usd: Some(Decimal::new(1, 3)),
            ..InferenceTenantPolicy::default()
        },
    )
    .await;
    let c1 = format!("i-{}", run_id());
    a.register_instance(&c1, &registration(&capped, json!({})), None)
        .await
        .expect("register");
    let http_c1 = g.instance_http(Some(&c1));
    let token_c1 = ever_one_plugin_inference_gateway::memory_token(&c1).expect("token");
    assert_eq!(
        send(
            http_c1.clone(),
            Some(token_c1.clone()),
            body.clone(),
            vec![]
        )
        .await
        .status(),
        200
    );
    let r = send(http_c1, Some(token_c1), body.clone(), vec![]).await;
    assert_eq!(r.status(), 429);
    let refusal: Value = r.json().await.expect("json");
    assert_eq!(
        (refusal["error"].as_str(), refusal["scope"].as_str()),
        (Some("spend_cap_reached"), Some("tenant"))
    );
    assert_eq!(
        send(mine.clone(), Some(token.clone()), body.clone(), vec![])
            .await
            .status(),
        200,
        "another tenant is untouched"
    );
    // Fallback on 529, recorded; never across an exclusion.
    g.anthropic.script([ProviderStep::Status(529)]);
    let r = send(mine.clone(), Some(token.clone()), body.clone(), vec![]).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers()["x-ever-routed-from"],
        "anthropic/claude-sonnet-5-5"
    );
    let hop: i16 = sqlx::query_scalar(
        "SELECT fallback_hop FROM p_inference_gateway.usage WHERE instance_id = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(&one)
    .fetch_one(g.app.inspect())
    .await
    .expect("usage row");
    assert_eq!(hop, 1);
    a.put_inference_client_policy(
        &t,
        "client-1",
        &InferenceClientPolicy {
            exclusions: vec!["backup".into()],
            ..InferenceClientPolicy::default()
        },
        None,
    )
    .await
    .expect("client layer");
    let backup_before = g.backup.requests().len();
    g.anthropic.script([ProviderStep::Status(529)]);
    let r = send(mine.clone(), Some(token.clone()), body.clone(), vec![]).await;
    assert_eq!(r.status(), 529, "no fallback across the client's exclusion");
    assert_eq!(g.backup.requests().len(), backup_before);
    // The body's model is bounded and printable; nothing is forwarded or charged.
    for bad in [
        json!({ "model": "claude\u{0}sonnet", "max_tokens": 8, "messages": [] }),
        json!({ "model": "m".repeat(200), "max_tokens": 8, "messages": [] }),
        json!([1, 2, 3]),
    ] {
        assert_eq!(
            send(mine.clone(), Some(token.clone()), bad, vec![])
                .await
                .status(),
            400
        );
    }
    // Tenancy is fixed for a registered instance.
    let moved = a
        .register_instance(
            &one,
            &registration(&t, json!({ "client_id": "client-2" })),
            None,
        )
        .await
        .expect_err("tenancy change");
    assert_eq!(code(&moved), "conflict:tenancy_fixed");
    // A kill switch also stops `count_tokens`.
    let k = a.kill(&kill("instance", &two), None).await.expect("kill");
    let r = g
        .instance_http(Some(&two))
        .post(format!("{}/v1/messages/count_tokens", g.instance_base))
        .bearer_auth(&token_two)
        .json(&json!({ "model": "claude-sonnet-5-5", "messages": [] }))
        .send()
        .await
        .expect("count");
    assert_eq!(r.status(), 503);
    a.lift_kill(&k.kill_id, None).await.expect("lift");
    a.lift_kill(&k.kill_id, None)
        .await
        .expect("lifting twice is a no-op");
    let lifted = events_of(&g, &a, &t)
        .await
        .iter()
        .filter(|e| e.kind == "kill.lifted" && e.data["kill_id"] == k.kill_id)
        .count();
    assert_eq!(lifted, 1, "one kill.lifted per lift");
    // A provider refusing the gateway's key: the instance gets a gateway error, never the body.
    let wrong = format!("i-{}", run_id());
    a.register_instance(
        &wrong,
        &registration(
            &t,
            json!({ "models": { "code": { "primary": "wrongkey/claude-sonnet-5-5", "fallbacks": [] } } }),
        ),
        None,
    )
    .await
    .expect("register");
    let r = g
        .instance_http(Some(&wrong))
        .post(&url)
        .bearer_auth(ever_one_plugin_inference_gateway::memory_token(&wrong).expect("token"))
        .json(&body)
        .send()
        .await
        .expect("call");
    assert_eq!(r.status(), 502);
    let text = r.text().await.expect("body");
    assert!(
        text.contains("upstream_refused") && !text.contains("fake provider"),
        "{text}"
    );
    // A stream the client leaves is still charged for what the provider generated.
    g.anthropic.script([ProviderStep::Slow(150)]);
    let mut stream = g
        .instance_http(Some(&two))
        .post(&url)
        .bearer_auth(&token_two)
        .json(&json!({ "model": "claude-sonnet-5-5", "stream": true, "max_tokens": 8, "messages": [] }))
        .send()
        .await
        .expect("stream");
    let _first = stream.chunk().await.expect("a first chunk");
    drop(stream);
    let mut charged = 0i64;
    for _ in 0..super::looks(250) {
        charged = sqlx::query_scalar(
            "SELECT coalesce(max(output_tokens), 0) FROM p_inference_gateway.usage
              WHERE instance_id = $1 AND created_at > now() - interval '1 minute'",
        )
        .bind(&two)
        .fetch_one(g.app.inspect())
        .await
        .expect("usage");
        if charged >= 42 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        charged, 42,
        "the abandoned stream was drained for its usage"
    );
    // Deregistration revokes the token.
    a.deregister_instance(&one, None).await.expect("deregister");
    assert_eq!(send(mine, Some(token), body, vec![]).await.status(), 401);
    assert!(
        ever_one_plugin_inference_gateway::memory_token(&one).is_none(),
        "the item is deleted"
    );
}

/// A7-9: tokens rotate; the previous one stays valid for the overlap, then expires. The test ends
/// the first token's life itself: a rotation serves every instance in the database, the other
/// tests' too, so on a busy machine a life of a few seconds ended before the next token came.
#[tokio::test(flavor = "multi_thread")]
async fn tokens_rotate_and_the_previous_one_expires_after_the_overlap() {
    let Some(g) = Gateway::start(|c| {
        c["rotate_after_s"] = json!(1);
        c["token_ttl_s"] = json!(3600);
    })
    .await
    else {
        return;
    };
    let a = g.caller(A);
    let t = format!("t-{}", run_id());
    tenant(&a, &t, InferenceTenantPolicy::default()).await;
    let instance = format!("i-{}", run_id());
    a.register_instance(&instance, &registration(&t, json!({})), None)
        .await
        .expect("register");
    let first = ever_one_plugin_inference_gateway::memory_token(&instance).expect("token");
    let give_up = tokio::time::Instant::now() + super::GIVE_UP;
    let second = loop {
        let token = ever_one_plugin_inference_gateway::memory_token(&instance).expect("token");
        if token != first {
            break token;
        }
        assert!(
            tokio::time::Instant::now() < give_up,
            "a new token was minted"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let http = g.instance_http(Some(&instance));
    let call = |tok: String| {
        let http = http.clone();
        let url = format!("{}/v1/models", g.instance_base);
        async move {
            http.get(url)
                .bearer_auth(tok)
                .send()
                .await
                .expect("models")
                .status()
        }
    };
    assert_eq!(call(second.clone()).await, 200, "the new token works");
    assert_eq!(call(first.clone()).await, 200, "and the previous one too");
    let hash = ever_one_plugin_inference_gateway::tokens::hash(&first);
    let in_its_life: bool = sqlx::query_scalar(
        "SELECT expires_at > now() AND expires_at <= now() + interval '1 hour'
           FROM p_inference_gateway.tokens WHERE token_hash = $1",
    )
    .bind(&hash)
    .fetch_one(g.app.inspect())
    .await
    .expect("the first token");
    assert!(
        in_its_life,
        "the first token ends with the life it was given"
    );
    sqlx::query("UPDATE p_inference_gateway.tokens SET expires_at = now() WHERE token_hash = $1")
        .bind(&hash)
        .execute(g.app.inspect())
        .await
        .expect("the first token's life ends");
    assert_eq!(call(first).await, 401, "the first token expires");
    assert_eq!(call(second).await, 200, "the new token still works");
}

/// Calls in flight are limited per instance (the bound on budget overshoot).
#[tokio::test(flavor = "multi_thread")]
async fn calls_in_flight_are_limited_per_instance() {
    let Some(g) = Gateway::start(|c| c["max_concurrent_per_instance"] = json!(1)).await else {
        return;
    };
    let a = g.caller(A);
    let t = format!("t-{}", run_id());
    tenant(&a, &t, InferenceTenantPolicy::default()).await;
    let instance = format!("i-{}", run_id());
    a.register_instance(&instance, &registration(&t, json!({})), None)
        .await
        .expect("register");
    let token = ever_one_plugin_inference_gateway::memory_token(&instance).expect("token");
    let http = g.instance_http(Some(&instance));
    let url = format!("{}/v1/messages", g.instance_base);
    g.anthropic.script([ProviderStep::Slow(200)]);
    let mut first = http
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({ "model": "claude-sonnet-5-5", "stream": true, "max_tokens": 8, "messages": [] }))
        .send()
        .await
        .expect("first");
    assert_eq!(first.status(), 200);
    let second = http
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({ "model": "claude-sonnet-5-5", "max_tokens": 8, "messages": [] }))
        .send()
        .await
        .expect("second");
    assert_eq!(second.status(), 429);
    assert!(
        second
            .text()
            .await
            .expect("body")
            .contains("concurrency_limit")
    );
    while first.chunk().await.expect("chunk").is_some() {}
    let mut freed = false;
    for _ in 0..super::looks(100) {
        let third = http
            .post(&url)
            .bearer_auth(&token)
            .json(&json!({ "model": "claude-sonnet-5-5", "max_tokens": 8, "messages": [] }))
            .send()
            .await
            .expect("third");
        if third.status() == 200 {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(freed, "the slot is released when the stream ends");
}
