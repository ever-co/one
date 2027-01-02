//! End-to-end tests of the assembled application against real Postgres: the router exactly as
//! `serve` builds it, driven through `tower::ServiceExt::oneshot` with a cookie jar, and the
//! worker's job step run in-line. Skipped (with a message) when `DATABASE_URL` is not set.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::too_many_lines,
    reason = "assertions in tests are the point; a skip message is for the human running them"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::app::{Assembled, assemble};
use crate::config::{Config, DbRolesConfig};
use crate::worker::{Jobs, WhenBusy, consume_as, consume_once, work_once};
use ever_one_db::roles::{DomainMap, RoleKey, RoleMode};

mod access;
#[cfg(all(
    feature = "plugin-app-document",
    feature = "plugin-deploy-fake",
    feature = "plugin-resources",
    feature = "plugin-hello"
))]
mod app_document;
#[cfg(feature = "plugin-approvals")]
mod approvals;
#[cfg(all(
    feature = "plugin-databases",
    feature = "plugin-db-fake",
    feature = "plugin-db-postgres",
    feature = "plugin-resources"
))]
#[cfg(all(feature = "plugin-backups", feature = "plugin-backup-fake"))]
mod backups;
#[cfg(all(feature = "plugin-backups", feature = "plugin-backup-s3"))]
mod backups_runs;
mod databases;
mod databases_ops;
#[cfg(all(
    feature = "plugin-notifications",
    feature = "plugin-notify-fake",
    feature = "plugin-webhooks"
))]
mod notifications;
mod roles;
#[cfg(all(feature = "plugin-volumes", feature = "plugin-resources"))]
mod volumes;

mod proofs;

mod sso;

mod hosting;

mod platform;

#[cfg(feature = "plugin-inference-gateway")]
mod inference;

#[cfg(feature = "plugin-apps")]
mod apps;

#[cfg(feature = "plugin-hello")]
mod programs;

// The worker's cron schedules (spec 040 decision 6).
mod cron;

// One-off runs (spec 040).
#[cfg(all(
    feature = "plugin-jobs",
    feature = "plugin-deploy-fake",
    feature = "plugin-hello"
))]
mod jobs;
// An app's jobs follow its releases (spec 040, A-H19-6).
#[cfg(all(
    feature = "plugin-jobs",
    feature = "plugin-deploy-fake",
    feature = "plugin-hello"
))]
mod jobs_app;
// Scheduled jobs' rows and history (spec 040).
#[cfg(all(
    feature = "plugin-jobs",
    feature = "plugin-deploy-fake",
    feature = "plugin-hello"
))]
mod jobs_scheduled;
// Auto-suspension, suspend and resume, and what the target hears of them (spec 040).
#[cfg(all(
    feature = "plugin-jobs",
    feature = "plugin-deploy-fake",
    feature = "plugin-hello"
))]
mod jobs_host_tasks;
#[cfg(all(
    feature = "plugin-jobs",
    feature = "plugin-deploy-fake",
    feature = "plugin-hello"
))]
mod jobs_list;
#[cfg(all(
    feature = "plugin-jobs",
    feature = "plugin-deploy-fake",
    feature = "plugin-hello"
))]
mod jobs_server_tasks;
#[cfg(all(
    feature = "plugin-jobs",
    feature = "plugin-deploy-fake",
    feature = "plugin-hello"
))]
mod jobs_suspend;
// The watch for unreported occurrences, the job events and retention (spec 040).
#[cfg(all(
    feature = "plugin-jobs",
    feature = "plugin-deploy-fake",
    feature = "plugin-hello"
))]
mod jobs_watch;

#[cfg(feature = "plugin-deploy-fake")]
mod routes;

#[cfg(all(feature = "plugin-resources", feature = "plugin-domains"))]
mod edge_names;
// The domain a deploy names, checked before anything is made, and a bind sent again (spec 083 /
// H62).
#[cfg(all(feature = "plugin-resources", feature = "plugin-domains"))]
mod domain_checks;

#[cfg(all(feature = "plugin-domains", feature = "plugin-dns-fake"))]
mod acme_dns01;
#[cfg(all(feature = "plugin-domains", feature = "plugin-dns-fake"))]
mod dns_address;
#[cfg(all(feature = "plugin-domains", feature = "plugin-dns-fake"))]
mod dns_write;
/// Log drains with the fake drain (spec 037 / H16).
#[cfg(all(
    feature = "plugin-logs",
    feature = "plugin-drain-fake",
    feature = "plugin-drain-http"
))]
mod logs_drains;
#[cfg(feature = "plugin-logs")]
mod logs_hosting;
/// Searching hosting lines (spec 037 / H16).
#[cfg(feature = "plugin-logs")]
mod logs_search;
/// Alert rules, their states, silences and the default rules (spec 037 / H16).
#[cfg(all(
    feature = "plugin-observe",
    feature = "plugin-notifications",
    feature = "plugin-notify-fake",
    feature = "plugin-webhooks"
))]
mod observe_alerts;
/// Built-in and custom dashboards and the metrics query (spec 037 / H16).
#[cfg(feature = "plugin-observe")]
mod observe_dashboards;
/// The events timeline from the outbox (spec 037 / H16).
#[cfg(all(
    feature = "plugin-observe",
    feature = "plugin-notifications",
    feature = "plugin-notify-fake",
    feature = "plugin-webhooks"
))]
mod observe_events;
#[cfg(all(feature = "plugin-observe", feature = "plugin-metrics-prom"))]
mod observe_exports;
/// One's dead-man switch, the heartbeat URL (spec 037 / H16).
#[cfg(feature = "plugin-observe")]
mod observe_heartbeat;
/// The `pg` metrics store passes the metrics contract's conformance (spec 037 / H16).
#[cfg(feature = "plugin-observe")]
mod observe_store;
/// Uptime checks from One's probe role, their incidents and events (spec 037 / H16).
#[cfg(all(
    feature = "plugin-observe",
    feature = "plugin-notifications",
    feature = "plugin-notify-fake",
    feature = "plugin-webhooks"
))]
mod observe_uptime;
/// The automatic uptime checks of production routes (spec 037 / H16).
#[cfg(all(
    feature = "plugin-observe",
    feature = "plugin-resources",
    feature = "plugin-domains",
    feature = "plugin-jobs",
    feature = "plugin-deploy-fake",
    feature = "plugin-hello"
))]
mod observe_uptime_auto;
#[cfg(all(feature = "plugin-resources", feature = "plugin-previews"))]
mod previews;
#[cfg(feature = "plugin-resources")]
mod resources;
mod sources;
#[cfg(all(
    feature = "plugin-secrets",
    feature = "plugin-secrets-ever",
    feature = "plugin-resources"
))]
mod variables;

#[cfg(feature = "plugin-deploy-fake")]
mod targets;

#[cfg(all(feature = "plugin-deploy-fake", feature = "plugin-resources"))]
mod placement;

#[cfg(all(
    feature = "plugin-compute",
    feature = "plugin-billing",
    feature = "plugin-payments-fake"
))]
mod link;

#[cfg(all(
    feature = "plugin-compute",
    feature = "plugin-billing",
    feature = "plugin-payments-fake"
))]
mod sandbox;

#[cfg(all(
    feature = "plugin-compute",
    feature = "plugin-billing",
    feature = "plugin-payments-fake",
    feature = "plugin-hello"
))]
mod bootstrap;

#[cfg(all(
    feature = "plugin-deploy-fake",
    feature = "plugin-resources",
    feature = "plugin-hello"
))]
mod rollouts;

#[cfg(all(
    feature = "plugin-deploy-fake",
    feature = "plugin-resources",
    feature = "plugin-hello"
))]
mod pipeline;

#[cfg(all(feature = "plugin-kubernetes", feature = "plugin-compute"))]
mod kubernetes;

#[cfg(all(feature = "plugin-discovery", feature = "plugin-discovery-fake"))]
mod discovery;

#[cfg(all(
    feature = "plugin-sources",
    feature = "plugin-vcs-fake",
    feature = "plugin-preflight-fake",
    feature = "plugin-deploy-flow",
    feature = "plugin-compute",
    feature = "plugin-resources"
))]
mod deploy_flow;
#[cfg(all(feature = "plugin-flows", feature = "plugin-flow-steps-fake"))]
mod flows;
#[cfg(all(
    feature = "plugin-secrets-openbao",
    any(
        all(feature = "plugin-flows", feature = "plugin-flow-steps-fake"),
        all(
            feature = "plugin-secrets",
            feature = "plugin-secrets-ever",
            feature = "plugin-resources"
        )
    )
))]
mod openbao_kv;

#[cfg(all(
    feature = "plugin-discovery",
    feature = "plugin-kubernetes",
    feature = "plugin-compute",
    feature = "plugin-mcp"
))]
mod discovery_kubernetes;

#[cfg(all(
    feature = "plugin-discovery",
    feature = "plugin-discovery-node",
    feature = "plugin-compute",
    feature = "plugin-billing",
    feature = "plugin-payments-fake"
))]
mod discovery_node;

#[cfg(all(
    feature = "plugin-discovery",
    feature = "plugin-discovery-fake",
    feature = "plugin-account-fake",
    feature = "plugin-accounts",
    feature = "plugin-secrets-ever"
))]
mod accounts;

#[cfg(all(feature = "plugin-registry", feature = "plugin-registry-fake"))]
mod registry;

#[cfg(all(
    feature = "plugin-builds",
    feature = "plugin-registry",
    feature = "plugin-registry-fake",
    feature = "plugin-builder-fake"
))]
mod builds;

#[cfg(all(
    feature = "plugin-builds",
    feature = "plugin-registry",
    feature = "plugin-registry-fake",
    feature = "plugin-builder-fake",
    feature = "plugin-logs"
))]
mod builds_running;

#[cfg(all(
    feature = "plugin-builds",
    feature = "plugin-registry",
    feature = "plugin-registry-fake",
    feature = "plugin-builder-fake"
))]
mod builds_strategies;

#[cfg(all(
    feature = "plugin-builds",
    feature = "plugin-registry",
    feature = "plugin-registry-fake",
    feature = "plugin-builder-fake"
))]
mod builds_supply;

/// A test app. `pub(crate)` with the helpers below, so the credential-gated live tier
/// (`crate::live`, R144) runs on the same harness without being part of this suite.
pub(crate) struct App {
    pub(crate) assembled: Assembled,
    jobs: Jobs,
    /// Role modes: a superuser pool on the app's database, for what a test checks or sets up
    /// behind the API ([`App::inspect`]).
    admin: Option<sqlx::PgPool>,
    /// Held for the test's life: at most [`apps_at_once`] apps hold database connections.
    _slot: Slot,
}

/// Test apps alive at once (`ONE_E2E_APPS_AT_ONCE`, default 10). Each holds a pool of up to 6
/// connections, plus LISTEN for the fan-out tests, and Postgres allows 100: forty apps at once
/// ran out. Under `ONE_E2E_DB_ROLES=isolated` each also has a pool per plugin domain, empty until
/// its plugin asks (boot closes the connection it checks each login on): use 2.
fn apps_at_once() -> usize {
    std::env::var("ONE_E2E_APPS_AT_ONCE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(10)
}

/// One seal key for every test app. They share a database and its job queue, and any app may
/// claim another's sealed job (queued mail), so they must all open it, as an installation's
/// processes do with one `ONE_SEAL_KEYS`. The public key: tests only, and the `justfile`'s local
/// stack, which shares the test database (`serve` refuses it anywhere else).
const E2E_SEAL_KEYS: &str = crate::app::PUBLIC_SEAL_KEYS;

/// The test database.
fn database_url() -> Option<String> {
    std::env::var("DATABASE_URL").ok()
}

/// The role mode the whole suite runs in (`ONE_E2E_DB_ROLES`: `off`, the default, `split` or
/// `isolated`; spec 010). A grant the plan misses shows up as a test failing with `42501`.
fn suite_roles() -> RoleMode {
    std::env::var("ONE_E2E_DB_ROLES")
        .ok()
        .map(|v| RoleMode::parse(&v).expect("ONE_E2E_DB_ROLES is off, split or isolated"))
        .unwrap_or_default()
}

/// The suite's role prefix and key in a role mode. Fixed, because the roles outlive a run as the
/// database does; loopback only, like the database's own password.
const SUITE_PREFIX: &str = "one_e2e";
const SUITE_KEY: [u8; 32] = *b"ever-one-e2e-role-key-not-secret";

/// Where the suite's apps connect, and as whom: `DATABASE_URL` in `off`; in a role mode the
/// database `one_e2e_<mode>` beside it, created, bootstrapped and migrated once per process and
/// reached through the core login (the developer's own database is left alone).
async fn database() -> Option<(String, DbRolesConfig)> {
    static READY: tokio::sync::OnceCell<(String, DbRolesConfig)> =
        tokio::sync::OnceCell::const_new();
    let url = database_url()?;
    let mode = suite_roles();
    if mode == RoleMode::Off {
        return Some((url, DbRolesConfig::off()));
    }
    let ready = READY
        .get_or_init(|| async {
            let scratch = crate::db_roles::RoleScratch::named(
                &url,
                &format!("one_e2e_{}", mode.as_str()),
                SUITE_PREFIX,
                RoleKey::from_bytes(SUITE_KEY),
            )
            .await
            .expect("the suite's role database");
            let mut roles = DbRolesConfig::off();
            roles.plugin_max_connections = std::env::var("ONE_DB_PLUGIN_MAX_CONNECTIONS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2);
            let config = scratch.config(
                &base_config(String::new(), roles, "http://localhost:8970", &json!({})),
                mode,
                DomainMap::default(),
            );
            scratch
                .provision(&config)
                .await
                .expect("bootstrap and migrate the suite's role database");
            (config.database_url, config.db_roles)
        })
        .await;
    Some(ready.clone())
}

/// The configuration most tests run with.
/// One stand-in Doppler API for the whole test process (spec 030 / H09). Polls
/// (`secrets.external_poll`) and consumers are installation-wide and every test shares the
/// database, so whichever test app runs them must reach the Doppler a test set up: every app is
/// configured with this one, on a thread of its own so it outlives each test's runtime. Secrets are
/// kept per token: `GET /v3/configs/config/secrets/download|names` for project `billing`, config
/// `prd`.
pub(crate) mod doppler {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock};

    use axum::http::StatusCode;
    use serde_json::{Value, json};

    /// token → name → value.
    static SECRETS: Mutex<BTreeMap<String, BTreeMap<String, String>>> = Mutex::new(BTreeMap::new());

    /// The stand-in's address, started on first use.
    pub(crate) fn base() -> &'static str {
        static BASE: OnceLock<String> = OnceLock::new();
        BASE.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    tx.send(format!(
                        "http://127.0.0.1:{}",
                        listener.local_addr().unwrap().port()
                    ))
                    .unwrap();
                    let router = axum::Router::new().route(
                        "/v3/configs/config/secrets/{what}",
                        axum::routing::get(read),
                    );
                    let _ = axum::serve(listener, router).await;
                });
            });
            rx.recv().unwrap()
        })
    }

    /// Sets a secret readable with `token`.
    pub(crate) fn put(token: &str, name: &str, value: &str) {
        SECRETS
            .lock()
            .unwrap()
            .entry(token.to_owned())
            .or_default()
            .insert(name.to_owned(), value.to_owned());
    }

    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "an axum handler is an async fn"
    )]
    async fn read(
        axum::extract::Path(what): axum::extract::Path<String>,
        axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
        headers: axum::http::HeaderMap,
    ) -> (StatusCode, axum::Json<Value>) {
        let token = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or_default();
        let all = SECRETS.lock().unwrap();
        let Some(secrets) = all.get(token) else {
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(json!({ "messages": ["Invalid Auth token"] })),
            );
        };
        if query.get("project").map(String::as_str) != Some("billing")
            || query.get("config").map(String::as_str) != Some("prd")
        {
            return (
                StatusCode::NOT_FOUND,
                axum::Json(json!({ "messages": ["Could not find requested config"] })),
            );
        }
        match what.as_str() {
            "download" => (StatusCode::OK, axum::Json(json!(secrets))),
            "names" => (
                StatusCode::OK,
                axum::Json(json!({ "names": secrets.keys().collect::<Vec<_>>() })),
            ),
            _ => (StatusCode::NOT_FOUND, axum::Json(json!({}))),
        }
    }
}

/// One stand-in AWS Secrets Manager for the whole test process, for the reason of [`doppler`]:
/// `secretsmanager.GetSecretValue` behind a request signed for `eu-central-1`, secrets per access
/// key id, each with its versions (`ver-<n>`).
pub(crate) mod aws {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock};

    use axum::http::StatusCode;
    use serde_json::{Value, json};

    /// access key id → secret name → versions, oldest first.
    static SECRETS: Mutex<BTreeMap<String, BTreeMap<String, Vec<String>>>> =
        Mutex::new(BTreeMap::new());

    /// The stand-in's address, started on first use.
    pub(crate) fn base() -> &'static str {
        static BASE: OnceLock<String> = OnceLock::new();
        BASE.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    tx.send(format!(
                        "http://127.0.0.1:{}",
                        listener.local_addr().unwrap().port()
                    ))
                    .unwrap();
                    let router = axum::Router::new().route("/", axum::routing::post(call));
                    let _ = axum::serve(listener, router).await;
                });
            });
            rx.recv().unwrap()
        })
    }

    /// Adds a version of a secret readable with access key `key_id`.
    pub(crate) fn put(key_id: &str, name: &str, text: &str) {
        SECRETS
            .lock()
            .unwrap()
            .entry(key_id.to_owned())
            .or_default()
            .entry(name.to_owned())
            .or_default()
            .push(text.to_owned());
    }

    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "an axum handler is an async fn"
    )]
    async fn call(headers: axum::http::HeaderMap, body: String) -> (StatusCode, axum::Json<Value>) {
        // AWS's own content type (`application/x-amz-json-1.1`) is not `application/json`.
        let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let text = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
        };
        let signed = text("authorization");
        let key_id = signed
            .strip_prefix("AWS4-HMAC-SHA256 Credential=")
            .and_then(|rest| rest.split('/').next())
            .unwrap_or_default();
        let all = SECRETS.lock().unwrap();
        let Some(secrets) = all.get(key_id).filter(|_| {
            text("x-amz-target") == "secretsmanager.GetSecretValue"
                && signed.contains("/eu-central-1/secretsmanager/aws4_request")
        }) else {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "__type": "InvalidSignatureException" })),
            );
        };
        let missing = (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "__type": "ResourceNotFoundException" })),
        );
        let Some(versions) = secrets.get(body["SecretId"].as_str().unwrap_or_default()) else {
            return missing;
        };
        let n = match body["VersionId"].as_str() {
            Some(id) => id
                .strip_prefix("ver-")
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(0),
            None => versions.len(),
        };
        match versions.get(n.wrapping_sub(1)) {
            Some(text) => (
                StatusCode::OK,
                axum::Json(json!({ "SecretString": text, "VersionId": format!("ver-{n}") })),
            ),
            None => missing,
        }
    }
}

fn base_config(
    database_url: String,
    db_roles: DbRolesConfig,
    public_url: &str,
    extra: &Value,
) -> Config {
    let mut plugins = json!({
            "mail": { "capture": true, "transport": "log" },
            "model-fake": { "enabled": true },
            "vcs-fake": { "enabled": true },
            "dns-fake": { "enabled": true },
            "backup-fake": { "enabled": true },
            // Every app declares its `fake.*` events: the notifications router is shared by all
            // test apps.
            "notify-fake": { "enabled": true },
            "deploy-fake": { "enabled": true, "delay_ms": 20 },
            // Every app registers it: billing's hint consumer is shared by all test apps.
            "payments-fake": { "enabled": true },
            // Only the served tests run work that calls back (consumers share the database).
            "renderer-zero": { "enabled": false },
            "integrations": { "enabled": false },
            "storage-fs": { "root": std::env::temp_dir().join("ever-one-e2e-storage").to_string_lossy() },
            "assistant": { "gateway": "fake" },
            // Spec 009: the adapter hands out the fake host's user tokens.
            "ever-auth": { "github_provider": "fake" },
            // Every app, as every process of an installation: a poll or a consumer of any test
            // app reaches the Doppler another test set up (spec 030).
            "secrets-doppler": { "api_base": doppler::base() },
            "secrets-aws": { "api_base": aws::base() }
    });
    if let (Some(p), Some(e)) = (plugins.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            p.insert(k.clone(), v.clone());
        }
    }
    Config {
        database_url,
        db_roles,
        bind: "127.0.0.1:0".parse().unwrap(),
        web_dir: PathBuf::from("does-not-exist"),
        public_url: public_url.into(),
        // Six: discovery runs at most a third of the pool's adoptions at once, and its tests run
        // two at once.
        db_max_connections: 6,
        seal_keys: Some(E2E_SEAL_KEYS.into()),
        client_address: ever_one_http_api::ClientAddressRule::default(),
        login_providers: None,
        plugins,
    }
}

/// A finished test's app is never freed: its plugins hold each other through the shared resource
/// slots (harmless with one app per process). Its pools are closed here instead, or every test
/// would keep its connections until the process ends and some forty apps exhaust Postgres's 100.
/// The tests run on a multi-thread runtime so the close can be awaited from `drop`; [`slots`]
/// refuses an app on any other before it connects.
impl Drop for App {
    fn drop(&mut self) {
        let pools = self.assembled.pools.clone();
        let admin = self.admin.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current()
            && runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(|| {
                runtime.block_on(async {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                        pools.close().await;
                        if let Some(admin) = admin {
                            admin.close().await;
                        }
                    })
                    .await;
                });
            });
        }
    }
}

/// A test's share of the suite's app budget ([`apps_at_once`]), held for an app's life.
///
/// A test's first app waits for its slots. Every further app the same test asks for while one of
/// its apps is alive takes none: a test that holds a slot and waits for another can wait forever.
/// Two tests that each hold one of `ONE_E2E_APPS_AT_ONCE=2` slots and ask for a second, or one test
/// that needs three replicas at once, hold every slot and wait on each other, and the whole suite
/// stops behind them with no error. The test is told apart by its thread's name, which libtest sets
/// to the test's path.
pub(crate) struct Slot {
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
    holder: Option<String>,
}

/// How many apps each test holds now, by test.
fn held() -> std::sync::MutexGuard<'static, BTreeMap<String, usize>> {
    static HELD: std::sync::Mutex<BTreeMap<String, usize>> = std::sync::Mutex::new(BTreeMap::new());
    HELD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Drop for Slot {
    fn drop(&mut self) {
        let Some(holder) = &self.holder else { return };
        let mut counts = held();
        if let Some(n) = counts.get_mut(holder) {
            *n -= 1;
            if *n == 0 {
                counts.remove(holder);
            }
        }
    }
}

/// The test the current thread runs: libtest names a test's thread after it (`main` when tests
/// run one at a time). A runtime's worker threads are shared by name, so they are no one's.
fn current_test() -> Option<String> {
    std::thread::current()
        .name()
        .filter(|name| name.contains("::") || *name == "main")
        .map(str::to_owned)
}

/// A slot for one test app (tests run on separate runtimes; the semaphore needs none).
async fn slot() -> Slot {
    slots(1).await
}

/// `n` slots at once, for an app that holds as many connections as several (an `isolated` app
/// connects each plugin domain it verifies). Free for a test that already holds an app ([`Slot`]).
async fn slots(n: usize) -> Slot {
    static SLOTS: std::sync::LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| {
            std::sync::Arc::new(tokio::sync::Semaphore::new(apps_at_once()))
        });
    // Before any connection: an app's pools are closed when it is dropped, with `block_in_place`
    // ([`App`]'s `Drop`), and a current-thread runtime has none. There they stayed open, and the
    // app, never freed, held its connections until the process ended, outside every slot.
    assert!(
        tokio::runtime::Handle::try_current()
            .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread),
        "a test app needs a multi-thread runtime (`#[tokio::test(flavor = \"multi_thread\", \
         worker_threads = 2)]`): on a current-thread one its pools are never closed, and its \
         connections stay open until the test process ends"
    );
    let holder = current_test();
    if let Some(holder) = &holder {
        let mut counts = held();
        if let Some(count) = counts.get_mut(holder) {
            *count += 1;
            return Slot {
                _permit: None,
                holder: Some(holder.clone()),
            };
        }
    }
    let n = u32::try_from(n.clamp(1, apps_at_once())).unwrap_or(1);
    let acquire = SLOTS.clone().acquire_many_owned(n);
    tokio::pin!(acquire);
    let permit = loop {
        if let Ok(permit) =
            tokio::time::timeout(std::time::Duration::from_secs(300), &mut acquire).await
        {
            break permit.expect("the semaphore is never closed");
        }
        // A long wait names who holds the slots, so a stuck suite says which test to look at.
        eprintln!(
            "{} has waited 5 minutes for {n} of {} app slots; held by {:?}",
            holder.as_deref().unwrap_or("a task"),
            apps_at_once(),
            held().keys().collect::<Vec<_>>()
        );
    };
    if let Some(holder) = &holder {
        *held().entry(holder.clone()).or_default() += 1;
    }
    Slot {
        _permit: Some(permit),
        holder,
    }
}

async fn app() -> Option<App> {
    app_with("http://localhost:8970", json!({})).await
}

/// A test app leaves none of its connections open behind it, whatever runtime its test runs on.
/// [`App`]'s `Drop` closes its pools with `block_in_place`, which only a multi-thread runtime has:
/// on `#[tokio::test]`'s current-thread runtime the close would be skipped, and the app, never
/// freed, would keep its connections until the test process ended, unseen by the app slots. Twenty
/// tests run so, nine of them made by a conformance macro; the eight registry ones alone would
/// leave 27 of Postgres's 100 behind, and the apps after them would fail with "pool timed out while
/// waiting for an open connection". A plain `#[test]` with a runtime of its own, so what is left is
/// counted after that runtime is gone. In `off` only: the role modes name connections by domain,
/// not by test.
#[test]
fn an_app_on_a_current_thread_runtime_leaves_no_connection_behind() {
    let Some(url) = database_url() else {
        eprintln!("DATABASE_URL not set; skipping (run `just db`)");
        return;
    };
    if suite_roles() != RoleMode::Off {
        return;
    }
    let label = label();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async { drop(app().await) });
    }));
    let left: i64 = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let pool = ever_one_db::connect(&url, 1).await.expect("connect");
            // A backend ends a moment after its client closes the connection.
            let deadline = tokio::time::Instant::now() + GIVE_UP;
            let left = loop {
                let left: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity WHERE application_name = $1",
                )
                .bind(&label)
                .fetch_one(&pool)
                .await
                .unwrap();
                if left == 0 || tokio::time::Instant::now() > deadline {
                    break left;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            };
            pool.close().await;
            left
        });
    assert_eq!(
        left, 0,
        "connections of an app dropped on a current-thread runtime are still open (`{label}`)"
    );
    let refusal = outcome.expect_err("a test app on a current-thread runtime is refused");
    let message = refusal
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| refusal.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(message.contains("multi-thread runtime"), "{message}");
}

/// When a test stops waiting for something that has no time to keep. It ends a test that hangs, and
/// measures nothing: where several suites share a machine, one transaction that makes a hundred
/// roles ran for more than 30 seconds.
const GIVE_UP: std::time::Duration = std::time::Duration::from_mins(5);

/// How often a wait looks for what it waits for, `every_ms` apart, before [`GIVE_UP`] has passed:
/// `for _ in 0..looks(25)`. A wait says what it waits for and how often it looks, never how long a
/// machine may take.
const fn looks(every_ms: u64) -> u64 {
    GIVE_UP.as_secs() * 1000 / every_ms
}

/// Runs a test whose steps have to keep to a time it sets itself (a window, a lease): with `short`,
/// and, when that fails, once more with `long`. A machine that stands still for longer than the
/// short time breaks the order of the steps by itself. Code that breaks it does so with both.
async fn with_a_longer_time<T, F>(short: T, long: T, test: impl Fn(T) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    if tokio::spawn(test(short)).await.is_err() {
        test(long).await;
    }
}

/// Waits until every transaction that had started by now has finished: durable consumers read only
/// events below the oldest running transaction (`ever_one_db::read_after`), and the tests share the
/// database with each other's writers.
async fn wait_for_the_horizon(pool: &sqlx::PgPool) {
    let now: String = sqlx::query_scalar("SELECT pg_snapshot_xmax(pg_current_snapshot())::text")
        .fetch_one(pool)
        .await
        .expect("the snapshot");
    let deadline = tokio::time::Instant::now() + GIVE_UP;
    loop {
        let passed: bool =
            sqlx::query_scalar("SELECT pg_snapshot_xmin(pg_current_snapshot()) >= $1::xid8")
                .bind(&now)
                .fetch_one(pool)
                .await
                .expect("the snapshot");
        if passed {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "a transaction stayed open for {GIVE_UP:?}, holding every durable consumer back. {}",
            horizon_holders(pool).await
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// Who holds the horizon back, for [`wait_for_the_horizon`]'s panic: the three sessions with the
/// oldest transaction ids still open, in any database of the cluster (the horizon is the
/// cluster's), and the oldest prepared transaction. For each session it gives the database, its
/// `application_name` (the test's name in `off`, [`labelled`]), pid, state, what it waits on and
/// who blocks it, when its transaction started, and the first 200 characters of its statement
/// with every literal masked ([`masked_sql`]). It reads as `DATABASE_URL`'s user where it can:
/// `pg_stat_activity` shows another role's statement only to a superuser.
async fn horizon_holders(pool: &sqlx::PgPool) -> String {
    holders_report(pool, 3).await
}

/// [`horizon_holders`] for the `limit` oldest sessions.
async fn holders_report(pool: &sqlx::PgPool, limit: i64) -> String {
    use std::fmt::Write as _;

    use sqlx::Connection as _;
    use sqlx::Row as _;
    const SESSIONS: &str = "SELECT coalesce(datname::text, '-') AS db,
               coalesce(nullif(application_name, ''), '-') AS app, pid,
               coalesce(state, '-') AS state, backend_type,
               coalesce(wait_event_type || '/' || wait_event, '-') AS waits,
               pg_blocking_pids(pid)::text AS blocked_by,
               coalesce(to_char(xact_start, 'HH24:MI:SS.MS'), '-') AS started,
               coalesce(EXTRACT(EPOCH FROM now() - xact_start)::float8, 0) AS open_for,
               coalesce(query, '') AS query
          FROM pg_stat_activity
         WHERE backend_xid IS NOT NULL AND pid <> pg_backend_pid()
         ORDER BY age(backend_xid) DESC
         LIMIT $1";
    const PREPARED: &str = "SELECT gid, database::text AS db, prepared::text AS at
          FROM pg_prepared_xacts ORDER BY age(transaction) DESC LIMIT 1";
    let mut admin = None;
    if let Some(url) = database_url() {
        admin = sqlx::PgConnection::connect(&url).await.ok();
    }
    let (sessions, prepared) = if let Some(conn) = admin.as_mut() {
        (
            sqlx::query(SESSIONS)
                .bind(limit)
                .fetch_all(&mut *conn)
                .await,
            sqlx::query(PREPARED).fetch_optional(&mut *conn).await,
        )
    } else {
        (
            sqlx::query(SESSIONS).bind(limit).fetch_all(pool).await,
            sqlx::query(PREPARED).fetch_optional(pool).await,
        )
    };
    let mut report = String::new();
    match sessions {
        Ok(rows) if rows.is_empty() => {
            report.push_str("No session holds a transaction id now (it ended as the wait did).");
        }
        Ok(rows) => {
            report.push_str("Oldest open transactions:");
            for row in &rows {
                let query: String = row.get("query");
                let _ = write!(
                    report,
                    "\n  db={} app={} pid={} state={} type={} waits={} blocked_by={} \
                     started={} ({:.1} s open) query: {}",
                    row.get::<String, _>("db"),
                    row.get::<String, _>("app"),
                    row.get::<i32, _>("pid"),
                    row.get::<String, _>("state"),
                    row.get::<String, _>("backend_type"),
                    row.get::<String, _>("waits"),
                    row.get::<String, _>("blocked_by"),
                    row.get::<String, _>("started"),
                    row.get::<f64, _>("open_for"),
                    masked_sql(&query, 200),
                );
            }
        }
        Err(error) => {
            let _ = write!(report, "The open transactions are unknown: {error}");
        }
    }
    match prepared {
        Ok(Some(row)) => {
            let _ = write!(
                report,
                "\nOldest prepared transaction: gid={} db={} prepared at {}",
                row.get::<String, _>("gid"),
                row.get::<String, _>("db"),
                row.get::<String, _>("at"),
            );
        }
        Ok(None) => {}
        Err(error) => {
            let _ = write!(report, "\nPrepared transactions unknown: {error}");
        }
    }
    if let Some(conn) = admin {
        let _closed = conn.close().await;
    }
    report
}

/// `sql` with every quoted literal and dollar-quoted body masked (`'…'`, `$tag$…$tag$`), cut to
/// `max` characters: a statement built with `format!` may carry a value no log may show. Quoted
/// identifiers and comments are copied (an apostrophe in them opens no literal); `E'…'` literals
/// take backslash escapes; an unterminated literal masks the rest.
fn masked_sql(sql: &str, max: usize) -> String {
    let b = sql.as_bytes();
    let word = |at: usize| b[at].is_ascii_alphanumeric() || b[at] == b'_';
    let mut out = String::new();
    let mut copied = 0;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' => {
                let escapes = i > 0 && matches!(b[i - 1], b'E' | b'e') && (i < 2 || !word(i - 2));
                out.push_str(&sql[copied..i]);
                out.push_str("'…'");
                i = quoted_end(b, i + 1, b'\'', escapes);
                copied = i;
            }
            b'"' => i = quoted_end(b, i + 1, b'"', false),
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i = sql[i..].find('\n').map_or(b.len(), |n| i + n);
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = sql[i + 2..].find("*/").map_or(b.len(), |n| i + 2 + n + 2);
            }
            b'$' if i == 0 || !word(i - 1) => match dollar_tag(&sql[i..]) {
                Some(tag) => {
                    out.push_str(&sql[copied..i]);
                    out.push_str(tag);
                    out.push('…');
                    out.push_str(tag);
                    let body = i + tag.len();
                    i = sql[body..]
                        .find(tag)
                        .map_or(b.len(), |n| body + n + tag.len());
                    copied = i;
                }
                None => i += 1,
            },
            _ => i += 1,
        }
    }
    out.push_str(&sql[copied..]);
    out.chars().take(max).collect()
}

/// Where a quoted run that opened just before `from` ends (past its closing `quote`; a doubled
/// quote is one character of it, and with `escapes` a backslash escapes the next byte).
fn quoted_end(b: &[u8], from: usize, quote: u8, escapes: bool) -> usize {
    let mut j = from;
    while j < b.len() {
        if escapes && b[j] == b'\\' {
            j += 2;
        } else if b[j] == quote {
            if b.get(j + 1) == Some(&quote) {
                j += 2;
            } else {
                return j + 1;
            }
        } else {
            j += 1;
        }
    }
    b.len()
}

/// The dollar-quote tag `s` starts with (`$$` or `$name$`), if it is one: `$1` is a parameter.
fn dollar_tag(s: &str) -> Option<&str> {
    let end = s[1..].find('$')? + 1;
    let name = &s[1..end];
    let starts = name
        .chars()
        .next()
        .is_none_or(|c| c.is_ascii_alphabetic() || c == '_');
    (starts && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then_some(&s[..=end])
}

/// The guard's report names a session that holds a transaction id open: its pid, its state and
/// its statement with the literal masked, and in `off` the test it belongs to (`labelled`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_horizon_report_names_who_holds_a_transaction_open() {
    let Some(app) = app().await else { return };
    let mut held = app.inspect().begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *held)
        .await
        .unwrap();
    sqlx::query("SELECT txid_current(), 'not-for-a-log'")
        .execute(&mut *held)
        .await
        .unwrap();
    let report = holders_report(app.inspect(), 1000).await;
    held.rollback().await.unwrap();
    let line = report
        .lines()
        .find(|line| line.contains(&format!(" pid={pid} ")))
        .unwrap_or_else(|| panic!("pid {pid} is not named: {report}"));
    assert!(line.contains("state=idle in transaction"), "{line}");
    assert!(line.contains("query: SELECT txid_current(), '…'"), "{line}");
    assert!(!report.contains("not-for-a-log"), "{report}");
    if suite_roles() == RoleMode::Off {
        assert!(
            line.contains("app=e2e::the_horizon_report_names_who_holds_a_transaction_open"),
            "{line}"
        );
    }
}

#[test]
fn a_statement_in_a_report_shows_no_literal() {
    let cases = [
        (
            "SELECT 1 FROM t WHERE a = 'secret' AND b = $1",
            "SELECT 1 FROM t WHERE a = '…' AND b = $1",
        ),
        ("SELECT 'it''s', 2", "SELECT '…', 2"),
        (r"SELECT E'a\'b' || 'c'", "SELECT E'…' || '…'"),
        ("DO $body$ BEGIN secret; END $body$", "DO $body$…$body$"),
        ("SELECT $$x$$, $2", "SELECT $$…$$, $2"),
        ("-- don't\nSELECT 'x'", "-- don't\nSELECT '…'"),
        ("/* it's */ SELECT 'x'", "/* it's */ SELECT '…'"),
        (
            r#"SELECT "it's" FROM t WHERE a = 'x'"#,
            r#"SELECT "it's" FROM t WHERE a = '…'"#,
        ),
        ("ALTER ROLE r PASSWORD 'abc", "ALTER ROLE r PASSWORD '…'"),
        ("SELECT a$1$ FROM t", "SELECT a$1$ FROM t"),
    ];
    for (sql, masked) in cases {
        assert_eq!(masked_sql(sql, 200), masked, "{sql}");
    }
    assert_eq!(masked_sql("SELECT 'é' || 123456", 12), "SELECT '…' |");
}

/// `url` with `application_name` set to the running test's name (its tail, within Postgres' 63
/// bytes; a test runs on a thread named after it), so [`horizon_holders`] names the test whose
/// app holds a transaction open. Only in `off`: the role modes name each pool by its domain.
fn labelled(url: &str) -> String {
    let label = label();
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}application_name={label}")
}

/// The `application_name` [`labelled`] gives the current test's connections: its thread's name,
/// the last 63 characters Postgres keeps.
fn label() -> String {
    let thread = std::thread::current();
    let name: String = thread
        .name()
        .unwrap_or("e2e")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == ':' {
                c
            } else {
                '_'
            }
        })
        .collect();
    name[name.len().saturating_sub(63)..].to_owned()
}

/// How long [`drain_one`] runs one consumer before it gives up. A drain stops at the first pass
/// that reads nothing, and in a full run other tests' events can keep every pass busy; past this it
/// panics, naming the consumer and its lag, instead of waiting for the suite to go quiet. It is
/// generous on purpose: it catches a drain that never ends, not a slow one.
const DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

/// How often [`drain_one`] takes a pass again that Postgres ended for a reason of the moment.
const PASSES_TAKEN_AGAIN: u32 = 3;

/// Whether Postgres ended a pass for a reason of the moment: of two transactions that waited for
/// each other it ended this one (40P01), or it could not order it with another (40001). The tests
/// share one database, so another test's transaction can be the other one. The worker takes such a
/// pass again on its next round (`consumer_loop`), and the event counts one failure.
fn ended_for_the_moment(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("deadlock detected") || text.contains("could not serialize access")
}

#[test]
fn only_a_deadlock_or_an_order_postgres_could_not_keep_is_taken_again() {
    let from_postgres = |what: &str| {
        anyhow::anyhow!("upstream postgres: database: error returned from database: {what}")
    };
    assert!(ended_for_the_moment(&from_postgres("deadlock detected")));
    assert!(ended_for_the_moment(&from_postgres(
        "could not serialize access due to concurrent update"
    )));
    assert!(!ended_for_the_moment(&from_postgres(
        "duplicate key value violates unique constraint"
    )));
    assert!(!ended_for_the_moment(&anyhow::anyhow!("no such preview")));
}

/// Runs `consumer` until caught up, once the outbox horizon has passed "now" (every transaction
/// that had started has finished). When it returns, the consumer has handled every event written
/// before the call: the cursors are shared, and a pass another app is running is waited for.
/// A pass that Postgres ended for a reason of the moment is taken again, as the worker does, at
/// most [`PASSES_TAKEN_AGAIN`] times.
/// Panics, naming the consumer, when a pass fails otherwise or after [`DRAIN_DEADLINE`].
async fn drain_one(pool: &sqlx::PgPool, consumer: &dyn ever_one_plugin_api::EventConsumer) {
    drain_as(pool, consumer, None).await;
}

/// [`drain_one`] as replica `me`: its passes stop before an event it does not want that a live
/// replica of another build wants (spec 056 decision 28a), and it returns there.
async fn drain_as(
    pool: &sqlx::PgPool,
    consumer: &dyn ever_one_plugin_api::EventConsumer,
    me: Option<&crate::replica::Replica>,
) {
    let name = consumer.name();
    wait_for_the_horizon(pool).await;
    let started = tokio::time::Instant::now();
    let mut handled = 0;
    let mut taken_again = 0;
    loop {
        let read = match consume_as(pool, consumer, WhenBusy::Wait, me).await {
            Ok(read) => read,
            Err(error) if ended_for_the_moment(&error) && taken_again < PASSES_TAKEN_AGAIN => {
                taken_again += 1;
                eprintln!("consumer step (`{name}`) taken again: {error:#}");
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                continue;
            }
            Err(error) => panic!("consumer step (`{name}`): {error:?}"),
        };
        if read == 0 {
            return;
        }
        handled += read;
        assert!(
            started.elapsed() < DRAIN_DEADLINE,
            "`{name}` was still catching up after {} s ({handled} events handled, {}): every pass \
             found more events",
            DRAIN_DEADLINE.as_secs(),
            lag_of(pool, name).await
        );
    }
}

/// How long `consumer`'s next event has waited, for [`drain_one`]'s panic.
async fn lag_of(pool: &sqlx::PgPool, consumer: &str) -> String {
    let lags = match pool.acquire().await {
        Ok(mut conn) => ever_one_db::consumer_lags(&mut conn)
            .await
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    match lags {
        Ok(lags) => lags.iter().find(|(c, _)| c == consumer).map_or_else(
            || "no saved cursor".to_owned(),
            |(_, seconds)| format!("its next event has waited {seconds:.0} s"),
        ),
        Err(error) => format!("its lag is unknown: {error}"),
    }
}

/// [`app`] at another public URL, with `extra` plugin settings merged over the defaults.
pub(crate) async fn app_with(public_url: &str, extra: Value) -> Option<App> {
    app_holding(public_url, extra, 1).await
}

/// [`app_with`], holding every app slot, so that no other test's app runs meanwhile: for a test
/// that pauses something every app shares (a lock on a core table), which would stall the others
/// and let their sessions pass for its own.
pub(crate) async fn app_alone(public_url: &str, extra: Value) -> Option<App> {
    app_holding(public_url, extra, apps_at_once()).await
}

/// [`app_with`] whose plugin pools hold at least `connections` each in a role mode (every
/// plugin shares the core pool when roles are off). For a test of a plugin that sizes what it
/// runs at once by its pool: discovery runs at most a third of its pool's adoptions at once (each
/// holds three connections), so the suite's own size (`ONE_DB_PLUGIN_MAX_CONNECTIONS`, 2 in CI's
/// `e2e-roles`) lets it run one at a time, and a test of two at once needs six.
pub(crate) async fn app_with_pool(public_url: &str, extra: Value, connections: u32) -> Option<App> {
    app_sized(public_url, extra, 1, Some(connections)).await
}

/// [`app`] with pools of at least `connections` each, the core's and (in a role mode) every
/// plugin's, holding every app slot: for a load test whose producer, router and job loops would
/// queue on the suite's six (spec 038 / H17, A-H17-14).
pub(crate) async fn app_pooled(connections: u32) -> Option<App> {
    let Some((database_url, mut db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping (run `just db`)");
        return None;
    };
    db_roles.plugin_max_connections = db_roles.plugin_max_connections.max(connections);
    let database_url = if db_roles.mode == RoleMode::Off {
        labelled(&database_url)
    } else {
        database_url
    };
    let mut config = base_config(database_url, db_roles, "http://localhost:8970", &json!({}));
    config.db_max_connections = config.db_max_connections.max(connections);
    let slot = slots(apps_at_once()).await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let app = App::new(&config, assembled, jobs, slot);
    app.drain_consumers().await;
    Some(app)
}

/// [`app_with`], holding `n` app slots.
async fn app_holding(public_url: &str, extra: Value, n: usize) -> Option<App> {
    app_sized(public_url, extra, n, None).await
}

/// [`app_holding`], with plugin pools of at least `connections` when given.
async fn app_sized(
    public_url: &str,
    extra: Value,
    n: usize,
    connections: Option<u32>,
) -> Option<App> {
    let Some((database_url, mut db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping (run `just db`)");
        return None;
    };
    if let Some(connections) = connections {
        db_roles.plugin_max_connections = db_roles.plugin_max_connections.max(connections);
    }
    let database_url = if db_roles.mode == RoleMode::Off {
        labelled(&database_url)
    } else {
        database_url
    };
    let config = base_config(database_url, db_roles, public_url, &extra);
    let slot = slots(n).await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let app = App::new(&config, assembled, jobs, slot);
    // A consumer's first pass pins its cursor at "now"; do that before the test writes events.
    app.drain_consumers().await;
    Some(app)
}

impl App {
    /// An app around an assembled server; in a role mode it also gets a superuser pool on the
    /// same database for [`App::inspect`], as large as the app's own pool that `off` inspects
    /// through: a test that holds two locks through it asks it for a third connection to watch who
    /// waits on them.
    fn new(config: &Config, assembled: Assembled, jobs: Jobs, slot: Slot) -> Self {
        assert!(
            config.plugins["model-fake"]["enabled"].is_boolean(),
            "say whether this app has the fake model: the job queue is shared, so an app without \
             it answers another test's assistant turn with \"not configured\""
        );
        assert!(
            config.plugins["notify-fake"]["enabled"].is_boolean(),
            "say whether this app has the fake notification channel: the notifications router is \
             shared, so an app without it declares no `fake.*` event, and its pass moves past \
             another test's and routes nothing"
        );
        let admin = (config.db_roles.mode != RoleMode::Off).then(|| {
            let url = config
                .db_roles
                .admin_url
                .as_deref()
                .expect("a role-mode test config names its admin");
            ever_one_db::connect_lazy(url, config.db_max_connections).expect("the admin URL")
        });
        Self {
            assembled,
            jobs,
            admin,
            _slot: slot,
        }
    }

    /// The durable consumer called `name`, to hand it an event directly.
    fn consumer(&self, name: &str) -> std::sync::Arc<dyn ever_one_plugin_api::EventConsumer> {
        self.jobs
            .consumers
            .iter()
            .find(|c| c.name() == name)
            .cloned()
            .unwrap_or_else(|| panic!("no consumer `{name}`"))
    }

    /// The pool a test reads and writes through behind the API: the app's own in `off`, and a
    /// superuser's in the role modes, where the core runtime cannot see plugin tables (and an
    /// `information_schema` query would show only what the connecting role may touch).
    pub(crate) fn inspect(&self) -> &sqlx::PgPool {
        self.admin.as_ref().unwrap_or(&self.assembled.state.pool)
    }
}

/// Job kinds no drain runs: the tests that queue them run them by hand
/// (`app.jobs.handler(…).run(…)`) and count what they did (spec 081). Every test app shares one
/// queue, and a drain runs whatever is due, whoever queued it; each sign-in and each assistant turn
/// drains. A nightly verification that stops on its time queues the rest of its pass
/// (`accounts.verify_all` with `since`); a drain in a parallel test ran that rest while the test
/// ran it too, and the test counted a verification still under way in the other run as missing
/// (`e2e::accounts::the_nightly_verification_…`: "5 instead of 6").
const RUN_BY_HAND: [&str; 1] = ["accounts.verify_all"];

impl App {
    /// Runs queued jobs until none is due, except the kinds tests run by hand ([`RUN_BY_HAND`]).
    pub(crate) async fn drain_jobs(&self) {
        let kinds: Vec<String> = self
            .jobs
            .kinds()
            .into_iter()
            .filter(|kind| !RUN_BY_HAND.contains(&kind.as_str()))
            .collect();
        while work_once(&self.assembled.state.pool, &self.jobs, &kinds)
            .await
            .expect("job step")
        {}
    }

    /// Runs every durable consumer until caught up ([`drain_one`], one after another), so a
    /// consumer sees this test's events and what the consumers before it wrote.
    pub(crate) async fn drain_consumers(&self) {
        for consumer in self.jobs.consumers.iter() {
            drain_one(&self.assembled.state.pool, consumer.as_ref()).await;
        }
    }

    /// Runs the durable consumer called `name` until caught up ([`drain_one`]). A test that waits
    /// on one consumer's work reads the outcome once, and neither runs nor waits on the others,
    /// whose backlog in a full run is every parallel test's events.
    pub(crate) async fn drain_consumer(&self, name: &str) {
        let consumer = self.consumer(name);
        drain_one(&self.assembled.state.pool, consumer.as_ref()).await;
    }

    pub(crate) fn client(&self) -> Client {
        Client {
            router: self.assembled.router.clone(),
            cookies: BTreeMap::new(),
            bearer: None,
            csrf: true,
            ip: format!("10.{}.{}.{}", rand_octet(), rand_octet(), rand_octet()),
        }
    }

    /// The newest captured message's link for `to`.
    async fn link_for(&self, to: &str, containing: &str) -> String {
        self.link_after(to, containing, 0).await
    }

    /// The newest captured message's id for `to` (0 when none).
    async fn latest_mail(&self, to: &str) -> i64 {
        let (_, body) = self
            .client()
            .call(
                Method::GET,
                &format!("/v1/mail/captured?to={to}&limit=1"),
                None,
            )
            .await;
        body[0]["id"].as_i64().unwrap_or(0)
    }

    /// Like [`App::link_for`], for a message newer than `after` (a second sign-in to one address
    /// must not pick up the first, already used, link).
    async fn link_after(&self, to: &str, containing: &str, after: i64) -> String {
        // A parallel test's worker may be sending this mail: poll until it is captured.
        let mut last = Value::Null;
        for _ in 0..looks(50) {
            self.drain_jobs().await;
            let (status, body) = self
                .client()
                .call(
                    Method::GET,
                    &format!("/v1/mail/captured?to={to}&limit=1"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if let Some(link) = body[0]["link"].as_str()
                && link.contains(containing)
                && body[0]["id"].as_i64().unwrap_or(0) > after
            {
                return link.to_owned();
            }
            last = body;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("no `{containing}` mail captured for {to}: {last}")
    }

    /// A signed-in client for a fresh address.
    pub(crate) async fn sign_in(&self, email: &str) -> Client {
        let mut client = self.client();
        let before = self.latest_mail(email).await;
        let (status, body) = client
            .call(
                Method::POST,
                "/v1/auth/email",
                Some(json!({ "email": email })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let link = self.link_after(email, "/auth/verify?token=", before).await;
        let token = link
            .split("token=")
            .nth(1)
            .expect("token in link")
            .to_owned();
        let (status, body) = client
            .call(
                Method::POST,
                "/v1/auth/verify",
                Some(json!({ "token": token })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // A link works once.
        let (status, _) = self
            .client()
            .call(
                Method::POST,
                "/v1/auth/verify",
                Some(json!({ "token": token })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        client
    }
}

#[derive(Clone)]
pub(crate) struct Client {
    router: Router,
    cookies: BTreeMap<String, String>,
    bearer: Option<String>,
    csrf: bool,
    /// Each client is its own address, so per-IP sign-in limits never couple test runs.
    ip: String,
}

fn rand_octet() -> u8 {
    u8::try_from(ulid::Ulid::new().random() % 250).unwrap_or(1)
}

impl Client {
    pub(crate) async fn call(
        &mut self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.call_with(method, path, body, &[]).await
    }

    /// [`Client::call`] with extra request headers (`If-Match`, …).
    pub(crate) async fn call_with(
        &mut self,
        method: Method,
        path: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let payload = body.map(|b| ("application/json", Body::from(b.to_string())));
        self.exchange(method, path, payload, headers).await
    }

    /// [`Client::call`] with a raw body of `content_type` (an archive, a form).
    pub(crate) async fn call_bytes(
        &mut self,
        method: Method,
        path: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> (StatusCode, Value) {
        self.exchange(method, path, Some((content_type, Body::from(bytes))), &[])
            .await
    }

    /// [`Client::call`] answering the status, the headers and the raw body (an export, a header
    /// the answer carries).
    pub(crate) async fn call_raw(
        &mut self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let payload = body.map(|b| ("application/json", Body::from(b.to_string())));
        let response = self.send(method, path, payload, &[]).await;
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, bytes.to_vec())
    }

    /// A second client in the same session (its cookies, key and address), for requests sent at
    /// the same time as this one's.
    pub(crate) fn twin(&self) -> Self {
        Self {
            router: self.router.clone(),
            cookies: self.cookies.clone(),
            bearer: self.bearer.clone(),
            csrf: self.csrf,
            ip: self.ip.clone(),
        }
    }

    async fn exchange(
        &mut self,
        method: Method,
        path: &str,
        payload: Option<(&str, Body)>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let response = self.send(method, path, payload, headers).await;
        let status = response.status();
        let is_stream = response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v.to_str().unwrap_or("").starts_with("text/event-stream"));
        if is_stream {
            return (status, Value::Null);
        }
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    /// Sends a request as this client (its address, cookies, CSRF token and key), keeping the
    /// cookies the answer sets.
    async fn send(
        &mut self,
        method: Method,
        path: &str,
        payload: Option<(&str, Body)>,
        headers: &[(&str, &str)],
    ) -> axum::response::Response {
        let mut request = Request::builder()
            .method(method.clone())
            .uri(path)
            .header("cf-connecting-ip", &self.ip);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if !self.cookies.is_empty() {
            let cookie = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            request = request.header(header::COOKIE, cookie);
        }
        if self.csrf
            && method != Method::GET
            && let Some(csrf) = self.cookies.get("one_csrf")
        {
            request = request.header("x-one-csrf", csrf);
        }
        if let Some(bearer) = &self.bearer {
            request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        let request = match payload {
            Some((content_type, body)) => request
                .header(header::CONTENT_TYPE, content_type)
                .body(body),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        for value in response.headers().get_all(header::SET_COOKIE) {
            let value = value.to_str().unwrap();
            let pair = value.split(';').next().unwrap();
            let (name, val) = pair.split_once('=').unwrap();
            if val.is_empty() || value.contains("Max-Age=0") {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.to_owned(), val.to_owned());
            }
        }
        response
    }

    /// A GET that answers with a redirect: its status and `Location` (cookies kept, as a browser
    /// would).
    async fn redirect(&mut self, path: &str) -> (StatusCode, String) {
        let mut request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header("cf-connecting-ip", &self.ip);
        if !self.cookies.is_empty() {
            let cookie = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            request = request.header(header::COOKIE, cookie);
        }
        let response = self
            .router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        for value in response.headers().get_all(header::SET_COOKIE) {
            let value = value.to_str().unwrap();
            let pair = value.split(';').next().unwrap();
            let (name, val) = pair.split_once('=').unwrap();
            if val.is_empty() || value.contains("Max-Age=0") {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.to_owned(), val.to_owned());
            }
        }
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        (response.status(), location)
    }
}

pub(crate) fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}@example.com",
        ulid::Ulid::new().to_string().to_lowercase()
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sign_in_teams_invitations_roles_keys_and_csrf() {
    let Some(app) = app().await else { return };

    // ── sign in; a personal workspace exists ───────────────────────────────
    let alice_email = unique("alice");
    let mut alice = app.sign_in(&alice_email).await;
    let (status, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["account"]["email"], alice_email.as_str());
    assert_eq!(me["workspace"]["personal"], true);
    assert_eq!(me["workspace"]["role"], "owner");

    // ── CSRF: a cookie-authenticated write without the header is refused ───
    alice.csrf = false;
    let (status, _) = alice
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Nope" })))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    alice.csrf = true;

    // ── create a team; it becomes active ───────────────────────────────────
    let (status, created) = alice
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Acme" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let acme = created["id"].as_str().unwrap().to_owned();
    let (_, teams) = alice.call(Method::GET, "/v1/teams", None).await;
    assert_eq!(teams.as_array().unwrap().len(), 2);
    assert!(
        teams
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == acme.as_str() && t["active"] == true)
    );

    // ── invite bob; bob signs in and accepts ───────────────────────────────
    let bob_email = unique("bob");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/teams/current/invitations",
            Some(json!({ "email": bob_email, "role": "member" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let invite_link = app.link_for(&bob_email, "/invite/").await;
    let invite_token = invite_link.rsplit('/').next().unwrap().to_owned();

    let (status, preview) = app
        .client()
        .call(
            Method::GET,
            &format!("/v1/teams/invitations/{invite_token}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["workspace_name"], "Acme");

    // Someone else cannot accept bob's invitation.
    let mut carol = app.sign_in(&unique("carol")).await;
    let (status, _) = carol
        .call(
            Method::POST,
            &format!("/v1/teams/invitations/{invite_token}/accept"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let mut bob = app.sign_in(&bob_email).await;
    let (status, body) = bob
        .call(
            Method::POST,
            &format!("/v1/teams/invitations/{invite_token}/accept"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, me) = bob.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(me["workspace"]["id"], acme.as_str());
    assert_eq!(me["workspace"]["role"], "member");

    // ── permissions: members cannot rename; non-members get 404 ────────────
    let (status, _) = bob
        .call(
            Method::PATCH,
            &format!("/v1/teams/{acme}"),
            Some(json!({ "name": "Bob's" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = carol
        .call(Method::GET, &format!("/v1/teams/{acme}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, members) = bob
        .call(Method::GET, &format!("/v1/teams/{acme}/members"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(members.as_array().unwrap().len(), 2);
    let bob_id = me["account"]["id"].as_str().unwrap().to_owned();
    // Pending invitations name the invitees: an admin sees them, a member does not.
    let pending_for = unique("pending");
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/teams/{acme}/invitations"),
            Some(json!({ "email": pending_for, "role": "viewer" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, listed) = alice
        .call(Method::GET, &format!("/v1/teams/{acme}/invitations"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(listed.to_string().contains(&pending_for), "{listed}");
    let (status, listed) = bob
        .call(Method::GET, &format!("/v1/teams/{acme}/invitations"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{listed}");
    assert!(!listed.to_string().contains(&pending_for), "{listed}");

    // ── real-time: a member may subscribe to the team topic; others may not ─
    let (status, _) = bob
        .call(Method::GET, &format!("/rt/sse?topics=team:{acme}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = carol
        .call(Method::GET, &format!("/rt/sse?topics=team:{acme}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // ── promote bob to admin; now bob can rename ───────────────────────────
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{acme}/members/{bob_id}"),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = bob
        .call(
            Method::PATCH,
            &format!("/v1/teams/{acme}"),
            Some(json!({ "name": "Acme Inc" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, listed) = bob
        .call(Method::GET, &format!("/v1/teams/{acme}/invitations"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an admin sees who is invited: {listed}"
    );
    // …but an admin cannot delete the team (owner only).
    let (status, _) = bob
        .call(Method::DELETE, &format!("/v1/teams/{acme}"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // ── a custom role ──────────────────────────────────────────────────────
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{acme}/roles/auditor"),
            Some(json!({ "label": "Auditor", "permissions": ["teams:read", "audit:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{acme}/roles/bad"),
            Some(json!({ "permissions": ["teams:delete"] })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "owner-only tokens are not grantable"
    );
    let (_, roles) = alice
        .call(Method::GET, &format!("/v1/teams/{acme}/roles"), None)
        .await;
    assert!(
        roles["roles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "auditor")
    );

    // ── the audit log saw all of it ────────────────────────────────────────
    let (status, log) = alice
        .call(Method::GET, &format!("/v1/teams/{acme}/audit"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let actions: Vec<&str> = log
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["action"].as_str())
        .collect();
    for expected in [
        "team.created",
        "invitation.created",
        "member.joined",
        "member.role_changed",
    ] {
        assert!(
            actions.contains(&expected),
            "{expected} missing from {actions:?}"
        );
    }

    // ── API keys: scoped, Bearer, no CSRF needed ───────────────────────────
    let (status, issued) = alice
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "ci", "scopes": ["teams:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut robot = app.client();
    robot.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    let (status, _) = robot
        .call(Method::GET, "/v1/teams/current/members", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = robot
        .call(
            Method::PATCH,
            "/v1/teams/current",
            Some(json!({ "name": "x" })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the key is scoped to teams:read"
    );

    // ── notifications: bob heard about the promotion; alice about the join ─
    // Tests share one database and run in parallel: another test's consumer may be mid-way
    // through these events, so poll until they land.
    let mut inbox = Value::Null;
    for _ in 0..looks(50) {
        app.drain_consumers().await;
        let (status, body) = bob.call(Method::GET, "/v1/notifications", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        inbox = body;
        let (_, alice_unread) = alice
            .call(Method::GET, "/v1/notifications?unread=true", None)
            .await;
        let ready = |v: &Value, kind: &str| {
            v.as_array()
                .is_some_and(|items| items.iter().any(|n| n["kind"] == kind))
        };
        if ready(&inbox, "team.role_changed") && ready(&alice_unread, "team.member_joined") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        inbox
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["kind"] == "team.role_changed"),
        "{inbox}"
    );
    let (_, alice_inbox) = alice
        .call(Method::GET, "/v1/notifications?unread=true", None)
        .await;
    assert!(
        alice_inbox
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["kind"] == "team.member_joined"),
        "{alice_inbox}"
    );
    let (_, count) = bob.call(Method::GET, "/v1/notifications/count", None).await;
    assert!(count["unread"].as_i64().unwrap() >= 1);
    let (status, _) = bob
        .call(Method::POST, "/v1/notifications/read-all", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, count) = bob.call(Method::GET, "/v1/notifications/count", None).await;
    assert_eq!(count["unread"], 0);
    let alice_account = alice_inbox[0]["id"].as_str().is_some();
    assert!(alice_account);

    // ── bob leaves; alice signs out ────────────────────────────────────────
    let (status, _) = bob
        .call(
            Method::DELETE,
            &format!("/v1/teams/{acme}/members/{bob_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = alice.call(Method::POST, "/v1/auth/sign-out", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = alice.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_sessions_and_deletion() {
    let Some(app) = app().await else { return };
    let email = unique("dana");
    let mut first = app.sign_in(&email).await;
    let mut second = app.sign_in(&email).await;

    let (status, sessions) = first.call(Method::GET, "/v1/account/sessions", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sessions.as_array().unwrap().len() >= 2);

    let (status, _) = first
        .call(
            Method::PATCH,
            "/v1/account",
            Some(json!({ "name": "Dana" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, profile) = second.call(Method::GET, "/v1/account", None).await;
    assert_eq!(profile["name"], "Dana");

    // Avatars: sniffed (never trusted), stored, served with a long cache.
    let png = b"\x89PNG\r\n\x1a\nnot-really-but-sniffable".to_vec();
    let upload = Request::builder()
        .method(Method::PUT)
        .uri("/v1/account/avatar")
        .header(
            header::COOKIE,
            first
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
        .header("x-one-csrf", first.cookies.get("one_csrf").unwrap().clone())
        .header(header::CONTENT_TYPE, "image/png")
        .body(Body::from(png.clone()))
        .unwrap();
    let response = app.assembled.router.clone().oneshot(upload).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let url = body["avatar_url"].as_str().unwrap().to_owned();
    let path = url.trim_start_matches("http://localhost:8970").to_owned();
    let served = app
        .assembled
        .router
        .clone()
        .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(served.status(), StatusCode::OK);
    assert_eq!(served.headers()[header::CONTENT_TYPE], "image/png");
    let (status, _) = first
        .call(Method::GET, "/v1/storage-fs/public/../../etc/passwd", None)
        .await;
    assert_ne!(status, StatusCode::OK);

    let (status, revoked) = first
        .call(Method::DELETE, "/v1/account/sessions/others", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(revoked["revoked"].as_u64().unwrap() >= 1);
    let (status, _) = second.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A sole owner of a team cannot delete the account until the team is gone.
    let (_, team) = first
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Solo" })))
        .await;
    let (status, _) = first.call(Method::DELETE, "/v1/account", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = first
        .call(
            Method::DELETE,
            &format!("/v1/teams/{}", team["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = first.call(Method::DELETE, "/v1/account", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = first.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sign_in_links_are_rate_limited_per_address() {
    let Some(app) = app().await else { return };
    let email = unique("eve");
    let mut client = app.client();
    let mut last = StatusCode::OK;
    for _ in 0..6 {
        let (status, _) = client
            .call(
                Method::POST,
                "/v1/auth/email",
                Some(json!({ "email": email })),
            )
            .await;
        last = status;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}

/// Joins `email` to the inviter's active team with `role`; returns the joined client.
async fn join(app: &App, inviter: &mut Client, email: &str, role: &str) -> Client {
    let (status, body) = inviter
        .call(
            Method::POST,
            "/v1/teams/current/invitations",
            Some(json!({ "email": email, "role": role })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = app
        .link_for(email, "/invite/")
        .await
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let mut member = app.sign_in(email).await;
    let (status, body) = member
        .call(
            Method::POST,
            &format!("/v1/teams/invitations/{token}/accept"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    member
}

/// The tables (of the plugin schemas and the core `one_*` tables, the outbox and the audit log
/// among them) one of whose rows holds `needle` anywhere in its text.
#[allow(dead_code, reason = "the tests that call it need their plugins built")]
pub(crate) async fn tables_holding(app: &App, needle: &str) -> Vec<String> {
    use sqlx::Row as _;
    let tables = sqlx::query(
        "SELECT table_schema, table_name FROM information_schema.tables
          WHERE table_type = 'BASE TABLE'
            AND (table_schema LIKE 'p\\_%' OR (table_schema = 'public' AND table_name LIKE 'one\\_%'))
          ORDER BY 1, 2",
    )
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert!(
        tables.len() > 20,
        "the sweep sees the plugin and core tables ({})",
        tables.len()
    );
    let mut out = Vec::new();
    for row in tables {
        let (schema, table): (String, String) = (row.get(0), row.get(1));
        let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM \"{schema}\".\"{table}\" AS r
                             WHERE strpos(r::text, $1) > 0)"
        )))
        .bind(needle)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        if found {
            out.push(format!("{schema}.{table}"));
        }
    }
    out
}

/// Every log line the process writes, searched for watched needles as it is written (nothing is
/// kept): the A-H60-2 sweep over the captured `tracing` output (spec 081), shared by the tests
/// that keep a value out of the logs.
#[allow(dead_code, reason = "the tests that call it need their plugins built")]
pub(crate) mod logs {
    use std::io::Write;
    use std::sync::{Mutex, OnceLock, PoisonError};

    static WATCHED: Mutex<Vec<(String, usize)>> = Mutex::new(Vec::new());

    #[derive(Clone, Copy)]
    struct Sink;

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let text = String::from_utf8_lossy(buf);
            for (needle, seen) in WATCHED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter_mut()
            {
                if text.contains(needle.as_str()) {
                    *seen += 1;
                }
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl tracing_subscriber::fmt::MakeWriter<'_> for Sink {
        type Writer = Self;

        fn make_writer(&self) -> Self {
            *self
        }
    }

    /// Installs the capture as the process's subscriber (once); `false` when another one was.
    pub(crate) fn install() -> bool {
        static INSTALLED: OnceLock<bool> = OnceLock::new();
        *INSTALLED.get_or_init(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_writer(Sink)
                .with_env_filter(tracing_subscriber::EnvFilter::new(
                    "debug,sqlx=warn,hyper=info,h2=info,tower=info,reqwest=info,rustls=info",
                ))
                .with_ansi(false)
                .finish();
            tracing::subscriber::set_global_default(subscriber).is_ok()
        })
    }

    /// Starts counting the lines that hold `needle`.
    pub(crate) fn watch(needle: &str) {
        WATCHED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((needle.to_owned(), 0));
    }

    /// How many lines held `needle` since it was watched.
    pub(crate) fn seen(needle: &str) -> usize {
        WATCHED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(n, _)| n == needle)
            .map(|(_, seen)| *seen)
            .sum()
    }
}

/// The id of the message of conversation `convo` that waits for the person's confirmation: what a
/// confirmation names (spec 081).
pub(crate) fn waiting_message(convo: &Value) -> String {
    convo["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["status"] == "awaiting_confirmation")
        .and_then(|m| m["id"].as_str())
        .unwrap_or_else(|| panic!("no message waits: {convo}"))
        .to_owned()
}

async fn ask(app: &App, client: &mut Client, content: &str) -> Value {
    let (status, created) = client
        .call(
            Method::POST,
            "/v1/assistant/conversations",
            Some(json!({ "content": content })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    // Another test's worker may be running this turn: wait for it to settle.
    for _ in 0..looks(50) {
        app.drain_jobs().await;
        let (status, convo) = client
            .call(
                Method::GET,
                &format!("/v1/assistant/conversations/{id}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{convo}");
        if convo["state"] != "thinking" {
            return convo;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("conversation {id} never settled");
}

/// The `p_assistant.messages` rows of a conversation, other than the person's own messages,
/// whose content or tool calls hold `needle`.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn assistant_rows_holding(app: &App, conversation: &Value, needle: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_assistant.messages
          WHERE conversation_id = $1
            AND ((role <> 'user' AND strpos(content, $2) > 0)
                 OR strpos(tool_calls::text, $2) > 0)",
    )
    .bind(conversation["id"].as_str().unwrap())
    .bind(needle)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// Types `content` into a new conversation, without running the turn: the person's message is kept
/// (scrubbed) when the conversation is created, and nothing drains the shared job queue (spec 081;
/// a test that must not run other tests' jobs can use it).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn say(client: &mut Client, content: &str) -> Value {
    let (status, created) = client
        .call(
            Method::POST,
            "/v1/assistant/conversations",
            Some(json!({ "content": content })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created
}

/// How many rows of the assistant's tables hold `needle` anywhere, the person's own messages and
/// the conversations' titles included: what a value typed into the chat leaves behind.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn assistant_rows_with(app: &App, needle: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM p_assistant.conversations c WHERE strpos(c::text, $1) > 0)
              + (SELECT count(*) FROM p_assistant.messages m WHERE strpos(m::text, $1) > 0)",
    )
    .bind(needle)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// The tool calls the conversation keeps, as stored.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn kept_tool_calls(app: &App, conversation: &Value) -> Vec<Value> {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT tool_calls FROM p_assistant.messages
          WHERE conversation_id = $1 AND jsonb_array_length(tool_calls) > 0
          ORDER BY created_at",
    )
    .bind(conversation["id"].as_str().unwrap())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    rows.into_iter()
        .flat_map(|calls| calls.as_array().cloned().unwrap_or_default())
        .collect()
}

/// What the fake model said in a conversation it was asked `schema <action>` in.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn shown_schema(app: &App, client: &mut Client, action: &str) -> String {
    let convo = ask(app, client, &format!("schema {action}")).await;
    sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages
          WHERE conversation_id = $1 AND role = 'assistant' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_assistant_acts_through_actions_as_the_person() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, team) = alice
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Robots" })))
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();

    // ── a tool call runs, as the assistant on alice's behalf ───────────────
    let convo = ask(
        &app,
        &mut alice,
        r#"call teams.rename {"name":"Robots Inc"}"#,
    )
    .await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let roles: Vec<&str> = convo["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["role"].as_str())
        .collect();
    assert_eq!(roles, ["user", "assistant", "tool", "assistant"], "{convo}");
    let (_, detail) = alice
        .call(Method::GET, &format!("/v1/teams/{team_id}"), None)
        .await;
    assert_eq!(detail["name"], "Robots Inc");
    let (_, log) = alice
        .call(Method::GET, &format!("/v1/teams/{team_id}/audit"), None)
        .await;
    let renamed = log
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "team.renamed")
        .expect("audited");
    assert!(
        renamed["actor"]
            .to_string()
            .to_lowercase()
            .contains("assistant"),
        "actor must be the assistant on alice's behalf: {renamed}"
    );

    // ── destructive actions wait for confirmation ──────────────────────────
    let bob_email = unique("bob");
    let _bob = join(&app, &mut alice, &bob_email, "member").await;
    let convo = ask(
        &app,
        &mut alice,
        &format!(r#"call teams.remove_member {{"email":"{bob_email}"}}"#),
    )
    .await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let (_, members) = alice
        .call(Method::GET, &format!("/v1/teams/{team_id}/members"), None)
        .await;
    assert_eq!(members.as_array().unwrap().len(), 2, "nothing ran yet");
    let id = convo["id"].as_str().unwrap();
    let message = waiting_message(&convo);
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/confirm"),
            Some(json!({ "approve": true, "message": message })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    app.drain_jobs().await;
    let (_, members) = alice
        .call(Method::GET, &format!("/v1/teams/{team_id}/members"), None)
        .await;
    assert_eq!(
        members.as_array().unwrap().len(),
        1,
        "removed after confirming"
    );

    // ── a viewer cannot use the assistant at all ───────────────────────────
    let mut viewer = join(&app, &mut alice, &unique("vic"), "viewer").await;
    let (status, refused) = viewer
        .call(
            Method::POST,
            "/v1/assistant/conversations",
            Some(json!({ "content": "call teams.rename {}" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");

    // ── a member's assistant is never offered what the member cannot do ────
    let mut carol = join(&app, &mut alice, &unique("carol"), "member").await;
    let (status, actions) = carol.call(Method::GET, "/v1/actions", None).await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = actions
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["name"].as_str())
        .collect();
    assert!(names.contains(&"teams.members"), "{names:?}");
    assert!(!names.contains(&"teams.rename"), "{names:?}");
    let convo = ask(&app, &mut carol, r#"call teams.rename {"name":"Pwned"}"#).await;
    let last = convo["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(last.contains("can't do"), "{convo}");
    let (_, detail) = alice
        .call(Method::GET, &format!("/v1/teams/{team_id}"), None)
        .await;
    assert_eq!(detail["name"], "Robots Inc");

    // ── the same actions over HTTP ─────────────────────────────────────────
    let (status, refused) = carol
        .call(
            Method::POST,
            "/v1/actions/teams.rename",
            Some(json!({ "input": { "name": "Pwned" } })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    let (status, listed) = carol
        .call(Method::POST, "/v1/actions/teams.members", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(listed.as_array().unwrap().len() >= 2);

    // ── and over MCP (phase 7): the same tools, the same refusals ──────────
    let rpc = |id: u32, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let (status, init) = carol
        .call(
            Method::POST,
            "/mcp",
            Some(rpc(
                1,
                "initialize",
                json!({ "protocolVersion": "2025-06-18", "capabilities": {},
                        "clientInfo": { "name": "e2e", "version": "0" } }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{init}");
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    let (status, _) = carol
        .call(
            Method::POST,
            "/mcp",
            Some(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, tools) = carol
        .call(Method::POST, "/mcp", Some(rpc(2, "tools/list", json!({}))))
        .await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"teams__members"), "{names:?}");
    assert!(!names.contains(&"teams__rename"), "{names:?}");
    let (_, refused) = carol
        .call(
            Method::POST,
            "/mcp",
            Some(rpc(
                3,
                "tools/call",
                json!({ "name": "teams__rename", "arguments": { "name": "Pwned" } }),
            )),
        )
        .await;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let (_, renamed) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(rpc(
                4,
                "tools/call",
                json!({ "name": "teams__rename", "arguments": { "name": "Robots MCP" } }),
            )),
        )
        .await;
    assert_eq!(renamed["result"]["isError"], false, "{renamed}");
    let (_, detail) = alice
        .call(Method::GET, &format!("/v1/teams/{team_id}"), None)
        .await;
    assert_eq!(detail["name"], "Robots MCP");
    // Every call is recorded before it runs, and a refusal says why.
    let recorded: Vec<(String, Value)> = sqlx::query_as(
        "SELECT action, data FROM one_audit
          WHERE workspace_id = $1 AND target LIKE 'action:teams%rename' ORDER BY at, id",
    )
    .bind(team_id.as_str())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let called = recorded
        .iter()
        .filter(|(a, _)| a == "mcp.tool_called")
        .count();
    assert_eq!(called, 2, "{recorded:?}");
    assert!(
        recorded
            .iter()
            .any(|(a, d)| a == "mcp.tool_failed" && d["error"] == "forbidden"),
        "{recorded:?}"
    );
    let (_, unknown) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(rpc(5, "tools/call", json!({ "name": "nope" }))),
        )
        .await;
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
}

async fn fake_file(app: &App, repo: &str, path: &str) -> Option<String> {
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/v1/vcs-fake/file?owner=fake-user&repo={repo}&path={path}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    if response.status() != StatusCode::OK {
        return None;
    }
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Some(String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projects_registry_watch_and_permissions() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Studio {tag}") })),
        )
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();

    // ── the fake host is connected; connect a registry repo (created) ──────
    let (status, hosts) = alice.call(Method::GET, "/v1/projects/hosts", None).await;
    assert_eq!(status, StatusCode::OK, "{hosts}");
    assert!(
        hosts
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["id"] == "fake" && h["connected"] == true)
    );
    let registry_repo = format!("ws-{tag}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/projects/registry",
            Some(json!({ "provider": "fake", "repo": registry_repo, "create": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ever_yml = fake_file(&app, &registry_repo, "ever.yml")
        .await
        .expect("ever.yml");
    assert!(ever_yml.starts_with("team: studio-"), "{ever_yml}");
    let team_yml = fake_file(&app, &registry_repo, "team.yml")
        .await
        .expect("team.yml");
    assert!(team_yml.starts_with("members:\n  - handle: "), "{team_yml}");
    assert!(team_yml.contains("    role: owner\n"), "{team_yml}");

    // ── create a project: repo + registry entry in 0 ui's exact format ─────
    let name = format!("site-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    assert_eq!(project["status"], "active");
    assert_eq!(project["registry_committed"], true);
    let entry = fake_file(&app, &registry_repo, &format!("projects/{name}.yml"))
        .await
        .expect("entry");
    assert_eq!(
        entry,
        format!(
            "name: {name}\ndataRepo:\n  host: fake\n  owner: fake-user\n  repo: {name}\nsetup:\n  seededFrom: template\n"
        )
    );

    // ── a name that exists is a typed collision ────────────────────────────
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused["detail"]
            .as_str()
            .unwrap()
            .starts_with("name-collision")
    );

    // ── R8: an out-of-band key survives a platform write ───────────────────
    let mut edited = serde_json::Map::new();
    edited.insert(
        format!("projects/{name}.yml"),
        Value::String(format!("{entry}teach:init: keep me\n")),
    );
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/push",
            Some(json!({ "owner": "fake-user", "repo": registry_repo, "files": edited })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/projects/{name}"),
            Some(json!({ "deploy_target": "ever" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let merged = fake_file(&app, &registry_repo, &format!("projects/{name}.yml"))
        .await
        .unwrap();
    assert!(merged.contains("teach:init: keep me"), "{merged}");
    assert!(merged.ends_with("deploy:\n  target: ever\n"), "{merged}");

    // ── the watch: content revalidates, ever.yml re-bakes ──────────────────
    for (files, expected) in [
        (
            json!({ "content/about.md": "# About" }),
            ("content", "revalidate"),
        ),
        (json!({ "ever.yml": "name: x" }), ("structural", "rebake")),
    ] {
        let (status, pushed) = alice
            .call(
                Method::POST,
                "/v1/vcs-fake/push",
                Some(json!({ "owner": "fake-user", "repo": name, "files": files })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{pushed}");
        let mut events = Value::Null;
        for _ in 0..looks(50) {
            app.drain_consumers().await;
            let (_, body) = alice
                .call(Method::GET, &format!("/v1/projects/{name}/events"), None)
                .await;
            events = body;
            if events[0]["sha"] == pushed["head"] {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let latest = &events[0];
        assert_eq!(latest["sha"], pushed["head"], "{events}");
        assert_eq!(
            (
                latest["class"].as_str().unwrap(),
                latest["action"].as_str().unwrap()
            ),
            expected
        );
        assert_eq!(latest["outcome"], "accepted");
    }
    let (_, detail) = alice
        .call(Method::GET, &format!("/v1/projects/{name}"), None)
        .await;
    assert!(detail["watch"]["last_rendered_sha"].is_string(), "{detail}");

    // ── permissions: viewer reads only; member creates; delete is admin+ ───
    let mut vic = join(&app, &mut alice, &unique("vic"), "viewer").await;
    let (status, _) = vic
        .call(Method::GET, &format!("/v1/projects/{name}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = vic
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("v-{tag}"), "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let mut mo = join(&app, &mut alice, &unique("mo"), "member").await;
    let (status, _) = mo
        .call(
            Method::DELETE,
            &format!("/v1/projects/{name}?confirm={name}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // ── R70: another team cannot even see it ───────────────────────────────
    let mut eve = app.sign_in(&unique("eve")).await;
    let (status, _) = eve
        .call(Method::GET, &format!("/v1/projects/{name}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // ── delete needs the slug typed, keeps the repo; then import it back ───
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/projects/{name}?confirm=nope"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/projects/{name}?confirm={name}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        fake_file(&app, &registry_repo, &format!("projects/{name}.yml"))
            .await
            .is_none()
    );
    assert!(
        fake_file(&app, &name, "README.md").await.is_some(),
        "the data repo is untouched"
    );
    let (status, imported) = alice
        .call(
            Method::POST,
            "/v1/projects/import",
            Some(json!({ "repo_url": format!("fake-user/{name}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    assert_eq!(imported["seeded_from"], "import");
    let entry = fake_file(&app, &registry_repo, &format!("projects/{name}.yml"))
        .await
        .unwrap();
    assert!(entry.contains("  seededFrom: import\n  notes: "), "{entry}");

    // ── the assistant creates a project, as alice ──────────────────────────
    let bot = format!("bot-{tag}");
    let convo = ask(
        &app,
        &mut alice,
        &format!(r#"call projects.create {{"name":"{bot}"}}"#),
    )
    .await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let (status, created) = alice
        .call(Method::GET, &format!("/v1/projects/{bot}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{convo}");
    assert_eq!(created["status"], "active");
    let (_, log) = alice
        .call(Method::GET, &format!("/v1/teams/{team_id}/audit"), None)
        .await;
    assert!(
        log.as_array()
            .unwrap()
            .iter()
            .any(|e| e["action"] == "project.created"
                && e["actor"].to_string().to_lowercase().contains("assistant"))
    );
}

/// No privilege escalation through roles or invitations, API keys stay in their lane, and a sign-in
/// link is previewed before it is used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escalation_and_key_limits_hold() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": "Guarded" })),
        )
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();

    // A recruiter may invite, but only into roles it fully holds.
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team_id}/roles/recruiter"),
            Some(json!({ "permissions": ["teams:read", "teams:invite"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let mut rick = join(&app, &mut alice, &unique("rick"), "recruiter").await;
    let (status, refused) = rick
        .call(
            Method::POST,
            "/v1/teams/current/invitations",
            Some(json!({ "email": unique("mallory"), "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    let (status, ok) = rick
        .call(
            Method::POST,
            "/v1/teams/current/invitations",
            Some(json!({ "email": unique("peer"), "role": "recruiter" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{ok}");

    // Nobody changes their own role; an admin cannot grant owner-only powers via a custom role.
    let bob_email = unique("bob");
    let mut bob = join(&app, &mut alice, &bob_email, "admin").await;
    let (_, me) = bob.call(Method::GET, "/v1/auth/me", None).await;
    let bob_id = me["account"]["id"].as_str().unwrap().to_owned();
    let (status, _) = bob
        .call(
            Method::PUT,
            &format!("/v1/teams/{team_id}/members/{bob_id}"),
            Some(json!({ "role": "member" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = bob
        .call(
            Method::PUT,
            &format!("/v1/teams/{team_id}/roles/superuser"),
            Some(json!({ "permissions": ["teams:delete"] })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "owner-only is never grantable"
    );

    // API keys: no assistant, no key management, only their own workspace in listings.
    let (status, issued) = alice
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "ci", "scopes": ["teams:read", "assistant:use"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut robot = app.client();
    robot.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    let (status, _) = robot
        .call(
            Method::POST,
            "/v1/assistant/conversations",
            Some(json!({ "content": "call teams.members {}" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = robot.call(Method::GET, "/v1/account/api-keys", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, teams) = robot.call(Method::GET, "/v1/teams", None).await;
    assert_eq!(teams.as_array().unwrap().len(), 1, "{teams}");
    let (_, me) = robot.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(me["workspaces"].as_array().unwrap().len(), 1, "{me}");

    // A link is previewed (not consumed) before anyone clicks.
    let (status, _) = app
        .client()
        .call(
            Method::POST,
            "/v1/auth/verify/preview",
            Some(json!({ "token": "nope" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Spec 007 T4: removing a member closes their open console socket at once (the `member.removed`
/// event), not at the next minute's re-check.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_member_loses_their_console_at_once() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let Some((database_url, db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping");
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let config = Config {
        database_url,
        db_roles,
        bind: "127.0.0.1:0".parse().unwrap(),
        web_dir: PathBuf::from("does-not-exist"),
        public_url: base.clone(),
        db_max_connections: 5,
        seal_keys: Some(E2E_SEAL_KEYS.into()),
        client_address: ever_one_http_api::ClientAddressRule::default(),
        login_providers: None,
        plugins: json!({
            "mail": { "capture": true, "transport": "log" },
            "model-fake": { "enabled": true },
            // The notifications router is shared by every test app: each must declare the fake
            // channel's `fake.*` events, or its pass moves past another test's and routes nothing.
            "notify-fake": { "enabled": true },
            "vcs-fake": { "enabled": true },
            "console": { "command": "git --version", "default_runner": "local" },
            "renderer-zero": { "enabled": false },
            "integrations": { "enabled": false },
            "storage-fs": { "root": std::env::temp_dir().join("ever-one-e2e-storage").to_string_lossy() },
        }),
    };
    let slot = slot().await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let router = assembled.router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let cancel = tokio_util::sync::CancellationToken::new();
    let fanout = tokio::spawn(crate::fanout::run(
        assembled.state.pool.clone(),
        assembled.state.hub.clone(),
        assembled.projection.clone(),
        cancel.clone(),
    ));
    let app = App::new(&config, assembled, jobs, slot);

    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Revoke {tag}") })),
        )
        .await;
    let name = format!("rv-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, session) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let id = session["id"].as_str().unwrap().to_owned();

    let bob_email = unique("bob");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/teams/current/invitations",
            Some(json!({ "email": bob_email, "role": "member" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = app
        .link_for(&bob_email, "/invite/")
        .await
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let mut bob = app.sign_in(&bob_email).await;
    let (status, body) = bob
        .call(
            Method::POST,
            &format!("/v1/teams/invitations/{token}/accept"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let cookie = bob
        .cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let mut request = format!("{}/rt/console/{id}", base.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    let mut socket = tokio_tungstenite::connect_async(request).await.unwrap().0;
    until_read(&app, &format!("team:{}", team["id"].as_str().unwrap())).await;
    until_listening(&app).await;

    let (_, removed) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "teams__remove_member", "arguments": { "email": bob_email } } }),
            ),
        )
        .await;
    assert_eq!(removed["result"]["isError"], false, "{removed}");

    // Inside the minute's re-check: only the event can close it this fast.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(50);
    let mut told = false;
    loop {
        match tokio::time::timeout_at(deadline, socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["kind"] == "error" {
                    told = frame["message"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("access");
                }
            }
            Ok(Some(Ok(Message::Close(_)) | Err(_)) | None) => break,
            Ok(Some(Ok(_))) => {}
            Err(tokio::time::error::Elapsed { .. }) => {
                panic!("the socket stayed open after the member was removed")
            }
        }
    }
    assert!(told, "the page is told why");
    cancel.cancel();
    let _ = fanout.await;
}

/// Waits until something in this process reads `topic`: a socket or a stream subscribes a moment
/// after its request was answered, and what is published before is not for it.
async fn until_read(app: &App, topic: &str) {
    let state = &app.assembled.state;
    for _ in 0..looks(20) {
        let probe = ever_one_core::Event::new(
            ulid::Ulid::new(),
            0,
            topic.to_owned(),
            "test.probe".to_owned(),
            time::OffsetDateTime::now_utc(),
            json!({}),
        );
        if state.hub.publish(app.assembled.projection.redact(probe)) > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("nothing reads `{topic}`");
}

/// Waits until this process's fan-out hears what commits: it LISTENs a moment after it was
/// started, and what commits before is not for it.
async fn until_listening(app: &App) {
    let state = &app.assembled.state;
    let topic = format!("test:{}", ulid::Ulid::new().to_string().to_lowercase());
    let mut heard = state.hub.subscribe(&topic);
    for _ in 0..looks(250) {
        let mut tx = state.pool.begin().await.unwrap();
        let probe = ever_one_core::PendingEvent::new(topic.clone(), "test.probe", json!({}));
        ever_one_db::OutboxWriter::append(&mut tx, &probe)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        if tokio::time::timeout(std::time::Duration::from_millis(250), heard.recv())
            .await
            .is_ok()
        {
            return;
        }
    }
    panic!("the fan-out hears nothing");
}

/// Spec 007 T4: a removed member's event stream ends at once (the next reconnect is authorised
/// afresh and refused), not at its 15-minute age limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_member_loses_their_event_stream_at_once() {
    let Some(app) = app().await else { return };
    let cancel = tokio_util::sync::CancellationToken::new();
    let fanout = tokio::spawn(crate::fanout::run(
        app.assembled.state.pool.clone(),
        app.assembled.state.hub.clone(),
        app.assembled.projection.clone(),
        cancel.clone(),
    ));
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": "Streams" })),
        )
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();
    let bob_email = unique("bob");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/teams/current/invitations",
            Some(json!({ "email": bob_email, "role": "member" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = app
        .link_for(&bob_email, "/invite/")
        .await
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let mut bob = app.sign_in(&bob_email).await;
    let (status, body) = bob
        .call(
            Method::POST,
            &format!("/v1/teams/invitations/{token}/accept"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let cookie = bob
        .cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/rt/sse?topics=team:{team_id}"))
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body();
    until_read(&app, &format!("team:{team_id}")).await;
    until_listening(&app).await;
    let (_, removed) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "teams__remove_member", "arguments": { "email": bob_email } } }),
            ),
        )
        .await;
    assert_eq!(removed["result"]["isError"], false, "{removed}");
    let deadline = tokio::time::Instant::now() + GIVE_UP;
    loop {
        match tokio::time::timeout_at(deadline, stream.frame()).await {
            Ok(Some(Ok(_))) => {}
            Ok(None | Some(Err(_))) => break,
            Err(tokio::time::error::Elapsed { .. }) => {
                panic!("the stream stayed open after the member was removed")
            }
        }
    }
    cancel.cancel();
    let _ = fanout.await;
}

/// Spec 007 T4: a member removed after their stream was allowed and before the server watches for
/// it loses the stream too. No fan-out runs here: like an event published before the watch, the
/// removal's never reaches the stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_removed_before_their_stream_is_read_loses_it() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": "Streams" })),
        )
        .await;
    let topic = format!("team:{}", team["id"].as_str().unwrap());
    let bob_email = unique("bob");
    let bob = join(&app, &mut alice, &bob_email, "member").await;
    let cookie = bob
        .cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/rt/sse?topics={topic}"))
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let (_, removed) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "teams__remove_member", "arguments": { "email": bob_email } } }),
            ),
        )
        .await;
    assert_eq!(removed["result"]["isError"], false, "{removed}");

    let mut stream = response.into_body();
    tokio::time::timeout(GIVE_UP, async {
        while let Some(Ok(_)) = stream.frame().await {}
    })
    .await
    .expect("the stream of a removed member ends");
}

/// The LISTEN fan-out delivers a committed event to this process's hub — the path every `serve`
/// replica relies on, since the worker's dispatcher does not feed it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fanout_delivers_committed_events_to_this_process() {
    let Some(app) = app().await else { return };
    let cancel = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(crate::fanout::run(
        app.assembled.state.pool.clone(),
        app.assembled.state.hub.clone(),
        app.assembled.projection.clone(),
        cancel.clone(),
    ));
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, team) = alice
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Live" })))
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();
    let mut sub = app
        .assembled
        .state
        .hub
        .subscribe(&format!("team:{team_id}"));
    // Once the fan-out listens, change something that publishes on the topic.
    until_listening(&app).await;
    let (status, _) = alice
        .call(
            Method::PATCH,
            &format!("/v1/teams/{team_id}"),
            Some(json!({ "name": "Live 2" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let delivery = tokio::time::timeout(GIVE_UP, sub.recv())
        .await
        .expect("an event")
        .expect("the topic stays open");
    match delivery {
        ever_one_realtime::Delivery::Event(e) => {
            assert_eq!(e.event_type, "team.renamed");
            assert_eq!(e.data["name"], "Live 2");
        }
        other @ ever_one_realtime::Delivery::Lagged { .. } => panic!("unexpected {other:?}"),
    }
    cancel.cancel();
    let _ = task.await;
}

/// The console end to end over real sockets: a session on the in-process local runner runs a
/// program in a PTY, a browser attaches over the WebSocket, sees its output and its exit, and the
/// session is recorded as completed. Re-attaching afterwards replays the scrollback.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_runs_a_program_and_streams_it() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let Some((database_url, db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping");
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let config = Config {
        database_url,
        db_roles,
        bind: "127.0.0.1:0".parse().unwrap(),
        web_dir: PathBuf::from("does-not-exist"),
        public_url: base.clone(),
        db_max_connections: 5,
        seal_keys: Some(E2E_SEAL_KEYS.into()),
        client_address: ever_one_http_api::ClientAddressRule::default(),
        login_providers: None,
        plugins: json!({
            "mail": { "capture": true, "transport": "log" },
            "model-fake": { "enabled": true },
            // The notifications router is shared by every test app: each must declare the fake
            // channel's `fake.*` events, or its pass moves past another test's and routes nothing.
            "notify-fake": { "enabled": true },
            "vcs-fake": { "enabled": true },
            "console": { "command": "git --version", "default_runner": "local" },
            "renderer-zero": { "enabled": false },
            "integrations": { "enabled": false },
            "storage-fs": { "root": std::env::temp_dir().join("ever-one-e2e-storage").to_string_lossy() },
        }),
    };
    let slot = slot().await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let router = assembled.router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let app = App::new(&config, assembled, jobs, slot);

    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, _) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Term {tag}") })),
        )
        .await;
    let name = format!("term-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");

    let (status, session) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let id = session["id"].as_str().unwrap().to_owned();
    assert_eq!(session["runner"], "local");
    // R102: 055's `ready` (the in-process agent may already have dialled in by now).
    assert!(session["ready"].is_boolean(), "{session}");

    let cookie = alice
        .cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let attach = |cookie: String| {
        let url = format!("{}/rt/console/{id}", base.replace("http://", "ws://"));
        async move {
            let mut request = url.into_client_request().unwrap();
            request
                .headers_mut()
                .insert("cookie", cookie.parse().unwrap());
            tokio_tungstenite::connect_async(request).await.unwrap().0
        }
    };
    let mut socket = attach(cookie.clone()).await;
    let mut output = Vec::new();
    let mut exit = None;
    let mut seen_output = false;
    // R60: job events, decoded from the `log` frame's JSON-string `data`.
    let mut events: Vec<Value> = Vec::new();
    let deadline = tokio::time::Instant::now() + GIVE_UP;
    while exit.is_none() {
        let next = tokio::time::timeout_at(deadline, socket.next())
            .await
            .expect("the program finishes");
        let Some(Ok(Message::Text(text))) = next else {
            continue;
        };
        let frame: Value = serde_json::from_str(&text).unwrap();
        match frame["kind"].as_str() {
            Some("stdout") => {
                use base64::Engine as _;
                // R102: output only flows once the session is ready. `git --version` may already
                // have ended by now, but it never streams while still `starting`.
                if !seen_output {
                    seen_output = true;
                    let (_, now) = alice
                        .call(Method::GET, &format!("/v1/console/sessions/{id}"), None)
                        .await;
                    assert_ne!(now["state"], "starting", "{now}");
                }
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(frame["data"].as_str().unwrap())
                    .unwrap();
                // Answer a cursor-position query like a real terminal (Windows ConPTY asks one
                // before the program's first output; xterm.js answers it in the browser).
                if bytes.windows(4).any(|w| w == b"[6n") {
                    let answer = base64::engine::general_purpose::STANDARD.encode(b"[1;1R");
                    let _ = socket
                        .send(Message::Text(
                            json!({ "kind": "stdin", "data": answer })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                output.extend(bytes);
            }
            Some("log") => {
                assert!(frame.get("entry").is_none(), "{frame}");
                let data = frame["data"].as_str().expect("`data` is a JSON string");
                events.push(serde_json::from_str(data).unwrap());
            }
            Some("exit") => exit = Some(frame),
            _ => {}
        }
    }
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("git version"), "{text}");
    assert_eq!(exit.unwrap()["reason"], "completed");
    // `vcs-fake` has no clone URL: no checkout, so nothing to push back, said before the exit.
    assert_eq!(
        events,
        [
            json!({ "name": "checkout", "data": { "ok": true, "result": "no-repository" } }),
            json!({ "name": "push-back", "data": { "ok": true, "result": "disabled" } }),
        ],
        "{events:?}"
    );
    let _ = socket.close(None).await;

    // Recorded as completed; a re-attach replays what happened.
    let mut state = Value::Null;
    for _ in 0..looks(100) {
        let (_, s) = alice
            .call(Method::GET, &format!("/v1/console/sessions/{id}"), None)
            .await;
        state = s;
        if state["state"] == "ended" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(state["state"], "ended", "{state}");
    assert_eq!(state["ended_reason"], "completed");
    assert_eq!(state["ready"], false, "an ended job is never ready");
    assert_eq!(
        state["ended_detail"],
        Value::Null,
        "the program ended it, not the platform"
    );
    let mut again = attach(cookie).await;
    let mut replayed = String::new();
    let mut replayed_events: Vec<Value> = Vec::new();
    while let Ok(Some(Ok(Message::Text(t)))) = tokio::time::timeout(GIVE_UP, again.next()).await {
        replayed.push_str(&t);
        let frame: Value = serde_json::from_str(&t).unwrap();
        if frame["kind"] == "log" {
            replayed_events.push(serde_json::from_str(frame["data"].as_str().unwrap()).unwrap());
        }
        if t.contains("\"exit\"") {
            break;
        }
    }
    assert!(replayed.contains("\"stdout\""), "{replayed}");
    assert!(replayed.contains("\"exit\""), "{replayed}");
    assert_eq!(replayed_events, events, "the events replay before the exit");
    let _ = again.send(Message::Close(None)).await;
}

/// Polls a deployment until it reaches a terminal status.
async fn settled(client: &mut Client, id: &str) -> Value {
    for _ in 0..looks(20) {
        let (status, d) = client
            .call(Method::GET, &format!("/v1/deployments/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{d}");
        if matches!(d["status"].as_str(), Some("ready" | "error" | "canceled")) {
            return d;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("deployment {id} never settled")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operational_surfaces_secrets_domains_deployments_logs() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, _) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Ops {tag}") })),
        )
        .await;
    let registry_repo = format!("ops-ws-{tag}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/projects/registry",
            Some(json!({ "provider": "fake", "repo": registry_repo, "create": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let name = format!("ops-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");

    // ── secrets: values never come back; selection is written Git-first ───
    let (status, backends) = alice.call(Method::GET, "/v1/secrets/backends", None).await;
    assert_eq!(status, StatusCode::OK, "{backends}");
    assert!(
        backends
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["id"] == "ever" && b["configured"] == true && b["readable"] == true)
    );
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(json!({ "project": name, "environment": "production", "name": "API_KEY", "value": "s3cr3t-value" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(json!({ "project": name, "environment": "production", "name": "bad-name", "value": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, listing) = alice
        .call(Method::GET, &format!("/v1/secrets?project={name}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    assert_eq!(listing["backend"], "ever");
    assert_eq!(listing["source"], "default");
    assert_eq!(listing["secrets"][0]["name"], "API_KEY");
    assert_eq!(listing["secrets"][0]["readable"], true);
    assert!(!listing.to_string().contains("s3cr3t-value"), "{listing}");

    let (status, selected) = alice
        .call(
            Method::POST,
            "/v1/secrets/selection",
            Some(json!({ "project": name, "backend": "ever" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{selected}");
    assert_eq!(selected["source"], "project");
    assert_eq!(selected["git"]["status"], "committed", "{selected}");
    let ever_yml = fake_file(&app, &name, "ever.yml").await.expect("ever.yml");
    assert!(
        ever_yml.contains("secrets:\n  provider: ever\n"),
        "{ever_yml}"
    );
    let (_, listing) = alice
        .call(Method::GET, &format!("/v1/secrets?project={name}"), None)
        .await;
    assert_eq!(listing["git_backend"], "ever");
    assert_eq!(listing["divergent"], false);

    let (status, exported) = alice
        .call(
            Method::POST,
            "/v1/secrets/export",
            Some(json!({ "project": name, "environment": "production" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    assert_eq!(exported["API_KEY"], "s3cr3t-value");

    // A backend that cannot serve this project says so, typed — never a silent fallback.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/secrets/selection",
            Some(json!({ "project": name, "backend": "github" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = alice
        .call(Method::GET, &format!("/v1/secrets?project={name}"), None)
        .await;
    assert_eq!(status.as_u16(), 422, "{body}");
    assert_eq!(body["type"], "urn:ever-one:backend-unsupported");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/secrets/selection",
            Some(json!({ "project": name, "backend": null })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"], "default");
    let ever_yml = fake_file(&app, &name, "ever.yml").await.expect("ever.yml");
    assert!(!ever_yml.contains("provider:"), "{ever_yml}");
    let (status, posture) = alice.call(Method::GET, "/v1/secrets/posture", None).await;
    assert_eq!(status, StatusCode::OK, "{posture}");
    assert!(
        posture["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["slug"] == name.as_str())
    );

    // A viewer sees names but cannot write or export.
    let mut viewer = join(&app, &mut alice, &unique("vic"), "viewer").await;
    let (status, _) = viewer
        .call(Method::GET, &format!("/v1/secrets?project={name}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = viewer
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(
                json!({ "project": name, "environment": "production", "name": "X", "value": "y" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = viewer
        .call(
            Method::POST,
            "/v1/secrets/export",
            Some(json!({ "project": name, "environment": "production" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // ── domains: add → verify (no record, record, DNS down) → attach ───────
    let domain = format!("careers-{tag}.example.com");
    for bad in ["1.2.3.4", "co.uk", "*.co.uk", "x.ever.sh", "x.ever.app"] {
        let (status, _) = alice
            .call(Method::POST, "/v1/domains", Some(json!({ "name": bad })))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let (status, d) = alice
        .call(
            Method::POST,
            "/v1/domains",
            Some(json!({ "name": domain.to_uppercase() })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{d}");
    assert_eq!(d["name"], domain.as_str());
    assert_eq!(d["status"], "pending");
    let record_name = d["challenge"]["record_name"].as_str().unwrap().to_owned();
    let record_value = d["challenge"]["record_value"].as_str().unwrap().to_owned();
    assert_eq!(record_name, format!("_ever-challenge.{domain}"));
    assert!(record_value.starts_with("ever-verify=") && record_value.len() == 12 + 32);

    let (status, d) = alice
        .call(Method::POST, &format!("/v1/domains/{domain}/verify"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{d}");
    assert_eq!(d["status"], "failed");
    // Attaching an unverified domain is refused.
    let (status, _) = alice
        .call(
            Method::POST,
            &format!("/v1/domains/{domain}/attach"),
            Some(json!({ "projects": [name] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // DNS down: nothing changes, and it says why.
    let (status, _) = alice
        .call(
            Method::PUT,
            "/v1/dns-fake/records",
            Some(json!({ "name": record_name, "type": "TXT", "unavailable": true })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = alice
        .call(Method::POST, &format!("/v1/domains/{domain}/verify"), None)
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["type"], "urn:ever-one:verification-unavailable");
    let (_, d) = alice
        .call(Method::GET, &format!("/v1/domains/{domain}"), None)
        .await;
    assert_eq!(d["status"], "failed");

    let (status, _) = alice
        .call(
            Method::PUT,
            "/v1/dns-fake/records",
            Some(json!({ "name": record_name, "type": "TXT", "values": ["unrelated", record_value] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, d) = alice
        .call(Method::POST, &format!("/v1/domains/{domain}/verify"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{d}");
    assert_eq!(d["status"], "verified");
    assert!(d["verified_at"].is_string());

    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/domains/{domain}/attach"),
            Some(json!({ "projects": [name] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mirrored"][0]["git"]["status"], "committed", "{body}");
    let entry = fake_file(&app, &registry_repo, &format!("projects/{name}.yml"))
        .await
        .expect("entry");
    assert!(
        entry.contains(&format!("deploy:\n  domains:\n    - {domain}\n")),
        "{entry}"
    );
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/domains/{domain}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, attached) = alice
        .call(Method::GET, &format!("/v1/domains/project/{name}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{attached}");
    assert_eq!(attached[0]["name"], domain.as_str());
    let (status, _) = alice
        .call(
            Method::POST,
            &format!("/v1/domains/{domain}/detach"),
            Some(json!({ "projects": [name] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let entry = fake_file(&app, &registry_repo, &format!("projects/{name}.yml"))
        .await
        .expect("entry");
    assert!(!entry.contains(&domain), "{entry}");
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/domains/{domain}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // ── deployments: deploy → ready, pointers, rollback, promote, ingest ───
    let (status, first) = alice
        .call(
            Method::POST,
            "/v1/deployments",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let first_id = first["id"].as_str().unwrap().to_owned();
    assert!(first_id.starts_with("dpl_"));
    let first = settled(&mut alice, &first_id).await;
    assert_eq!(first["status"], "ready", "{first}");
    assert_eq!(
        first["url"],
        format!("https://{name}.fake.ever.test").as_str()
    );
    assert_eq!(first["provisioning"]["status"], "provisioned");
    assert_ne!(first["renderId"], first["id"]);

    let (_, second) = alice
        .call(
            Method::POST,
            "/v1/deployments",
            Some(json!({ "project": name })),
        )
        .await;
    let second_id = second["id"].as_str().unwrap().to_owned();
    let second = settled(&mut alice, &second_id).await;
    assert_eq!(second["status"], "ready");

    let current = |pointers: &Value| {
        pointers
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["env"] == "production")
            .cloned()
            .unwrap()
    };
    // `ready` is visible before the reporter moves the pointer (it re-points the target first).
    let mut prod = Value::Null;
    for _ in 0..looks(20) {
        let (_, pointers) = alice
            .call(
                Method::GET,
                &format!("/v1/deployments/current?project={name}"),
                None,
            )
            .await;
        prod = current(&pointers);
        if prod["current"]["id"] == second_id.as_str() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(prod["current"]["id"], second_id.as_str(), "{prod}");
    assert_eq!(prod["rolledBack"], false);

    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollback",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, pointers) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments/current?project={name}"),
            None,
        )
        .await;
    let prod = current(&pointers);
    assert_eq!(prod["current"]["id"], first_id.as_str());
    assert_eq!(prod["rolledBack"], true);
    assert_eq!(prod["latest"]["id"], second_id.as_str());

    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/{second_id}/promote"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, pointers) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments/current?project={name}"),
            None,
        )
        .await;
    assert_eq!(current(&pointers)["current"]["id"], second_id.as_str());

    // A viewer can read but not roll back.
    let (status, _) = viewer
        .call(
            Method::POST,
            "/v1/deployments/rollback",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // R77: one row per shipped render, however often it is reported.
    let ingest = json!({ "project": name, "target": "vercel", "renderId": format!("ext-{tag}"),
                        "url": "https://ext.example.com", "status": "ready" });
    let (status, a) = alice
        .call(Method::POST, "/v1/deployments/ingest", Some(ingest.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{a}");
    let (_, b) = alice
        .call(Method::POST, "/v1/deployments/ingest", Some(ingest))
        .await;
    assert_eq!(a["id"], b["id"]);
    assert_eq!(a["source"], "cli");
    // Attributed through the repo→project lookup, as a provider reports it; a deploy of a repo
    // no project here uses is dropped and logged, never guessed.
    let (status, by_repo) = alice
        .call(
            Method::POST,
            "/v1/deployments/ingest",
            Some(
                json!({ "repo": format!("fake-user/{}", project["repo"].as_str().unwrap()),
                         "target": "vercel", "renderId": format!("ext2-{tag}"),
                         "status": "ready" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{by_repo}");
    assert_eq!(by_repo["projectId"], project["id"], "{by_repo}");
    let (status, dropped) = alice
        .call(
            Method::POST,
            "/v1/deployments/ingest",
            Some(json!({ "repo": "someone/elsewhere", "target": "vercel",
                         "renderId": format!("ext3-{tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{dropped}");
    assert_eq!(dropped["dropped"], "unattributed");
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/deployments/ingest",
            Some(json!({ "project": "no-such-project", "target": "vercel",
                         "renderId": format!("ext4-{tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a named slug must exist");

    let (status, list) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments?project={name}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        list["items"].as_array().unwrap().len(),
        4,
        "with the one found by repo"
    );
    let (_, page) = alice
        .call(Method::GET, "/v1/deployments?limit=1", None)
        .await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert!(page["nextCursor"].is_string());
    assert_eq!(page["items"][0]["project"], name.as_str());

    // ── logs: the builds wrote records; bodies are not kept by default ─────
    let (status, logs) = alice
        .call(Method::GET, &format!("/v1/logs?project={name}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    let items = logs["items"].as_array().unwrap();
    assert!(items.len() >= 4, "{logs}");
    assert!(items.iter().all(|e| e["source"] == "build"));
    assert!(items.iter().all(|e| e.get("message").is_none()), "{logs}");
    let (_, errors) = alice
        .call(
            Method::GET,
            &format!("/v1/logs?project={name}&level=error"),
            None,
        )
        .await;
    assert!(errors["items"].as_array().unwrap().is_empty());
    let (_, one) = alice
        .call(
            Method::GET,
            &format!("/v1/logs?project={name}&limit=1"),
            None,
        )
        .await;
    let cursor = one["nextCursor"].as_str().unwrap().to_owned();
    let (_, next) = alice
        .call(
            Method::GET,
            &format!("/v1/logs?project={name}&limit=1&cursor={cursor}"),
            None,
        )
        .await;
    assert_ne!(next["items"][0]["id"], one["items"][0]["id"]);
    let (status, _) = alice.call(Method::GET, "/v1/logs?project=../x", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // ── compute: project then team then default; Git-first sandbox; no silent fallback ──
    let (status, c) = alice
        .call(Method::GET, &format!("/v1/compute?project={name}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    assert_eq!(c["sandbox"]["effective"], "node:vm");
    assert_eq!(c["sandbox"]["source"], "default");
    let (status, c) = alice
        .call(
            Method::PUT,
            "/v1/compute",
            Some(json!({ "project": name, "sandbox": "vercel-sandbox" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    assert_eq!(c["sandbox"]["effective"], "vercel-sandbox");
    assert_eq!(c["sandbox"]["source"], "project");
    assert_eq!(c["git"]["status"], "committed", "{c}");
    let ever_yml = fake_file(&app, &name, "ever.yml").await.expect("ever.yml");
    assert!(
        ever_yml.contains(
            "sandbox: vercel-sandbox
"
        ),
        "{ever_yml}"
    );
    let (status, c) = alice
        .call(
            Method::PUT,
            "/v1/compute",
            Some(json!({ "runner": "rivet" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    assert_eq!(c["runner"]["effective"], "rivet");
    assert_eq!(c["runner"]["status"], "selected-but-unprovisioned");
    // R102: the project's chosen runner is not set up here — a typed error, not another runner.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .starts_with("runner-unprovisioned"),
        "{body}"
    );
    let (status, c) = alice
        .call(Method::PUT, "/v1/compute", Some(json!({ "runner": null })))
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    assert_eq!(c["runner"]["source"], "default");
    let (status, _) = viewer
        .call(Method::PUT, "/v1/compute", Some(json!({ "runner": "k8s" })))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, team) = alice.call(Method::GET, "/v1/compute/projects", None).await;
    assert_eq!(status, StatusCode::OK, "{team}");
    assert!(
        team.as_array()
            .unwrap()
            .iter()
            .any(|p| p["slug"] == name.as_str() && p["sandbox"]["effective"] == "vercel-sandbox")
    );
}

/// A token `app`'s logs plugin mints for a runtime of `project` (`LogSinks::ingest_token`).
async fn log_ingest_token(app: &App, project_id: &str) -> String {
    let resources = app.assembled.composition.host.resources();
    let project = resources
        .get::<ever_one_project_registry_api::ProjectDirectory>()
        .unwrap()
        .by_id(project_id)
        .await
        .unwrap();
    resources
        .get::<ever_one_logs_api::LogSinks>()
        .unwrap()
        .ingest_token(&project, "production")
        .await
        .unwrap()
        .expect("logs are on")
}

/// `seconds` ago, as the framework writes a timestamp.
fn ago(seconds: i64) -> String {
    (time::OffsetDateTime::now_utc() - time::Duration::seconds(seconds))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

/// A fresh person with a team of their own and one project in it: the person, the project's
/// slug and its id.
async fn logs_project(app: &App, label: &str) -> (Client, String, String) {
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let _ = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("{label} {tag}") })),
        )
        .await;
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/projects/registry",
            Some(
                json!({ "provider": "fake", "repo": format!("{label}-ws-{tag}"), "create": true }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let name = format!("{label}-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let id = project["id"].as_str().unwrap().to_owned();
    (alice, name, id)
}

/// The request ids of a page's records this test wrote (`req-…`): another app sharing the queue
/// may run the project's build, whose records have none.
fn request_ids(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["requestId"].as_str())
        .filter(|id| id.starts_with("req-"))
        .map(str::to_owned)
        .collect()
}

/// The page's record with request id `id` (`null` when absent).
fn by_request(page: &Value, id: &str) -> Value {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["requestId"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

/// A runtime's log-ingest token stops working when it is revoked (hosting revokes a removed
/// preview's) and when its project is deleted: 401 from then on, which tells the runtime to stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_or_orphaned_log_ingest_token_gets_401() {
    let Some(app) = app().await else { return };
    let (mut alice, name, project_id) = logs_project(&app, "revoked").await;
    let entry = json!({ "entries": [{ "timestamp": ago(1), "level": "info", "source": "runtime",
                                      "message": "hello" }] });
    let post = |token: String| {
        let entry = entry.clone();
        let app = &app;
        async move {
            bearer_call(app, Method::POST, "/v1/logs/ingest", &token, Some(entry))
                .await
                .0
        }
    };

    // Revoked through the logs slot, as hosting does for a removed preview.
    let revoked = log_ingest_token(&app, &project_id).await;
    assert_eq!(post(revoked.clone()).await, StatusCode::ACCEPTED);
    app.assembled
        .composition
        .host
        .resources()
        .get::<ever_one_logs_api::LogSinks>()
        .unwrap()
        .revoke_ingest_token(&revoked)
        .await
        .unwrap();
    assert_eq!(post(revoked).await, StatusCode::UNAUTHORIZED);

    // Every token of a deleted project, once the logs plugin hears of it; and before it does,
    // a token whose project is gone is refused just the same.
    let orphaned = log_ingest_token(&app, &project_id).await;
    assert_eq!(post(orphaned.clone()).await, StatusCode::ACCEPTED);
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/projects/{name}?confirm={name}"),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(post(orphaned.clone()).await, StatusCode::UNAUTHORIZED);
    app.drain_consumers().await;
    let revoked_at: Option<time::OffsetDateTime> =
        sqlx::query_scalar("SELECT revoked_at FROM p_logs.ingest_tokens WHERE token_hash = $1")
            .bind(ever_one_auth::tokens::hash(&orphaned))
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(
        revoked_at.is_some(),
        "the deleted project's token is revoked"
    );
}

/// A deleted team's runtimes stop shipping too. Deleting a team only marks it (its projects stay
/// in the registry), so ingest refuses a token whose team is deleted at once, and the logs plugin
/// revokes the team's tokens when it hears `team.deleted`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_teams_log_ingest_tokens_get_401() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Gone team {tag}") })),
        )
        .await;
    assert!(status.is_success(), "{status} {team}");
    let team_id = team["id"].as_str().unwrap().to_owned();
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/projects/registry",
            Some(json!({ "provider": "fake", "repo": format!("gone-ws-{tag}"), "create": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("gone-{tag}"), "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let token = log_ingest_token(&app, project["id"].as_str().unwrap()).await;
    let entry = json!({ "entries": [{ "timestamp": ago(1), "level": "info", "source": "runtime",
                                      "message": "hello" }] });
    let post = || async {
        bearer_call(
            &app,
            Method::POST,
            "/v1/logs/ingest",
            &token,
            Some(entry.clone()),
        )
        .await
        .0
    };
    assert_eq!(post().await, StatusCode::ACCEPTED);

    let (status, body) = alice
        .call(Method::DELETE, &format!("/v1/teams/{team_id}"), None)
        .await;
    assert!(status.is_success(), "{status} {body}");
    // Refused at once: the team is marked deleted, though its project is still registered.
    assert_eq!(post().await, StatusCode::UNAUTHORIZED);
    app.drain_consumers().await;
    let revoked_at: Option<time::OffsetDateTime> =
        sqlx::query_scalar("SELECT revoked_at FROM p_logs.ingest_tokens WHERE token_hash = $1")
            .bind(ever_one_auth::tokens::hash(&token))
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(revoked_at.is_some(), "the deleted team's token is revoked");

    // A workspace deleted with no event (an account's personal workspace goes with the account):
    // the prune job revokes its tokens.
    let (status, quiet) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Quiet team {tag}") })),
        )
        .await;
    assert!(status.is_success(), "{status} {quiet}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("quiet-{tag}"), "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let quiet_token = log_ingest_token(&app, project["id"].as_str().unwrap()).await;
    sqlx::query("UPDATE one_workspaces SET deleted_at = now() WHERE id = $1")
        .bind(quiet["id"].as_str().unwrap())
        .execute(app.inspect())
        .await
        .unwrap();
    // The handler itself, not a queued job another test's app could claim first (every app runs
    // `logs.prune`).
    app.jobs
        .handler("logs.prune")
        .expect("the logs prune job")
        .run(json!({}))
        .await;
    let revoked_at: Option<time::OffsetDateTime> =
        sqlx::query_scalar("SELECT revoked_at FROM p_logs.ingest_tokens WHERE token_hash = $1")
            .bind(ever_one_auth::tokens::hash(&quiet_token))
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(
        revoked_at.is_some(),
        "a quietly deleted workspace's token is revoked"
    );
}

/// R78 with R79: a runtime's records carry the framework's `degradation` (Zero 050 FR-028). The
/// listing returns it, normalised, and `degraded=true|false` filters on it with the cursor and
/// limit intact. Bodies are off by default, so only the kinds are kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_store_list_and_filter_the_frameworks_degradation() {
    let Some(app) = app().await else { return };
    let (mut alice, name, project_id) = logs_project(&app, "degraded").await;

    // Two degraded records, two clean ones (an empty list is clean).
    let token = log_ingest_token(&app, &project_id).await;
    let (status, _, body) = bearer_call(
        &app,
        Method::POST,
        "/v1/logs/ingest",
        &token,
        Some(json!({ "entries": [
            { "timestamp": ago(40), "level": "info", "source": "request", "route": "/",
              "requestId": "req-clean", "message": "GET / 200" },
            { "timestamp": ago(30), "level": "warn", "source": "request", "route": "/jobs",
              "requestId": "req-safe", "message": "GET /jobs 200",
              "degradation": [
                  { "kind": "safe-template", "detail": "the plan failed validation" },
                  { "kind": "skeleton" },
                  { "kind": "safe-template", "detail": "a second one is dropped" },
                  { "kind": "Not A Kind" },
              ] },
            { "timestamp": ago(20), "level": "info", "source": "request", "route": "/about",
              "requestId": "req-empty", "degradation": [] },
            { "timestamp": ago(10), "level": "warn", "source": "runtime", "route": "/team",
              "requestId": "req-heal", "degradation": [{ "kind": "heal-fallback",
                                                       "detail": "budget spent" }] },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    let list = |query: &str| format!("/v1/logs?project={name}{query}");
    let (status, all) = alice.call(Method::GET, &list(""), None).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    let ours = request_ids(&all);
    assert_eq!(
        ours,
        ["req-heal", "req-empty", "req-safe", "req-clean"],
        "{all}"
    );
    // Normalised (first of a kind wins, bad kinds dropped), and neither details nor messages
    // are kept.
    assert_eq!(
        by_request(&all, "req-safe")["degradation"],
        json!([{ "kind": "safe-template" }, { "kind": "skeleton" }]),
        "{all}"
    );
    assert_eq!(
        by_request(&all, "req-heal")["degradation"],
        json!([{ "kind": "heal-fallback" }])
    );
    for id in &ours {
        let record = by_request(&all, id);
        assert!(record.get("message").is_none(), "{record}");
        if id == "req-empty" || id == "req-clean" {
            assert!(record.get("degradation").is_none(), "{record}");
        }
    }
    assert!(!all.to_string().contains("validation"), "{all}");
    assert!(!all.to_string().contains("budget"), "{all}");

    // The filter, both ways.
    let (_, degraded) = alice.call(Method::GET, &list("&degraded=true"), None).await;
    assert_eq!(
        request_ids(&degraded),
        ["req-heal", "req-safe"],
        "{degraded}"
    );
    assert_eq!(degraded["items"].as_array().unwrap().len(), 2, "{degraded}");
    let (_, clean) = alice
        .call(Method::GET, &list("&degraded=false"), None)
        .await;
    assert_eq!(request_ids(&clean), ["req-empty", "req-clean"], "{clean}");
    let (status, _) = alice.call(Method::GET, &list("&degraded=yes"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // With the other filters, the limit and the cursor.
    let (_, runtime) = alice
        .call(Method::GET, &list("&degraded=true&source=runtime"), None)
        .await;
    assert_eq!(request_ids(&runtime), ["req-heal"], "{runtime}");
    let (_, first) = alice
        .call(Method::GET, &list("&degraded=true&limit=1"), None)
        .await;
    assert_eq!(request_ids(&first), ["req-heal"], "{first}");
    let cursor = first["nextCursor"].as_str().unwrap().to_owned();
    let (_, second) = alice
        .call(
            Method::GET,
            &list(&format!("&degraded=true&limit=1&cursor={cursor}")),
            None,
        )
        .await;
    assert_eq!(request_ids(&second), ["req-safe"], "{second}");
    assert!(second["nextCursor"].is_null(), "{second}");
    // Team-wide too.
    let (_, team) = alice
        .call(Method::GET, "/v1/logs?degraded=true", None)
        .await;
    assert_eq!(request_ids(&team), ["req-heal", "req-safe"], "{team}");
}

/// R78 with R79: where bodies are kept, a degradation `detail` is kept as a message is: judged
/// whole (page content past the 200-character cut still keeps it out), then cut. And no field
/// carries a NUL to Postgres, which stores none in `text` or `jsonb`: one would fail the batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_keep_a_degradation_detail_only_where_bodies_are_kept() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "logs": { "retain_bodies": true } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, name, project_id) = logs_project(&app, "kept").await;
    let token = log_ingest_token(&app, &project_id).await;
    let content = format!("{}<body>", "a".repeat(220));
    let (status, _, body) = bearer_call(
        &app,
        Method::POST,
        "/v1/logs/ingest",
        &token,
        Some(json!({ "entries": [
            { "timestamp": ago(10), "level": "info", "source": "request", "route": "/",
              "requestId": "req-clean", "message": "GET / 200" },
            { "timestamp": ago(8), "level": "info", "source": "runtime", "route": "/n\u{0}ul",
              "requestId": "req-\u{0}nul", "tier": "cach\u{0}ed", "deploymentId": "dpl_\u{0}nul",
              "env": "prod\u{0}", "message": "a\u{0}b",
              "provenance": { "model": "m\u{0}1", "version": "v\u{0}1", "seed": "s\u{0}eed",
                              "dataVersion": "d\u{0}1" },
              "attributes": { "k\u{0}ey": "v\u{0}alue", "deep": { "in\u{0}ner": ["x\u{0}y", 7] } },
              "replay": { "pl\u{0}an": { "ste\u{0}ps": ["a\u{0}"] } } },
            { "timestamp": ago(5), "level": "warn", "source": "request", "route": "/jobs",
              "requestId": "req-kept", "message": "GET /jobs\u{0} 200",
              "degradation": [
                  { "kind": "safe-template", "detail": "the plan\u{0} failed validation" },
                  { "kind": "offline-agent", "detail": "<!doctype html><html><body>" },
                  { "kind": "claims-stripped", "detail": content },
                  { "kind": "skeleton", "detail": "y".repeat(250) },
              ] },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (_, degraded) = alice
        .call(
            Method::GET,
            &format!("/v1/logs?project={name}&degraded=true"),
            None,
        )
        .await;
    assert_eq!(request_ids(&degraded), ["req-kept"], "{degraded}");
    let kept = by_request(&degraded, "req-kept");
    assert_eq!(kept["message"], "GET /jobs 200", "{kept}");
    assert_eq!(
        kept["degradation"],
        json!([
            { "kind": "safe-template", "detail": "the plan failed validation" },
            { "kind": "offline-agent" },
            { "kind": "claims-stripped" },
            { "kind": "skeleton", "detail": "y".repeat(200) },
        ]),
        "a detail that looks like content is not kept: {kept}"
    );
    let (_, clean) = alice
        .call(
            Method::GET,
            &format!("/v1/logs?project={name}&degraded=false"),
            None,
        )
        .await;
    assert_eq!(request_ids(&clean), ["req-nul", "req-clean"], "{clean}");
    // Every field kept, without its NULs (the environment is the ingest token's).
    assert!(!clean.to_string().contains("\\u0000"), "{clean}");
    let nul = by_request(&clean, "req-nul");
    assert_eq!(
        (
            &nul["route"],
            &nul["tier"],
            &nul["deploymentId"],
            &nul["env"],
            &nul["message"]
        ),
        (
            &json!("/nul"),
            &json!("cached"),
            &json!("dpl_nul"),
            &json!("production"),
            &json!("ab")
        ),
        "{nul}"
    );
    assert_eq!(
        nul["provenance"],
        json!({ "model": "m1", "version": "v1", "seed": "seed", "dataVersion": "d1" })
    );
    assert_eq!(
        nul["attributes"],
        json!({ "key": "value", "deep": { "inner": ["xy", 7] } })
    );
    assert_eq!(nul["replay"], json!({ "plan": { "steps": ["a"] } }));
}

/// A plain HTTP/1.1 GET with an explicit Host header, over a raw socket (no client dependency).
async fn get_with_host(port: u16, host: &str, path: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut raw = Vec::new();
    // Bounded: a proxy that never closes fails the test instead of hanging the suite.
    tokio::time::timeout(GIVE_UP, stream.read_to_end(&mut raw))
        .await
        .unwrap_or_else(|_| panic!("GET {host}{path}: no complete answer within {GIVE_UP:?}"))
        .unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        // size\r\nbytes\r\n ... 0\r\n\r\n
        let mut out = String::new();
        let mut rest = rest;
        while let Some((size, tail)) = rest.split_once("\r\n") {
            let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            if n == 0 || tail.len() < n {
                break;
            }
            out.push_str(&tail[..n]);
            rest = tail.get(n + 2..).unwrap_or_default();
        }
        out
    } else {
        rest.to_owned()
    };
    (status, body)
}

/// The framework build stand-in: writes `ever.output/server/index.mjs` (a tiny server that says
/// which build it is and what `GREETING` it was given) and prints a JSON result line.
const BUILD_SCRIPT: &str = r"import { mkdirSync, writeFileSync } from 'node:fs';
const build = Date.now().toString(36) + Math.random().toString(36).slice(2, 6);
mkdirSync('ever.output/server', { recursive: true });
writeFileSync('ever.output/server/index.mjs', `import http from 'node:http';
const envelope = (data) => JSON.stringify({ apiVersion: 'v1', kitVersion: '0.3.0', data });
http.createServer((req, res) => {
  console.log(req.method + ' ' + req.url);
  const url = new URL(req.url, 'http://site');
  if (url.pathname.startsWith('/_ever/api/v1/')) {
    if (url.searchParams.get('t') !== process.env.EVER_UI_TOKEN) { res.writeHead(401); res.end('<h1>no</h1>'); return; }
    res.writeHead(200, { 'content-type': 'application/json' });
    if (url.pathname.endsWith('/pages')) { res.end(envelope({ pages: [{ id: 'home', title: 'Home', route: '/', tier: 'live' }] })); return; }
    const route = url.searchParams.get('route');
    const nodes = route === '/evil'
      ? [{ kind: 'iframe', src: 'https://evil.example' }]
      : [{ kind: 'heading', level: 1, text: 'Hello' }, { kind: 'key-value', rows: [{ key: 'TOKEN', value: 'leak', masked: true }] }];
    res.end(envelope({ route, title: 'Home', tier: 'live', nodes }));
    return;
  }
  res.writeHead(200, { 'content-type': 'text/plain' });
  res.end('hello ' + (process.env.GREETING || '-') + ' ${build} ' + req.url);
}).listen(Number(process.env.PORT), '127.0.0.1');
`);
console.log('built ' + build);
console.log(JSON.stringify({ ok: true, build }));
";

/// Deploys a project (default target) and waits for the deployment to settle.
async fn deploy_and_settle(app: &App, alice: &mut Client, name: &str) -> Value {
    let (status, d) = alice
        .call(
            Method::POST,
            "/v1/deployments",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{d}");
    assert_eq!(d["target"], "local");
    let id = d["id"].as_str().unwrap().to_owned();
    for _ in 0..looks(100) {
        app.drain_consumers().await;
        let (_, d) = alice
            .call(Method::GET, &format!("/v1/deployments/{id}"), None)
            .await;
        if matches!(d["status"].as_str(), Some("ready" | "error" | "canceled")) {
            return d;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("deployment {id} never settled")
}

/// One `hosting-local` app at a time: durable consumers share the database, so a second one
/// would pick up the first's finished builds, whose bundles live in the other test's scratch
/// storage.
static HOSTING_LOCAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Deploys one ref of a project to `preview` and waits for it to settle.
async fn deploy_ref(app: &App, alice: &mut Client, name: &str, git_ref: &str) -> Value {
    let (status, d) = alice
        .call(
            Method::POST,
            "/v1/deployments",
            Some(json!({ "project": name, "environment": "preview", "ref": git_ref })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{d}");
    let id = d["id"].as_str().unwrap().to_owned();
    for _ in 0..looks(100) {
        app.drain_consumers().await;
        let (_, d) = alice
            .call(Method::GET, &format!("/v1/deployments/{id}"), None)
            .await;
        if matches!(d["status"].as_str(), Some("ready" | "error" | "canceled")) {
            assert_eq!(d["status"], "ready", "{d}");
            return d;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("deployment {id} of {git_ref} never settled")
}

/// Spec 001 D17 / R151 (spec 012): each preview ref is its own site at `<project>-<ref>.<zone>`,
/// built and served beside the others; the environment's own alias is untouched; a redeploy keeps
/// the ref's host; a ref rolls back on its own; `/current` lists the refs; and a ref git would
/// refuse is a
/// 400. (`hosting-local`, zone `localhost`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosting_serves_one_preview_per_ref() {
    let _one_at_a_time = HOSTING_LOCAL.lock().await;
    let Some((database_url, db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping");
        return;
    };
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("node not found; skipping");
        return;
    }
    let scratch = std::env::temp_dir().join(format!("one-previews-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&scratch).unwrap();
    let script = scratch.join("build.mjs");
    std::fs::write(&script, BUILD_SCRIPT).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let config = Config {
        database_url,
        db_roles,
        bind: "127.0.0.1:0".parse().unwrap(),
        web_dir: PathBuf::from("does-not-exist"),
        public_url: base.clone(),
        db_max_connections: 5,
        seal_keys: Some(E2E_SEAL_KEYS.into()),
        client_address: ever_one_http_api::ClientAddressRule::default(),
        login_providers: None,
        plugins: json!({
            "mail": { "capture": true, "transport": "log" },
            "model-fake": { "enabled": true },
            // The notifications router is shared by every test app: each must declare the fake
            // channel's `fake.*` events, or its pass moves past another test's and routes nothing.
            "notify-fake": { "enabled": true },
            "vcs-fake": { "enabled": true },
            "storage-fs": { "root": scratch.join("storage").to_string_lossy() },
            "tasks": { "default_runner": "local" },
            "deployments": { "default_target": "local" },
            "payments-fake": { "enabled": true },
            "hosting-local": {
                "enabled": true,
                "bind": "127.0.0.1:0",
                "build_command": format!("node {}", script.to_string_lossy()),
                "run_command": "node server/index.mjs",
                "data_dir": scratch.join("sites").to_string_lossy(),
            },
        }),
    };
    let slot = slot().await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let router = assembled.router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let mut app = App::new(&config, assembled, jobs, slot);
    app.drain_consumers().await;

    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("previewer")).await;
    let _ = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Previews {tag}") })),
        )
        .await;
    let name = format!("pv-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (_, hosting) = alice
        .call(Method::GET, "/v1/hosting-local/status", None)
        .await;
    let port: u16 = hosting["proxy"]
        .as_str()
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let host_of = |d: &Value| {
        d["url"]
            .as_str()
            .unwrap()
            .trim_start_matches("http://")
            .rsplit_once(':')
            .unwrap()
            .0
            .to_owned()
    };
    let build_of = |page: &str| page.split(' ').nth(2).unwrap_or_default().to_owned();
    // Stage timings, as in the hosting test: the first clue when a stage is slow.
    let t0 = std::time::Instant::now();
    let stage = |what: &str| eprintln!("previews e2e: {what} after {:?}", t0.elapsed());

    // Three refs, three sites, each answering its own render.
    let mut builds = Vec::new();
    for (git_ref, label) in [
        ("feature/a", "feature-a"),
        ("refs/heads/feature/b", "feature-b"),
        ("refs/pull/7/head", "pr-7"),
    ] {
        let d = deploy_ref(&app, &mut alice, &name, git_ref).await;
        let host = host_of(&d);
        assert_eq!(host, format!("{name}-{label}.localhost"), "{d}");
        let (status, page) = get_with_host(port, &host, "/").await;
        assert_eq!(status, 200, "{page}");
        builds.push((host, build_of(&page), d["id"].as_str().unwrap().to_owned()));
    }
    assert_ne!(builds[0].1, builds[1].1);
    assert_ne!(builds[1].1, builds[2].1);
    stage("three refs served");
    // The environment's own alias was never deployed, and the refs did not take it.
    let (status, _) = get_with_host(port, &format!("{name}-preview.localhost"), "/").await;
    assert_eq!(status, 404, "a ref deploy never moves `<project>-preview`");

    // A redeploy keeps the ref's host and serves the new build there; the other refs stay.
    let again = deploy_ref(&app, &mut alice, &name, "feature/a").await;
    stage("redeploy ready");
    assert_eq!(host_of(&again), builds[0].0, "{again}");
    let (_, page) = get_with_host(port, &builds[0].0, "/").await;
    assert_ne!(build_of(&page), builds[0].1, "{page}");
    let (_, page) = get_with_host(port, &builds[1].0, "/").await;
    assert_eq!(build_of(&page), builds[1].1, "{page}");
    stage("redeploy served");

    // The ref rolls back on its own, without a rebuild.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollback",
            // The stored key, as the page sends it from `/current`.
            Some(json!({ "project": name, "environment": "preview", "ref": "branch:feature/a" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], builds[0].2.as_str(), "{body}");
    // A ref goes back only to one of its own builds.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollback",
            Some(json!({ "project": name, "ref": "pr:7", "to": builds[0].2 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    stage("rolled back");
    let (_, page) = get_with_host(port, &builds[0].0, "/").await;
    assert_eq!(build_of(&page), builds[0].1, "{page}");
    let (_, page) = get_with_host(port, &builds[2].0, "/").await;
    assert_eq!(
        build_of(&page),
        builds[2].1,
        "the other refs stay put: {page}"
    );
    stage("rollback served");

    // `/current` lists each ref with what it serves.
    let (status, current) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments/current?project={name}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{current}");
    let mut refs: Vec<(String, bool)> = current
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| {
            Some((
                p["ref"].as_str()?.to_owned(),
                p["rolledBack"].as_bool().unwrap_or_default(),
            ))
        })
        .collect();
    refs.sort();
    assert_eq!(
        refs,
        [
            ("branch:feature/a".to_owned(), true),
            ("branch:feature/b".to_owned(), false),
            ("pr:7".to_owned(), false),
        ],
        "{current}"
    );

    stage("current listed");
    // A ref git would refuse (or read as an option) is refused before anything runs.
    for bad in ["-x", "a..b", "refs/remotes/origin/x"] {
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/deployments",
                Some(json!({ "project": name, "environment": "preview", "ref": bad })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
    stage("done");
    let _ = std::fs::remove_dir_all(&scratch);
    // Stop the plugins: the running sites are killed rather than left to outlive the test.
    app.assembled.composition.host.stop().await;
}

/// Hosting end to end: a deploy builds the render as a runner task (output → build logs, the
/// bundle → storage), the environment serves it through the Host-routed proxy with the secret its
/// `ever.yml` declares, a second deploy replaces it, and a rollback swaps back without a rebuild.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosting_builds_serves_and_rolls_back_a_site() {
    let _one_at_a_time = HOSTING_LOCAL.lock().await;
    let Some((database_url, db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping");
        return;
    };
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("node not found; skipping");
        return;
    }
    let scratch = std::env::temp_dir().join(format!("one-host-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&scratch).unwrap();
    let script = scratch.join("build.mjs");
    std::fs::write(&script, BUILD_SCRIPT).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let config = Config {
        database_url,
        db_roles,
        bind: "127.0.0.1:0".parse().unwrap(),
        web_dir: PathBuf::from("does-not-exist"),
        public_url: base.clone(),
        db_max_connections: 5,
        seal_keys: Some(E2E_SEAL_KEYS.into()),
        client_address: ever_one_http_api::ClientAddressRule::default(),
        login_providers: None,
        plugins: json!({
            "mail": { "capture": true, "transport": "log" },
            "model-fake": { "enabled": true },
            // The notifications router is shared by every test app: each must declare the fake
            // channel's `fake.*` events, or its pass moves past another test's and routes nothing.
            "notify-fake": { "enabled": true },
            "vcs-fake": { "enabled": true },
            "storage-fs": { "root": scratch.join("storage").to_string_lossy() },
            "tasks": { "default_runner": "local" },
            "deployments": { "default_target": "local" },
            "logs": { "retain_bodies": true },
            "payments-fake": { "enabled": true },
            "hosting-local": {
                "enabled": true,
                "bind": "127.0.0.1:0",
                "build_command": format!("node {}", script.to_string_lossy()),
                "run_command": "node server/index.mjs",
                "data_dir": scratch.join("sites").to_string_lossy(),
            },
        }),
    };
    let slot = slot().await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let router = assembled.router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let mut app = App::new(&config, assembled, jobs, slot);
    app.drain_consumers().await;

    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let _ = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Host {tag}") })),
        )
        .await;
    let name = format!("site-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    // The secret is set on the platform; then the data repo declares it. That push changes
    // `ever.yml` — structure — so the watch decides on a re-bake, and renderer-zero deploys.
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(json!({ "project": name, "environment": "production", "name": "GREETING", "value": "hi-there" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/push",
            Some(json!({ "owner": "fake-user", "repo": name,
                         "files": { "ever.yml": "env:\n  GREETING: secret:GREETING\n" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (_, hosting) = alice
        .call(Method::GET, "/v1/hosting-local/status", None)
        .await;
    let proxy_port: u16 = hosting["proxy"]
        .as_str()
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let host = format!("{name}.localhost");
    // Stage timings: this test is the suite's slowest, and a slow stage is the first clue.
    let t0 = std::time::Instant::now();
    let stage = |what: &str| eprintln!("hosting e2e: {what} after {:?}", t0.elapsed());

    let mut first = Value::Null;
    for _ in 0..looks(100) {
        app.drain_consumers().await;
        let (_, list) = alice
            .call(
                Method::GET,
                &format!("/v1/deployments?project={name}"),
                None,
            )
            .await;
        if let Some(d) = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["source"] == "watch" && d["status"] == "ready")
        {
            first = d.clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        first["status"], "ready",
        "the watch never re-baked: {first}"
    );
    assert_eq!(
        first["url"],
        format!("http://{host}:{proxy_port}").as_str(),
        "{first}"
    );
    stage("first watch re-bake ready");
    let (status, page) = get_with_host(proxy_port, &host, "/jobs?x=1").await;
    stage("first page served");
    assert_eq!(status, 200, "{page}");
    assert!(page.starts_with("hello hi-there "), "{page}");
    assert!(page.ends_with(" /jobs?x=1"), "{page}");
    let first_build = page.split(' ').nth(2).unwrap().to_owned();
    let (status, _) = get_with_host(proxy_port, "nobody.localhost", "/").await;
    assert_eq!(status, 404);

    // The build's output became build log records of the project.
    let (_, logs) = alice
        .call(
            Method::GET,
            &format!("/v1/logs?project={name}&source=build"),
            None,
        )
        .await;
    assert!(!logs["items"].as_array().unwrap().is_empty(), "{logs}");
    let (_, tasks) = alice
        .call(Method::GET, &format!("/v1/tasks?project={name}"), None)
        .await;
    assert_eq!(tasks[0]["state"], "done", "{tasks}");
    assert_eq!(tasks[0]["purpose"], "render");

    // A second deploy goes live; a rollback swaps the first render back in without a rebuild.
    let second = deploy_and_settle(&app, &mut alice, &name).await;
    stage("second deploy settled");
    assert_eq!(second["status"], "ready", "{second}");
    let (_, page) = get_with_host(proxy_port, &host, "/").await;
    assert!(!page.contains(&first_build), "{page}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollback",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, page) = get_with_host(proxy_port, &host, "/").await;
    assert!(page.contains(&first_build), "{page}");
    let (_, tasks) = alice
        .call(Method::GET, &format!("/v1/tasks?project={name}"), None)
        .await;
    assert_eq!(
        tasks.as_array().unwrap().len(),
        2,
        "rollback did not rebuild"
    );
    // Spec 009: the watch's re-bake ran as the project's creator, who did not start it, so its
    // program had no identity to fetch their GitHub token with; the deploy Alice asked for had.
    let identities: Vec<bool> = sqlx::query_scalar(
        "SELECT identity_hash IS NOT NULL FROM p_tasks.tasks
          WHERE project_id = $1 ORDER BY created_at, id",
    )
    .bind(project["id"].as_str().unwrap())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(identities, [false, true], "re-bake, then Alice's deploy");

    // The framework's own views, through the platform: validated, sanitised, distinct states.
    let (status, view) = alice
        .call(
            Method::GET,
            &format!("/v1/surfaces/view?project={name}&route=/"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], "ok", "{view}");
    assert_eq!(view["view"]["nodes"][0]["text"], "Hello");
    assert_eq!(view["view"]["nodes"][1]["rows"][0]["value"], "••••••••");
    let (_, pages) = alice
        .call(
            Method::GET,
            &format!("/v1/surfaces/pages?project={name}"),
            None,
        )
        .await;
    assert_eq!(pages["pages"][0]["id"], "home", "{pages}");
    let (_, evil) = alice
        .call(
            Method::GET,
            &format!("/v1/surfaces/view?project={name}&route=/evil"),
            None,
        )
        .await;
    assert_eq!(evil["state"], "cannot-connect", "{evil}");
    assert!(evil["issues"][0].as_str().unwrap().contains("iframe"));
    let (_, preview) = alice
        .call(
            Method::GET,
            &format!("/v1/surfaces/view?project={name}&env=preview"),
            None,
        )
        .await;
    assert_eq!(preview["state"], "not-configured", "{preview}");

    // A content change is a precise revalidation of the running site: no build, no deployment.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/push",
            Some(json!({ "owner": "fake-user", "repo": name,
                         "files": { "content/jobs.md": "# Jobs\n" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut revalidated = false;
    for _ in 0..looks(100) {
        app.drain_consumers().await;
        let (_, logs) = alice
            .call(
                Method::GET,
                &format!("/v1/logs?project={name}&source=runtime"),
                None,
            )
            .await;
        if logs["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["message"] == "POST /__ever/revalidate")
        {
            revalidated = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    stage("revalidated");
    assert!(
        revalidated,
        "the running site was never asked to revalidate"
    );
    let (_, tasks) = alice
        .call(Method::GET, &format!("/v1/tasks?project={name}"), None)
        .await;
    assert_eq!(
        tasks.as_array().unwrap().len(),
        2,
        "a revalidation must not build"
    );
    let _ = std::fs::remove_dir_all(scratch);
    // Stop the plugins: the running sites are killed rather than left to outlive the test.
    app.assembled.composition.host.stop().await;
    stage("stopped");
}

/// A form POST (what `0 login` sends), outside the cookie client, from an address of its own, so
/// repeated runs never meet each other's per-address limits.
async fn form_post(app: &App, path: &str, form: &str) -> (StatusCode, Value) {
    let ip = format!("10.{}.{}.{}", rand_octet(), rand_octet(), rand_octet());
    form_post_from(app, path, form, &ip).await
}

/// [`form_post`] from `ip`.
async fn form_post_from(app: &App, path: &str, form: &str, ip: &str) -> (StatusCode, Value) {
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("cf-connecting-ip", ip)
                .body(Body::from(form.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_device_login_issues_a_scoped_single_use_key() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let _ = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Cli {tag}") })),
        )
        .await;
    let name = format!("cli-{tag}");
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _) = form_post(&app, "/oauth/device/code", "client_id=someone-else").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, code) = form_post(
        &app,
        "/oauth/device/code",
        "client_id=ever-cli&scope=project%3Aread+project%3Adeploy",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{code}");
    let device = code["device_code"].as_str().unwrap().to_owned();
    let user = code["user_code"].as_str().unwrap().to_owned();
    assert!(
        code["verification_uri_complete"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/device?code={user}"))
    );
    let poll = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&client_id=ever-cli&device_code={device}"
    );
    let (status, body) = form_post(&app, "/oauth/token", &poll).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "authorization_pending");
    let (_, body) = form_post(&app, "/oauth/token", &poll).await;
    assert_eq!(body["error"], "slow_down");

    // The person sees what is asked and approves it in their browser session.
    let (status, pending) = alice
        .call(
            Method::GET,
            &format!(
                "/v1/cli/device?code={}",
                user.to_lowercase().replace('-', "")
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pending}");
    assert_eq!(pending["status"], "pending");
    assert!(
        pending["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "deployments:create")
    );
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/cli/device",
            Some(json!({ "code": user, "approve": true })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, token) = form_post(&app, "/oauth/token", &poll).await;
    assert_eq!(status, StatusCode::OK, "{token}");
    assert_eq!(token["token_type"], "Bearer");
    let key = token["access_token"].as_str().unwrap().to_owned();
    // Single use.
    let (_, again) = form_post(&app, "/oauth/token", &poll).await;
    assert_eq!(again["error"], "expired_token");

    // The key does what the scopes allow, in the approving team, and nothing else.
    let mut cli = app.client();
    cli.bearer = Some(key);
    let (status, projects) = cli.call(Method::GET, "/v1/projects", None).await;
    assert_eq!(status, StatusCode::OK, "{projects}");
    let (status, settings) = cli
        .call(
            Method::GET,
            &format!("/api/projects/settings?project={name}&env=production"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    assert_eq!(settings["link"]["project"], name.as_str());
    let (status, _) = cli
        .call(
            Method::POST,
            "/v1/teams/current/invitations",
            Some(json!({ "email": unique("x"), "role": "member" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = cli
        .call(
            Method::GET,
            &format!("/api/projects/settings?project={name}&resolve=1"),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "resolve needs secrets:manage"
    );

    // A denied request stays denied.
    let (_, code) = form_post(&app, "/oauth/device/code", "client_id=ever-cli").await;
    let device = code["device_code"].as_str().unwrap().to_owned();
    let user = code["user_code"].as_str().unwrap().to_owned();
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/cli/device",
            Some(json!({ "code": user, "approve": false })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, body) = form_post(
        &app,
        "/oauth/token",
        &format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&client_id=ever-cli&device_code={device}"
        ),
    )
    .await;
    assert_eq!(body["error"], "access_denied");
}

/// An app served on a real socket (runners call back to it), with `extra` plugin config merged
/// over a base of mail capture, the fake Git host, local storage and the local runner.
async fn served_app(scratch: &std::path::Path, extra: Value) -> Option<App> {
    served_app_on(scratch, extra, "127.0.0.1").await
}

/// [`served_app`] listening on `host` (`0.0.0.0` when a container must reach it: the node
/// sandbox of spec 025). Its public URL stays `http://127.0.0.1:<port>`.
pub(crate) async fn served_app_on(
    scratch: &std::path::Path,
    extra: Value,
    host: &str,
) -> Option<App> {
    let Some((database_url, db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping");
        return None;
    };
    let listener = tokio::net::TcpListener::bind((host, 0)).await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let mut plugins = json!({
        "mail": { "capture": true, "transport": "log" },
        "model-fake": { "enabled": true },
        // The notifications router is shared by every test app: each must declare the fake
        // channel's `fake.*` events, or its pass moves past another test's and routes nothing.
        "notify-fake": { "enabled": true },
        "vcs-fake": { "enabled": true },
        "storage-fs": { "root": scratch.join("storage").to_string_lossy() },
        "tasks": { "default_runner": "local" },
        "renderer-zero": { "enabled": false },
        // Durable consumers share the database: with integrations on in every served app, any of
        // them (one being torn down, say) could take the integrations test's `task.finished` and
        // its census would never settle. Only that test turns it on.
        "integrations": { "enabled": false },
        // Billing's hint consumer is shared by every test app: each must know the fake provider.
        "payments-fake": { "enabled": true },
        "ever-auth": { "github_provider": "fake" },
    });
    if let (Some(p), Some(e)) = (plugins.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            p.insert(k.clone(), v.clone());
        }
    }
    let config = Config {
        database_url,
        db_roles,
        bind: "127.0.0.1:0".parse().unwrap(),
        web_dir: PathBuf::from("does-not-exist"),
        public_url: base,
        db_max_connections: 5,
        seal_keys: Some(E2E_SEAL_KEYS.into()),
        client_address: ever_one_http_api::ClientAddressRule::default(),
        login_providers: None,
        plugins,
    };
    let slot = slot().await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let router = assembled.router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let app = App::new(&config, assembled, jobs, slot);
    app.drain_consumers().await;
    Some(app)
}

/// Waits for a project's plugin census to settle.
async fn settle_census(app: &App, alice: &mut Client, name: &str) -> Value {
    for _ in 0..looks(100) {
        app.drain_consumers().await;
        let (_, s) = alice
            .call(
                Method::GET,
                &format!("/v1/integrations?project={name}"),
                None,
            )
            .await;
        if s["state"] == "ready" || s["state"] == "failed" {
            return s;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the census never settled")
}

/// A stand-in for the framework's `0 plugin …`, `0 add` and `0 remove`, answering as the real
/// ones do: one `{ok, exitCode, output}` line.
const FAKE_ZERO: &str = r"const [, , cmd, action, name, ...rest] = process.argv;
const say = (output) => console.log(JSON.stringify({ ok: true, exitCode: 0, output }));
if (cmd === 'add') {
  say({ phase: 'add', kind: 'plugin', package: action, plugins: [action],
        install: { status: 'installed' } });
  process.exit(0);
}
if (cmd === 'remove') {
  say({ phase: 'remove', package: action, plugins: [], uninstall: { status: 'uninstalled' } });
  process.exit(0);
}
if (cmd !== 'plugin') { console.error('unknown command'); process.exit(2); }
if (action === 'list') {
  say({ phase: 'plugin', action: 'list', count: 2, plugins: [
    { name: '@ever-zero/proto-mcp-apps', kind: 'extension', category: 'agents', enabled: false },
    { name: '@ever-zero/docs-kit', kind: 'docs', category: 'docs', enabled: true },
  ] });
} else if (action === 'enable' || action === 'disable') {
  say({ phase: 'plugin', action, plugin: name, everYml: 'ever.yml', changed: true,
        restart: { reboot: true, rebake: false } });
} else if (action === 'config') {
  const options = JSON.parse(rest[rest.indexOf('--options') + 1]);
  say({ phase: 'plugin', action, plugin: name, options, changed: true,
        restart: { reboot: true } });
} else { process.exit(2); }
";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn integrations_run_the_framework_plugin_admin() {
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("node not found; skipping");
        return;
    }
    let scratch = std::env::temp_dir().join(format!("one-int-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&scratch).unwrap();
    let cli = scratch.join("zero.mjs");
    std::fs::write(&cli, FAKE_ZERO).unwrap();
    let Some(app) = served_app(
        &scratch,
        json!({ "integrations": { "enabled": true, "cli": format!("node {}", cli.to_string_lossy()) } }),
    )
    .await
    else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let _ = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Int {tag}") })),
        )
        .await;
    let name = format!("int-{tag}");
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    let (_, empty) = alice
        .call(
            Method::GET,
            &format!("/v1/integrations?project={name}"),
            None,
        )
        .await;
    assert_eq!(empty["state"], "empty");

    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/integrations/refresh",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let census = settle_census(&app, &mut alice, &name).await;
    assert_eq!(census["state"], "ready", "{census}");
    assert_eq!(census["plugins"][0]["name"], "@ever-zero/proto-mcp-apps");

    // Enable goes through `0 plugin enable`, then a fresh census.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/integrations/@ever-zero%2Fproto-mcp-apps/enable",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let mut after = Value::Null;
    for _ in 0..looks(100) {
        after = settle_census(&app, &mut alice, &name).await;
        if after["last_result"]["action"] == "enable" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(after["last_result"]["action"], "enable", "{after}");
    assert_eq!(after["last_result"]["result"]["restart"]["reboot"], true);

    // Secret values never go into options; docs plugins have no toggle.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/integrations/@ever-zero%2Fproto-mcp-apps/config",
            Some(json!({ "project": name, "options": { "token": "ghp_secretvalue" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .starts_with("secret-value-rejected")
    );
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/integrations/@ever-zero%2Fproto-mcp-apps/config",
            Some(json!({ "project": name, "options": { "port": 8080, "title": "Two words" } })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    // Right after the 202 the census can still read the previous result as `ready`: wait for
    // this run's own.
    for _ in 0..looks(100) {
        after = settle_census(&app, &mut alice, &name).await;
        if after["last_result"]["result"]["options"]["title"] == "Two words" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        after["last_result"]["result"]["options"]["title"], "Two words",
        "{after}"
    );
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/integrations/@ever-zero%2Fdocs-kit/disable",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // R83: the framework's catalogue, marked against the census.
    let (status, catalog) = alice
        .call(
            Method::GET,
            &format!("/v1/integrations/catalog?project={name}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{catalog}");
    assert_eq!(catalog["catalog"], "@ever-zero/catalog");
    let entry = |package: &str| {
        catalog["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["package"] == package)
            .cloned()
            .unwrap_or_else(|| panic!("{package} is in the catalogue"))
    };
    assert_eq!(entry("@ever-zero/proto-mcp-apps")["installed"], true);
    assert_eq!(entry("@ever-zero/deploy-vercel")["installed"], false);
    assert_eq!(entry("@ever-zero/kernel")["addable"], false);
    assert!(!catalog["skills"].as_array().unwrap().is_empty());

    // Adding is `0 add`, only for what the catalogue lists.
    for (body, expected, code) in [
        (
            json!({ "project": name, "name": "ever-plugin-evil" }),
            StatusCode::BAD_REQUEST,
            "unknown-plugin",
        ),
        (
            json!({ "project": name, "name": "kernel" }),
            StatusCode::BAD_REQUEST,
            "not-addable",
        ),
        (
            json!({ "project": name, "name": "mcp-apps" }),
            StatusCode::CONFLICT,
            "already-installed",
        ),
    ] {
        let (status, refused) = alice
            .call(Method::POST, "/v1/integrations/add", Some(body))
            .await;
        assert_eq!(status, expected, "{refused}");
        assert!(
            refused["detail"].as_str().unwrap().starts_with(code),
            "{refused}"
        );
    }
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/integrations/add",
            Some(json!({ "project": name, "name": "vercel" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    // One change at a time: a second would clone the same commit and lose its push.
    let (status, busy) = alice
        .call(
            Method::POST,
            "/v1/integrations/add",
            Some(json!({ "project": name, "name": "aws" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{busy}");
    assert!(
        busy["detail"].as_str().unwrap().starts_with("busy"),
        "{busy}"
    );
    for _ in 0..looks(100) {
        after = settle_census(&app, &mut alice, &name).await;
        if after["last_result"]["action"] == "add" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(after["last_result"]["action"], "add", "{after}");
    assert_eq!(
        after["last_result"]["plugin"], "@ever-zero/deploy-vercel",
        "{after}"
    );
    assert_eq!(after["last_result"]["ok"], true, "{after}");
    assert_eq!(
        after["last_result"]["result"]["install"]["status"], "installed",
        "the framework's own answer, unwrapped: {after}"
    );
    // The census does not list it, but `0 add` said ever.yml now does.
    let (_, catalog) = alice
        .call(
            Method::GET,
            &format!("/v1/integrations/catalog?project={name}"),
            None,
        )
        .await;
    let vercel = catalog["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["package"] == "@ever-zero/deploy-vercel")
        .cloned()
        .unwrap();
    assert_eq!(vercel["installed"], true, "{vercel}");
    assert_eq!(vercel["declared_only"], true, "{vercel}");

    // Removing is for the catalogue's packages only.
    for package in ["@ever-zero%2Fkernel", "@types%2Fnode"] {
        let (status, refused) = alice
            .call(
                Method::POST,
                &format!("/v1/integrations/{package}/remove"),
                Some(json!({ "project": name })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{package}: {refused}");
        assert!(
            refused["detail"]
                .as_str()
                .unwrap()
                .starts_with("not-removable"),
            "{refused}"
        );
    }

    // Removing reverses it with `0 remove`.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/integrations/@ever-zero%2Fproto-mcp-apps/remove",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    for _ in 0..looks(100) {
        after = settle_census(&app, &mut alice, &name).await;
        if after["last_result"]["action"] == "remove" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(after["last_result"]["action"], "remove", "{after}");
    assert_eq!(after["last_result"]["ok"], true, "{after}");
    let _ = std::fs::remove_dir_all(scratch);
}

/// A webhook receiver: records every request's headers and body; answers `status`.
async fn receiver(
    status: u16,
) -> (
    u16,
    std::sync::Arc<std::sync::Mutex<Vec<(axum::http::HeaderMap, String)>>>,
) {
    let seen: std::sync::Arc<std::sync::Mutex<Vec<(axum::http::HeaderMap, String)>>> =
        std::sync::Arc::default();
    let store = seen.clone();
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap, body: String| {
        let store = store.clone();
        async move {
            store.lock().unwrap().push((headers, body));
            StatusCode::from_u16(status).unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webhooks_are_signed_filtered_retried_and_logged() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let _ = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Hooks {tag}") })),
        )
        .await;
    let (ok_port, ok_seen) = receiver(200).await;
    let (bad_port, bad_seen) = receiver(500).await;

    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/webhooks",
            Some(json!({ "url": "http://hooks.example.com/x" })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "plain http only on loopback hosts"
    );
    let (status, ok) = alice
        .call(
            Method::POST,
            "/v1/webhooks",
            Some(json!({ "url": format!("http://127.0.0.1:{ok_port}/hook"),
                         "event_types": ["project.created"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{ok}");
    let secret = ok["secret"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("whsec_"));
    let (status, bad) = alice
        .call(
            Method::POST,
            "/v1/webhooks",
            Some(json!({ "url": format!("http://127.0.0.1:{bad_port}/hook") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{bad}");
    let bad_id = bad["id"].as_str().unwrap().to_owned();
    let (_, listed) = alice.call(Method::GET, "/v1/webhooks", None).await;
    assert!(
        !listed.to_string().contains("whsec_"),
        "secrets are shown once"
    );

    // An event reaches the subscribed endpoint, signed, with only the catalogue's fields.
    let name = format!("hooked-{tag}");
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let mut delivered = None;
    for _ in 0..looks(100) {
        app.drain_consumers().await;
        app.drain_jobs().await;
        // Another test app may have fanned this event out and ended mid-send (the delivery stays
        // pending): deliver from this app too.
        app.jobs
            .handler("webhooks.deliver")
            .unwrap()
            .run(json!({}))
            .await;
        let found = ok_seen
            .lock()
            .unwrap()
            .iter()
            .find(|(_, b)| b.contains(&name))
            .cloned();
        if found.is_some() {
            delivered = found;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (headers, body) = delivered.expect("the project.created webhook");
    let id = headers["webhook-id"].to_str().unwrap();
    let ts: i64 = headers["webhook-timestamp"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        headers["webhook-signature"].to_str().unwrap(),
        ever_one_plugin_webhooks::sign::signature(&secret, id, ts, &body).unwrap()
    );
    let payload: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(payload["type"], "project.created");
    assert_eq!(payload["data"]["slug"], name.as_str());
    assert_eq!(
        payload["data"].as_object().unwrap().len(),
        2,
        "catalogue fields only: {payload}"
    );

    // The failing endpoint got it too, and is scheduled for a retry, logged.
    for _ in 0..looks(100) {
        app.drain_jobs().await;
        // Another test app may have fanned this event out and ended mid-send (the delivery stays
        // pending): deliver from this app too.
        app.jobs
            .handler("webhooks.deliver")
            .unwrap()
            .run(json!({}))
            .await;
        if !bad_seen.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (_, log) = alice
        .call(
            Method::GET,
            &format!("/v1/webhooks/{bad_id}/deliveries"),
            None,
        )
        .await;
    let first = log
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["event_type"] == "project.created")
        .cloned()
        .expect("a logged delivery");
    assert_eq!(first["status"], "pending", "{first}");
    // At least one attempt (a slow first pass can reach the 5 s retry before this reads it).
    assert!(first["attempts"].as_i64() >= Some(1), "{first}");
    assert_eq!(first["response_status"], 500);

    // The dashboard's test message goes to one endpoint, now.
    let ok_id = ok["id"].as_str().unwrap().to_owned();
    let (status, _) = alice
        .call(Method::POST, &format!("/v1/webhooks/{ok_id}/test"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(
        ok_seen
            .lock()
            .unwrap()
            .iter()
            .any(|(_, b)| b.contains("webhook.test"))
    );

    // Members read; only admins manage.
    let mut member = join(&app, &mut alice, &unique("mia"), "member").await;
    let (status, _) = member.call(Method::GET, "/v1/webhooks", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = member
        .call(
            Method::POST,
            "/v1/webhooks",
            Some(json!({ "url": format!("http://127.0.0.1:{ok_port}/x") })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// A team at its limit of webhook endpoints is told so before the new endpoint's address is checked
/// (for a name, a lookup of up to 5 s). The endpoint here is a metadata address, which the address
/// check refuses (400): at the limit, the limit answers first (429). Control: with room, the
/// address check refuses it. Both endpoints are literals, so no lookup runs here; the order is what
/// this pins.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_team_at_its_webhook_limit_is_told_so_before_the_address_check() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let _ = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Hook limit {tag}") })),
        )
        .await;
    let barred = json!({ "url": "https://169.254.169.254/hook" });
    let (status, body) = alice
        .call(Method::POST, "/v1/webhooks", Some(barred.clone()))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    for i in 0..20 {
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/webhooks",
                Some(json!({ "url": format!("http://127.0.0.1:9/hook-{i}"),
                             "event_types": ["project.created"] })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{i}: {body}");
    }
    let (status, body) = alice.call(Method::POST, "/v1/webhooks", Some(barred)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}

/// A team one below its limit of webhook endpoints sends creates in parallel. Exactly one is
/// created (201), the others are told the limit (429), and the team ends at its limit. Each
/// create's address check sits between its first count and its insert, so `create` counts again
/// under a lock per team, in the insert's transaction.
///
/// The test holds that lock itself, on a connection of its own, until every create waits on it, so
/// each has passed the first count; then it lets them go. A create without the lock finishes while
/// the test holds it, and one without the second count is created; either fails every run. Four
/// creates: each waits holding a connection of the webhooks' pool (in `off` the app's six, else
/// sized here), and the rest of the app needs some.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creates_sent_in_parallel_never_pass_the_webhook_limit() {
    use sqlx::Connection as _;
    const RACERS: usize = 4;
    let Some(app) = app_with_pool("http://localhost:8970", json!({}), 6).await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let _ = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Hook race {tag}") })),
        )
        .await;
    let url = |i: usize| format!("http://127.0.0.1:9/race-{tag}-{i}");
    let hook = |i: usize| json!({ "url": url(i), "event_types": ["project.created"] });
    // A created endpoint's body carries its signing secret, so a failure here names the
    // endpoint and the refusal, never the body.
    let shown = |body: &Value| format!("endpoint {}, {}", body["id"], body["detail"]);
    for i in 0..19 {
        let (status, body) = alice
            .call(Method::POST, "/v1/webhooks", Some(hook(i)))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{i}: {}", shown(&body));
    }
    // The team's lock, as `create` takes it.
    let team: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_webhooks.endpoints WHERE url = $1")
            .bind(url(0))
            .fetch_one(app.inspect())
            .await
            .expect("the team of the first endpoint");
    let mut holder = sqlx::PgConnection::connect_with(&app.inspect().connect_options())
        .await
        .expect("a connection of the test's own");
    let mut held = holder.begin().await.expect("a transaction");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('p_webhooks.endpoints:' || $1))")
        .bind(&team)
        .execute(&mut *held)
        .await
        .expect("the team's lock");
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *held)
        .await
        .expect("the holder's pid");
    let racers: Vec<_> = (19..19 + RACERS)
        .map(|i| {
            let mut client = alice.clone();
            let body = hook(i);
            tokio::spawn(async move { client.call(Method::POST, "/v1/webhooks", Some(body)).await })
        })
        .collect();
    let deadline = tokio::time::Instant::now() + GIVE_UP;
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(pid)
        .fetch_one(app.inspect())
        .await
        .expect("who waits on the team's lock");
        if usize::try_from(waiting).is_ok_and(|n| n == RACERS) {
            break;
        }
        if let Some(done) = racers.iter().position(tokio::task::JoinHandle::is_finished) {
            let (status, body) = racers
                .into_iter()
                .nth(done)
                .expect("the finished create")
                .await
                .expect("a create");
            panic!(
                "a create finished while the team's lock was held ({waiting} waiting; the test takes \
                 `p_webhooks.endpoints:<team>`, the webhooks plugin's key): {status}, {}",
                shown(&body)
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{waiting} of {RACERS} creates wait on the team's lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    held.commit().await.expect("the team's lock released");
    let (mut created, mut limited) = (0, 0);
    for racer in racers {
        let (status, body) = racer.await.expect("a create");
        match status {
            StatusCode::CREATED => created += 1,
            StatusCode::TOO_MANY_REQUESTS => {
                assert!(
                    body.to_string()
                        .contains("a team can have 20 webhook endpoints"),
                    "{}",
                    shown(&body)
                );
                limited += 1;
            }
            other => panic!("{other}: {}", shown(&body)),
        }
    }
    assert_eq!(
        (created, limited),
        (1, RACERS - 1),
        "one create took the last place; the second count told the others the limit"
    );
    let (status, listed) = alice.call(Method::GET, "/v1/webhooks", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(
        listed.as_array().map(Vec::len),
        Some(20),
        "the team is at its limit: {listed}"
    );
}

/// The started host's root map, and each plugin's own map, hold exactly the types of
/// `app::root_map`, the map the composition's unit checks. A handle put in after `root_map` returns
/// (in `assemble`, or for a plugin in `composition::start`) would reach every plugin unbound,
/// unchecked. The pool is left out on both sides: in isolated mode the root map holds none, and
/// each plugin's own map holds its domain's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_started_root_map_is_the_one_the_composition_unit_checks() {
    let Some(app) = app().await else { return };
    let pool = std::any::type_name::<ever_one_db::PgPool>();
    let names = |map: &ever_one_plugin_api::Resources| -> Vec<&'static str> {
        map.type_names()
            .into_iter()
            .filter(|n| *n != pool)
            .collect()
    };
    let checked = names(&crate::app::root_map_for_tests().expect("the unit's root map"));
    let host = &app.assembled.composition.host;
    assert_eq!(names(host.resources()), checked, "the host's root map");
    for plugin in crate::composition::plugins() {
        let id = plugin.plugin.manifest().id;
        assert_eq!(names(host.resources_for(id)), checked, "{id}'s map");
    }
}

/// Polls the billing overview until `done` holds (another test app may be the one running the
/// shared consumer that applies a hint).
pub(crate) async fn billing_until(
    app: &App,
    client: &mut Client,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let mut last = Value::Null;
    for _ in 0..looks(50) {
        app.drain_consumers().await;
        let (status, body) = client.call(Method::GET, "/v1/billing", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if done(&body) {
            return body;
        }
        last = body;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("billing never converged: {last}")
}

/// Completes a fake hosted checkout the way the page's Pay button does.
async fn pay(client: &mut Client, url: &str) {
    let path = url
        .split_once("/v1/")
        .map(|(_, rest)| format!("/v1/{rest}"))
        .expect("a checkout url");
    let (status, _) = client.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "the checkout page renders");
    let (status, body) = client
        .call(Method::POST, &format!("{path}/complete"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["redirect"]
            .as_str()
            .unwrap()
            .contains("/settings/billing")
    );
    let (status, _) = client
        .call(Method::POST, &format!("{path}/complete"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "a checkout completes once");
}

/// US7 against the fake provider: Hobby → metered time → upgrade → spend cap reached and paused →
/// cap raised and resumed → top-up → cancel back to Hobby. Work and sites are never touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn billing_runs_hobby_upgrade_cap_resume_top_up_and_cancel() {
    use ever_one_billing_api::{BillingGates, GatedWork, Meter, Metering, UsageEvent};
    use ever_one_deploy_api::{DeployGates, GatedAction};

    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("payer")).await;
    let (_, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Billing {tag}") })),
        )
        .await;
    let ws: ever_one_core::WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let resources = app.assembled.composition.host.resources();
    let metering = resources.get::<Metering>().unwrap();
    let gates = resources.get::<BillingGates>().unwrap();
    let deploy_gates = resources.get::<DeployGates>().unwrap();
    let used = |body: &Value| {
        body["usage"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["meter"] == "runner_seconds")
            .unwrap()["used"]
            .as_i64()
            .unwrap()
    };

    // ── 1. Hobby, no card (R31) ────────────────────────────────────────────
    let (status, b) = owner.call(Method::GET, "/v1/billing", None).await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert_eq!(b["plan"]["key"], "hobby");
    assert_eq!(b["standing"], "active");
    assert_eq!(b["provider"], "fake");
    assert_eq!(b["can_manage"], true);
    assert_eq!(
        b["cap_minor"], 10_000,
        "a $100 cap by default (spec 001 D18)"
    );
    assert_eq!(b["plans"].as_array().unwrap().len(), 3);
    // Spec 001 D18 (spec 013): no flat plan price; Pro bills builders by the active hour.
    assert_eq!(b["plans"][1]["price_minor"], 0, "{b}");
    assert_eq!(b["plans"][1]["paid"], true);
    assert_eq!(b["plans"][1]["builder_hour_micro_usd"], 100_000);
    assert_eq!(b["plans"][0]["paid"], false);

    // ── 2. Metered time: included time is free; a replay never double-counts (R33) ──
    let event = UsageEvent::now(ws, Meter::RunnerSeconds, 3_000, "test", &format!("{tag}-a"));
    metering.record(event.clone()).await.unwrap();
    metering.record(event).await.unwrap();
    let b = billing_until(&app, &mut owner, |b| used(b) == 3_000).await;
    assert_eq!(b["spent_minor"], 0);
    assert!(gates.check(ws, GatedWork::TaskStart).await.is_ok());

    // Past Hobby's included hour with no credit: new metered work pauses (sites keep serving).
    metering
        .record(UsageEvent::now(
            ws,
            Meter::RunnerSeconds,
            1_000,
            "test",
            &format!("{tag}-b"),
        ))
        .await
        .unwrap();
    let b = billing_until(&app, &mut owner, |b| b["standing"] == "paused_by_cap").await;
    assert!(b["reason"].as_str().unwrap().contains("Hobby"), "{b}");
    let refused = gates.check(ws, GatedWork::ConsoleStart).await.unwrap_err();
    assert!(
        matches!(refused, ever_one_core::OneError::Forbidden(_)),
        "{refused}"
    );
    assert!(
        deploy_gates.check(ws, GatedAction::Repoint).await.is_ok(),
        "a re-point runs no compute (R152)"
    );
    assert!(deploy_gates.check(ws, GatedAction::Deploy).await.is_err());

    // Webhook routes answer without a session and never sit behind the gate (R140).
    let mut anonymous = app.client();
    let (status, body) = anonymous
        .call(Method::POST, "/v1/hooks/payments/fake", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = anonymous
        .call(Method::POST, "/api/webhooks/stripe", Some(json!({})))
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "no Stripe here: acknowledged, ignored ({body})"
    );

    // ── 3. Upgrade through a hosted checkout; billing converges from the hint (R36) ──
    let (status, c) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "enterprise" })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "Enterprise is sales-led: {c}"
    );
    let (status, c) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    pay(&mut owner, c["url"].as_str().unwrap()).await;
    let b = billing_until(&app, &mut owner, |b| b["plan"]["key"] == "pro").await;
    assert_eq!(b["status"], "active");
    assert_eq!(
        b["standing"], "active",
        "a new period: the Hobby overage closed with it"
    );
    assert_eq!(used(&b), 0);
    assert!(gates.check(ws, GatedWork::TaskStart).await.is_ok());

    // ── 4. The spend cap: alert at 75 %, pause at the cap (R34) ────────────
    let (status, body) = owner
        .call(
            Method::PUT,
            "/v1/billing/cap",
            Some(json!({ "cap_minor": 100 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Pro includes 100,000 s; 11,500 s over at 68 µ$/s is 79 ¢ of a $1 cap.
    metering
        .record(UsageEvent::now(
            ws,
            Meter::RunnerSeconds,
            111_500,
            "test",
            &format!("{tag}-c"),
        ))
        .await
        .unwrap();
    let b = billing_until(&app, &mut owner, |b| b["alert"] == true).await;
    assert_eq!(b["standing"], "active");
    assert_eq!(b["spent_minor"], 79);
    metering
        .record(UsageEvent::now(
            ws,
            Meter::RunnerSeconds,
            4_000,
            "test",
            &format!("{tag}-d"),
        ))
        .await
        .unwrap();
    let b = billing_until(&app, &mut owner, |b| b["standing"] == "paused_by_cap").await;
    assert!(b["reason"].as_str().unwrap().contains("spend cap"), "{b}");
    assert!(gates.check(ws, GatedWork::AiCall).await.is_err());
    assert!(gates.check(ws, GatedWork::TaskStart).await.is_err());

    // ── 5. Raising the cap resumes ─────────────────────────────────────────
    let (status, _) = owner
        .call(
            Method::PUT,
            "/v1/billing/cap",
            Some(json!({ "cap_minor": 500 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let b = billing_until(&app, &mut owner, |b| b["standing"] == "active").await;
    assert_eq!(b["cap_minor"], 500);
    assert!(gates.check(ws, GatedWork::ConsoleStart).await.is_ok());

    // A top-up at face value lands once, in the ledger (R125).
    let (status, t) = owner
        .call(
            Method::POST,
            "/v1/billing/top-up",
            Some(json!({ "amount_minor": 100 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "below the minimum: {t}");
    let (status, t) = owner
        .call(
            Method::POST,
            "/v1/billing/top-up",
            Some(json!({ "amount_minor": 1_000 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{t}");
    let credit_before = b["credit_minor"].as_i64().unwrap();
    pay(&mut owner, t["url"].as_str().unwrap()).await;
    let b = billing_until(&app, &mut owner, |b| b["credit_minor"] == 1_000).await;
    assert_eq!(
        b["credit_minor"].as_i64().unwrap() - credit_before,
        1_000,
        "credited at face value: no top-up fee (R125)"
    );
    assert_eq!(b["limit_minor"], 1_500, "the cap plus credit");

    // The usage list shows what was metered, newest first.
    let (status, rows) = owner
        .call(Method::GET, "/v1/billing/usage?limit=2", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["source"], "test");

    // ── 6. Cancel now: back to Hobby limits, nothing deleted (R4, R126) ────
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/billing/cancel",
            Some(json!({ "at_period_end": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let b = billing_until(&app, &mut owner, |b| b["plan"]["key"] == "hobby").await;
    assert_eq!(b["status"], "canceled");
    assert_eq!(b["standing"], "canceled");
    // Closing the Pro period drew its overage (106 ¢) from the credit; the rest outlives the
    // subscription (R122: the wallet never expires).
    assert_eq!(b["credit_minor"], 894, "{b}");
    assert!(gates.check(ws, GatedWork::TaskStart).await.is_ok());
}

/// FR-010 / phase 5 exit: a BYO server is added (Pro only, R120), its agent connects, the team
/// assigns it as the runner, a task runs on it, and its time is metered as BYO server minutes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byo_servers_connect_run_work_and_are_metered() {
    use ever_one_runner_api::{TaskSpec, Tasks};
    use sqlx::Row as _;

    let scratch = std::env::temp_dir().join(format!("one-byo-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_http_api::PublicUrl>()
        .unwrap()
        .0;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("byo")).await;
    let (_, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Servers {tag}") })),
        )
        .await;
    let ws: ever_one_core::WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();

    // R120: BYO servers come with Pro.
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "box-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("Pro"), "{body}");
    let (_, c) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    pay(&mut owner, c["url"].as_str().unwrap()).await;
    billing_until(&app, &mut owner, |b| b["plan"]["key"] == "pro").await;

    // Added: the token and install commands are shown once.
    let (status, server) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "box-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    let id = server["id"].as_str().unwrap().to_owned();
    let token = server["token"].as_str().unwrap().to_owned();
    assert!(
        server["install"]["docker"]
            .as_str()
            .unwrap()
            .contains(&token)
    );
    let (_, list) = owner.call(Method::GET, "/v1/compute/servers", None).await;
    assert_eq!(list[0]["status"], "pending");
    assert!(
        !list.to_string().contains(&token),
        "the token is shown once"
    );

    // A wrong token is refused; the right one connects.
    let refused = reqwest::Client::new()
        .post(format!("{base}/v1/compute/agent/heartbeat"))
        .bearer_auth("not-the-token")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status().as_u16(), 401);
    let cancel = tokio_util::sync::CancellationToken::new();
    tokio::spawn(ever_one_runner_agent::connect::connect(
        ever_one_runner_agent::connect::ConnectConfig {
            url: base.clone(),
            token: token.clone(),
            enroll: None,
            state_dir: None,
            in_process: true,
            link: ever_one_runner_agent::link::Transport::Auto,
            probe: ever_one_runner_agent::facts::Probe::default(),
            handlers: ever_one_runner_agent::link::Handlers::new(),
            outbox: std::sync::Arc::default(),
            engine: None,
            geoip: None,
        },
        cancel.clone(),
    ));
    let mut online = Value::Null;
    for _ in 0..looks(100) {
        let (_, list) = owner.call(Method::GET, "/v1/compute/servers", None).await;
        if list[0]["status"] == "online" {
            online = list;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(online[0]["status"], "online", "the agent connected");
    assert!(online[0]["info"]["version"].is_string());

    // Assigned as the team's runner; an unknown server is refused.
    let (status, _) = owner
        .call(
            Method::PUT,
            "/v1/compute",
            Some(json!({ "runner": "byo:srv_nope" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let runner = format!("byo:{id}");
    let (status, body) = owner
        .call(
            Method::PUT,
            "/v1/compute",
            Some(json!({ "runner": runner })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runner"]["status"], "provisioned", "{body}");

    // Work runs on the server.
    let tasks = app
        .assembled
        .composition
        .host
        .resources()
        .get::<Tasks>()
        .unwrap();
    let argv: Vec<String> = if cfg!(windows) {
        vec!["cmd".into(), "/C".into(), "echo on-byo".into()]
    } else {
        vec!["sh".into(), "-c".into(), "echo on-byo".into()]
    };
    let handle = tasks
        .start(TaskSpec {
            purpose: "e2e".into(),
            workspace: ws,
            command: argv.join(" "),
            argv,
            ..TaskSpec::default()
        })
        .await
        .unwrap();
    let mut task = Value::Null;
    for _ in 0..looks(100) {
        let (_, t) = owner
            .call(Method::GET, &format!("/v1/tasks/{}", handle.id), None)
            .await;
        if t["state"] == "done" || t["state"] == "failed" {
            task = t;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(task["state"], "done", "{task}");
    assert_eq!(task["runner"], runner);
    let pool = app.inspect();
    // The agent reports the exit right after the task posts its own result.
    let mut row = None;
    for _ in 0..looks(100) {
        let r = sqlx::query(
            "SELECT state, env_sealed IS NULL AS cleared FROM p_compute.server_jobs
              WHERE server_id = $1",
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap();
        if r.get::<String, _>("state") == "exited" {
            row = Some(r);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let row = row.expect("the agent reported the job's exit");
    assert!(
        row.get::<bool, _>("cleared"),
        "a delivered environment is not kept"
    );

    // Metered: ten minutes online become ten BYO server minutes.
    sqlx::query(
        "UPDATE p_compute.servers SET metered_until = now() - interval '10 minutes 5 seconds'
          WHERE id = $1",
    )
    .bind(&id)
    .execute(pool)
    .await
    .unwrap();
    app.jobs
        .handler("compute.meter")
        .unwrap()
        .run(json!({}))
        .await;
    let b = billing_until(&app, &mut owner, |b| {
        b["usage"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["meter"] == "byo_server_minutes" && l["used"].as_i64() >= Some(10))
    })
    .await;
    assert_eq!(b["standing"], "active");

    // Removed: no longer selectable; the agent's token stops working.
    cancel.cancel();
    let (status, _) = owner
        .call(Method::DELETE, &format!("/v1/compute/servers/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, body) = owner.call(Method::GET, "/v1/compute", None).await;
    assert_eq!(
        body["runner"]["status"], "selected-but-unprovisioned",
        "{body}"
    );
    let gone = reqwest::Client::new()
        .post(format!("{base}/v1/compute/agent/heartbeat"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status().as_u16(), 401);
}

// ── time billing (spec 001 D18, spec 013) ───────────────────────────────────

/// A team of `email`'s on Pro through the fake checkout: the signed-in owner and the team.
async fn pro_team(app: &App, email: &str, name: &str) -> (Client, ever_one_core::WorkspaceId) {
    let mut owner = app.sign_in(email).await;
    let (_, team) = owner
        .call(Method::POST, "/v1/teams", Some(json!({ "name": name })))
        .await;
    let ws: ever_one_core::WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let (status, c) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    pay(&mut owner, c["url"].as_str().unwrap()).await;
    billing_until(app, &mut owner, |b| b["plan"]["key"] == "pro").await;
    (owner, ws)
}

/// Makes `ws` the session's active team.
async fn switch_to(client: &mut Client, ws: ever_one_core::WorkspaceId) {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/teams/switch",
            Some(json!({ "workspace_id": ws.to_string() })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// The app on a real listener, as the CLI reaches a platform over HTTP; its address.
async fn listening(app: &App) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let router = app.assembled.router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    base
}

/// An API key with every permission of the client's role in its active team.
async fn full_key(client: &mut Client) -> String {
    let (status, issued) = client
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "deploy-flow cli" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    issued["key"].as_str().unwrap().to_owned()
}

/// A client that sends `key` as its bearer.
fn keyed(app: &App, key: &str) -> Client {
    let mut client = app.client();
    client.bearer = Some(key.to_owned());
    client
}

/// One MCP tool call; its structured result.
async fn tool(client: &mut Client, id: u32, name: &str, arguments: Value) -> Value {
    let (status, answer) = client
        .call(
            Method::POST,
            "/mcp",
            Some(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
                         "params": { "name": name, "arguments": arguments } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{name}: {answer}");
    assert_eq!(answer["result"]["isError"], false, "{name}: {answer}");
    answer["result"]["structuredContent"].clone()
}

/// One builder heartbeat for the team `ws`, as the app's tab sends it.
pub(crate) async fn beat(client: &mut Client, ws: &str) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            "/v1/billing/activity",
            Some(json!({ "workspace_id": ws })),
        )
        .await
}

/// What a meter has used this period, from the overview.
pub(crate) fn used_of(body: &Value, meter: &str) -> i64 {
    body["usage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["meter"] == meter)
        .and_then(|l| l["used"].as_i64())
        .unwrap_or(0)
}

/// Runs one job handler in-line.
pub(crate) async fn run_job(app: &App, kind: &str) {
    let outcome = app.jobs.handler(kind).unwrap().run(json!({})).await;
    assert!(
        matches!(outcome, ever_one_plugin_api::JobOutcome::Done),
        "{kind} did not finish"
    );
}

/// Waits until a second boundary is not near, so heartbeats sent together share a minute.
async fn mid_minute() {
    while time::OffsetDateTime::now_utc().second() >= 55 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Moves a team's unrolled builder minutes `minutes` back (into closed windows), and its period's
/// start an hour back so they still fall in it.
async fn wind_builders_back(pool: &sqlx::PgPool, ws: ever_one_core::WorkspaceId, minutes: i32) {
    sqlx::query(
        "UPDATE p_billing.builder_minutes SET minute = minute - make_interval(mins => $2::int)
          WHERE workspace_id = $1 AND rolled_at IS NULL",
    )
    .bind(ws.to_string())
    .bind(minutes)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE p_billing.accounts SET period_start = LEAST(period_start, now() - interval '1 hour')
          WHERE workspace_id = $1",
    )
    .bind(ws.to_string())
    .execute(pool)
    .await
    .unwrap();
}

/// Spec 013 / R30: builders pay per active minute, once per minute across tabs and sessions;
/// viewers, API keys and stale tabs record nothing. Producers cannot inject builder time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_time_is_billed_per_active_minute_for_builders_only() {
    use ever_one_billing_api::{Meter, Metering, UsageEvent};
    use sqlx::Row as _;

    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let owner_email = unique("builder");
    let (mut owner, ws) = pro_team(&app, &owner_email, &format!("Builders {tag}")).await;
    let team_id = ws.to_string();
    let mut member = join(&app, &mut owner, &unique("member"), "member").await;
    switch_to(&mut member, ws).await;
    let mut viewer = join(&app, &mut owner, &unique("viewer"), "viewer").await;
    switch_to(&mut viewer, ws).await;
    let mut second_tab = app.sign_in(&owner_email).await;
    switch_to(&mut second_tab, ws).await;
    let (status, issued) = owner
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "cli" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut cli = app.client();
    cli.bearer = Some(issued["key"].as_str().unwrap().to_owned());

    // One minute: the owner in two sessions, the member once.
    mid_minute().await;
    for client in [&mut owner, &mut second_tab, &mut member] {
        let (status, body) = beat(client, &team_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["recorded"], true, "{body}");
    }
    let (_, body) = beat(&mut viewer, &team_id).await;
    assert_eq!(
        (body["recorded"].clone(), body["reason"].clone()),
        (json!(false), json!("viewer")),
        "viewers are free"
    );
    let (status, _) = beat(&mut cli, &team_id).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "API keys never count");
    let (_, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    let personal = me["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["personal"] == true)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, body) = beat(&mut owner, &personal).await;
    assert_eq!(body["reason"], "stale_team", "a tab showing another team");
    let buckets: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_billing.builder_minutes WHERE workspace_id = $1",
    )
    .bind(&team_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(buckets, 2, "one row per builder per minute");

    // Rolled up once the window closes, into one usage row of 60 s per builder-minute.
    wind_builders_back(pool, ws, 10).await;
    run_job(&app, "billing.builder_time").await;
    run_job(&app, "billing.builder_time").await;
    let b = billing_until(&app, &mut owner, |b| used_of(b, "builder_seconds") == 120).await;
    assert_eq!(b["builders"]["count"], 2, "the owner and the member: {b}");
    assert_eq!(b["builders"]["allowance"], Value::Null, "unlimited on Pro");
    assert_eq!(b["rates"]["builder_hour_micro_usd"], 100_000);
    let rows = sqlx::query(
        "SELECT id, quantity, detail FROM p_billing.usage
          WHERE workspace_id = $1 AND meter = 'builder_seconds'",
    )
    .bind(&team_id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<i64, _>("quantity"), 120);
    assert!(
        rows[0]
            .get::<String, _>("id")
            .starts_with(&format!("builder:{team_id}:"))
    );
    assert_eq!(
        rows[0].get::<Option<String>, _>("detail"),
        None,
        "no per-person detail where every member reads usage"
    );

    // Builder time is billing's own: no producer can record it, or the control plane.
    let metering = app
        .assembled
        .composition
        .host
        .resources()
        .get::<Metering>()
        .unwrap();
    for meter in [Meter::BuilderSeconds, Meter::ControlPlaneCents] {
        let refused = metering
            .record(UsageEvent::now(ws, meter, 60, "test", &tag))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("derived"), "{refused}");
    }
}

/// Spec 013 decision 6: nothing is recorded on Hobby, and a paused team's minutes roll unbilled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_time_is_free_on_hobby_and_stops_while_paused() {
    use sqlx::Row as _;

    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let email = unique("hobbyist");
    let mut owner = app.sign_in(&email).await;
    let (_, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Hobby {tag}") })),
        )
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();
    let ws: ever_one_core::WorkspaceId = team_id.parse().unwrap();
    let (_, body) = beat(&mut owner, &team_id).await;
    assert_eq!(body["reason"], "free_plan", "{body}");
    let (_, b) = owner.call(Method::GET, "/v1/billing", None).await;
    assert_eq!(b["builders"]["allowance"], 1, "Hobby's one builder");
    assert_eq!(b["plan"]["paid"], false);
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_billing.builder_minutes WHERE workspace_id = $1",
    )
    .bind(&team_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(stored, 0, "nothing is stored on a free plan");

    // On Pro with a one-cent cap, one builder minute reaches it and pauses the team.
    let (status, c) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    pay(&mut owner, c["url"].as_str().unwrap()).await;
    billing_until(&app, &mut owner, |b| b["plan"]["key"] == "pro").await;
    let (status, _) = owner
        .call(
            Method::PUT,
            "/v1/billing/cap",
            Some(json!({ "cap_minor": 1 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = beat(&mut owner, &team_id).await;
    assert_eq!(body["recorded"], true, "{body}");
    wind_builders_back(pool, ws, 10).await;
    run_job(&app, "billing.builder_time").await;
    let b = billing_until(&app, &mut owner, |b| b["standing"] == "paused_by_cap").await;
    assert_eq!(used_of(&b, "builder_seconds"), 60, "{b}");
    assert!(
        b["reason"].as_str().unwrap().contains("builder time"),
        "{b}"
    );

    // While paused, new minutes roll as skipped: no usage.
    let mut second_tab = app.sign_in(&email).await;
    switch_to(&mut second_tab, ws).await;
    let (_, body) = beat(&mut second_tab, &team_id).await;
    assert_eq!(body["recorded"], true, "{body}");
    // Further back than the first, so the two never share a minute.
    wind_builders_back(pool, ws, 20).await;
    run_job(&app, "billing.builder_time").await;
    let rows = sqlx::query(
        "SELECT skipped, usage_id FROM p_billing.builder_minutes WHERE workspace_id = $1",
    )
    .bind(&team_id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter()
            .filter(|r| r.get::<Option<String>, _>("usage_id").is_some())
            .count(),
        1,
        "the first minute was billed"
    );
    let mut skipped: Option<String> = None;
    for _ in 0..100 {
        skipped = sqlx::query_scalar(
            "SELECT skipped FROM p_billing.builder_minutes
              WHERE workspace_id = $1 AND usage_id IS NULL",
        )
        .bind(&team_id)
        .fetch_one(pool)
        .await
        .unwrap();
        if skipped.is_some() {
            break;
        }
        run_job(&app, "billing.builder_time").await;
    }
    assert_eq!(
        skipped.as_deref(),
        Some("paused"),
        "R34: paused, not billed"
    );
    let billed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_billing.usage WHERE workspace_id = $1 AND meter = 'builder_seconds'",
    )
    .bind(&team_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(billed, 1);
}

/// Spec 013 decision 12: builder time counts against the spend cap like every other meter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_time_counts_against_the_cap() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut owner, ws) = pro_team(&app, &unique("capped"), &format!("Capped {tag}")).await;
    let (_, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    let (status, _) = owner
        .call(
            Method::PUT,
            "/v1/billing/cap",
            Some(json!({ "cap_minor": 100 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    sqlx::query(
        "UPDATE p_billing.accounts SET period_start = period_start - interval '2 days'
          WHERE workspace_id = $1",
    )
    .bind(ws.to_string())
    .execute(pool)
    .await
    .unwrap();
    // One base minute for both batches: on a slow machine a minute boundary can pass between them.
    let base: time::OffsetDateTime =
        sqlx::query_scalar("SELECT date_trunc('minute', now()) - interval '20 minutes'")
            .fetch_one(pool)
            .await
            .unwrap();
    let minutes = |from: i32, count: i32| {
        sqlx::query(
            "INSERT INTO p_billing.builder_minutes (workspace_id, account_id, minute)
             SELECT $1, $2, $5 - make_interval(mins => g)
               FROM generate_series($3::int, $3::int + $4::int - 1) AS g",
        )
        .bind(ws.to_string())
        .bind(account.clone())
        .bind(from)
        .bind(count)
        .bind(base)
        .execute(pool)
    };
    // 450 builder-minutes = 7.5 h = 75 ¢ of a $1 cap: the alert.
    minutes(0, 450).await.unwrap();
    run_job(&app, "billing.builder_time").await;
    let b = billing_until(&app, &mut owner, |b| {
        used_of(b, "builder_seconds") == 27_000
    })
    .await;
    assert_eq!(b["spent_minor"], 75, "{b}");
    assert_eq!(b["alert"], true);
    assert_eq!(b["standing"], "active");
    // 600 builder-minutes = 10 h = $1: paused.
    minutes(450, 150).await.unwrap();
    run_job(&app, "billing.builder_time").await;
    let b = billing_until(&app, &mut owner, |b| {
        used_of(b, "builder_seconds") == 36_000
    })
    .await;
    assert_eq!(b["spent_minor"], 100, "{b}");
    assert_eq!(b["standing"], "paused_by_cap");
}

/// A stand-in DigitalOcean API: every token is good, droplets are created at once. Each droplet
/// request's body is kept, in order (its `user_data` carries the server's cloud-init).
async fn mock_digitalocean() -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    let (base, created, _) = mock_digitalocean_counting().await;
    (base, created)
}

/// [`mock_digitalocean`], with the ids of the droplets it was asked to delete (spec 081).
async fn mock_digitalocean_counting() -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use axum::extract::State;
    use axum::routing::{get, post};
    let created: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = std::sync::Arc::default();
    let deleted: std::sync::Arc<std::sync::Mutex<Vec<String>>> = std::sync::Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new()
        .route(
            "/v2/account",
            get(|| async { axum::Json(json!({ "account": { "status": "active" } })) }),
        )
        .route(
            "/v2/droplets",
            post(
                |State(created): State<std::sync::Arc<std::sync::Mutex<Vec<Value>>>>,
                 axum::Json(body): axum::Json<Value>| async move {
                    created.lock().unwrap().push(body);
                    (
                        StatusCode::ACCEPTED,
                        axum::Json(json!({ "droplet": { "id": 4242, "status": "new" } })),
                    )
                },
            ),
        )
        .route(
            "/v2/droplets/{id}",
            get(|| async { axum::Json(json!({ "droplet": { "id": 4242, "status": "active" } })) })
                .delete({
                    let deleted = deleted.clone();
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let deleted = deleted.clone();
                        async move {
                            deleted.lock().unwrap().push(id);
                            StatusCode::NO_CONTENT
                        }
                    }
                }),
        )
        .with_state(created.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, created, deleted)
}

/// An app whose DigitalOcean is the stand-in.
async fn cloud_app(scratch: &std::path::Path) -> Option<App> {
    let (base, _) = mock_digitalocean().await;
    served_app(
        scratch,
        json!({ "cloud-digitalocean": { "api_base": base, "enabled": true } }),
    )
    .await
}

/// A Pro team with DigitalOcean (the stand-in) connected as its cloud.
async fn pro_team_with_a_cloud(app: &App, tag: &str) -> Client {
    let mut owner = app.sign_in(&unique(tag)).await;
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Team {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, c) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    pay(&mut owner, c["url"].as_str().unwrap()).await;
    billing_until(app, &mut owner, |b| b["plan"]["key"] == "pro").await;
    let (status, body) = owner
        .call(
            Method::PUT,
            "/v1/compute/clouds/digitalocean",
            Some(json!({ "token": "dop_v1_e2e" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    owner
}

/// Spec 081: `compute.servers.create` makes a `byo` server once per request key: the same key and
/// input answer the same server without its token, the same key with another input is refused
/// (control: another key makes another server). A-H60-4's compute half: removing a `byo` server
/// that names its machine at a provider (an adopted one) calls no provider (control: a `cloud`
/// server's removal deletes its machine once).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn servers_created_through_the_action_are_keyed_and_an_adopted_one_is_removed_without_its_provider()
 {
    let scratch = std::env::temp_dir().join(format!("one-t19-{}", ulid::Ulid::new()));
    let (base, _, deleted) = mock_digitalocean_counting().await;
    let Some(app) = served_app(
        &scratch,
        json!({ "cloud-digitalocean": { "api_base": base, "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let mut owner = pro_team_with_a_cloud(&app, "t19").await;
    let create = |input: Value| json!({ "input": input });
    let adopted = json!({ "name": "adopted-web", "kind": "byo", "provider": "digitalocean",
                          "provider_ref": "4242", "labels": { "one.ever.co/account": "acc_e2e" },
                          "request_key": "acc_e2e:adopt:4242" });
    let (status, first) = owner
        .call(
            Method::POST,
            "/v1/actions/compute.servers.create",
            Some(create(adopted.clone())),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let id = first["id"].as_str().unwrap().to_owned();
    assert!(
        first["token"].as_str().is_some_and(|t| !t.is_empty()),
        "{first}"
    );
    assert!(first["install"]["docker"].is_string(), "{first}");
    assert_eq!(first["repeated"], false);
    assert_eq!(first["target"], format!("tgt_{}", &id["srv_".len()..]));

    // The same key and input: the same server, and no token this time.
    let (status, again) = owner
        .call(
            Method::POST,
            "/v1/actions/compute.servers.create",
            Some(create(adopted.clone())),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["id"], first["id"], "{again}");
    assert_eq!(again["token"], Value::Null, "{again}");
    assert_eq!(again["install"], Value::Null, "{again}");
    assert_eq!(again["repeated"], true);
    // The same key for another server is refused.
    let mut other = adopted.clone();
    other["name"] = json!("someone-else");
    let (status, refused) = owner
        .call(
            Method::POST,
            "/v1/actions/compute.servers.create",
            Some(create(other)),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let pool = app.inspect();
    // In this team only: the e2e database keeps other runs' teams, with the same key.
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_compute.servers WHERE request_key = 'acc_e2e:adopt:4242' \
         AND workspace_id = (SELECT workspace_id FROM p_compute.servers WHERE id = $1)",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "one key, one server");
    let (kind, provider, reference, labels): (String, Option<String>, Option<String>, Value) =
        sqlx::query_as(
            "SELECT kind, provider, provider_ref, labels FROM p_compute.servers WHERE id = $1",
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        (kind.as_str(), provider.as_deref(), reference.as_deref()),
        ("byo", Some("digitalocean"), Some("4242"))
    );
    assert_eq!(labels["one.ever.co/account"], "acc_e2e");
    // Control: another key makes another server.
    let mut second = adopted.clone();
    second["request_key"] = json!("acc_e2e:adopt:other");
    let (status, made) = owner
        .call(
            Method::POST,
            "/v1/actions/compute.servers.create",
            Some(create(second)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    assert_ne!(made["id"], first["id"]);
    assert!(made["token"].is_string(), "{made}");
    // The REST route is unchanged: its answer, and a `byo` server there keeps no provider.
    let (status, rest) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "rest-byo", "provider": "digitalocean" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{rest}");
    let mut fields: Vec<&str> = rest
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(fields, ["id", "install", "runner", "token"], "{rest}");
    let stored: Option<String> =
        sqlx::query_scalar("SELECT provider FROM p_compute.servers WHERE id = $1")
            .bind(rest["id"].as_str().unwrap())
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(stored, None);

    // Removing the adopted server leaves its machine alone: no call to its provider.
    let (status, body) = owner
        .call(Method::DELETE, &format!("/v1/compute/servers/{id}"), None)
        .await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(deleted.lock().unwrap().clone(), Vec::<String>::new());
    // Control: a server the cloud made is deleted there, once.
    let (status, made) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(
                json!({ "name": "made-by-the-cloud", "kind": "cloud", "provider": "digitalocean" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let made = made["id"].as_str().unwrap().to_owned();
    let (status, body) = owner
        .call(Method::DELETE, &format!("/v1/compute/servers/{made}"), None)
        .await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(deleted.lock().unwrap().clone(), vec!["4242".to_owned()]);
}

/// The setting: a served app with the DigitalOcean stand-in, a Pro team with that cloud connected,
/// and the input of an adopted machine's creation (its request key `acc_e2e:adopt:4242`).
async fn t19_setting(tag: &str) -> Option<(App, Client, Value)> {
    let scratch = std::env::temp_dir().join(format!("one-t19-{tag}-{}", ulid::Ulid::new()));
    let (base, _, _) = mock_digitalocean_counting().await;
    let app = served_app(
        &scratch,
        json!({ "cloud-digitalocean": { "api_base": base, "enabled": true } }),
    )
    .await?;
    let owner = pro_team_with_a_cloud(&app, tag).await;
    let adopted = json!({ "name": "adopted-web", "kind": "byo", "provider": "digitalocean",
                          "provider_ref": "4242", "labels": { "one.ever.co/account": "acc_e2e" },
                          "request_key": "acc_e2e:adopt:4242" });
    Some((app, owner, adopted))
}

/// Calls `name` through `/v1/actions` with `input`.
async fn act(client: &mut Client, name: &str, input: &Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/actions/{name}"),
            Some(json!({ "input": input })),
        )
        .await
}

/// `GET /v1/compute/servers/{id}`.
async fn view(client: &mut Client, id: String) -> (StatusCode, Value) {
    client
        .call(Method::GET, &format!("/v1/compute/servers/{id}"), None)
        .await
}

/// A repeated creation answers no token, so its answer says how to enrol the machine (`next`: a new
/// token through `compute.servers.token.rotate`, or the SSH bootstrap), and that action issues the
/// server a new token, shown once with its install command: the new token connects the agent, the
/// old one no longer does. Controls: a repeat after it still shows no token; the REST route issues
/// one too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_whose_first_answer_was_lost_gets_a_new_token_through_an_action() {
    let Some((app, mut owner, adopted)) = t19_setting("t19-lost").await else {
        return;
    };
    let base = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_http_api::PublicUrl>()
        .unwrap()
        .0;
    let heartbeat = |token: String| {
        let base = base.clone();
        async move {
            reqwest::Client::new()
                .post(format!("{base}/v1/compute/agent/heartbeat"))
                .bearer_auth(token)
                .json(&json!({}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    let (status, first) = act(&mut owner, "compute.servers.create", &adopted).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let id = first["id"].as_str().unwrap().to_owned();
    let lost = first["token"].as_str().unwrap().to_owned();

    // The repeat: no token, and how to enrol the machine without it.
    let (status, again) = act(&mut owner, "compute.servers.create", &adopted).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["repeated"], true, "{again}");
    assert_eq!(again["token"], Value::Null, "{again}");
    let next = again["next"].as_str().unwrap_or_default();
    assert!(
        next.contains("compute.servers.token.rotate") && next.contains("compute.servers.bootstrap"),
        "{again}"
    );

    // The action issues a new token, once, with its install command.
    let (status, issued) = act(
        &mut owner,
        "compute.servers.token.rotate",
        &json!({ "server": id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{issued}");
    assert_eq!(issued["server"], id.as_str(), "{issued}");
    let token = issued["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("osrv_") && token != lost, "{issued}");
    assert!(
        issued["install"]["docker"]
            .as_str()
            .is_some_and(|c| c.contains(&token)),
        "{issued}"
    );
    assert!(
        (200..300).contains(&heartbeat(token.clone()).await),
        "the new token connects the agent"
    );
    assert_eq!(heartbeat(lost).await, 401, "the old one no longer does");
    // A repeat still shows no token.
    let (status, later) = act(&mut owner, "compute.servers.create", &adopted).await;
    assert_eq!(status, StatusCode::OK, "{later}");
    assert_eq!(
        (later["id"].as_str(), &later["token"]),
        (Some(id.as_str()), &Value::Null)
    );
    // Control: the REST route issues one too, and the action's token stops working.
    let (status, rest) = owner
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{id}/token"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    assert!(rest["token"].as_str().is_some_and(|t| t != token), "{rest}");
    assert_eq!(heartbeat(token).await, 401);
}

/// The same request key with another input is refused with `409`, and the answer names the fields
/// that differ so a caller that builds its keys can act on it; it never shows a value (neither
/// input's, nor the key). Control: the same input again is a repeat.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_key_used_with_another_input_names_the_fields_that_differ_and_no_value() {
    let Some((_app, mut owner, adopted)) = t19_setting("t19-409").await else {
        return;
    };
    let (status, first) = act(&mut owner, "compute.servers.create", &adopted).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let mut other = adopted.clone();
    other["name"] = json!("someone-else");
    other["labels"] = json!({ "one.ever.co/account": "acc_other" });
    let (status, refused) = act(&mut owner, "compute.servers.create", &other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let said = refused.to_string();
    assert!(
        said.contains("`name`") && said.contains("`labels`"),
        "{said}"
    );
    for unchanged in ["`provider`", "`provider_ref`", "`kind`"] {
        assert!(!said.contains(unchanged), "{unchanged}: {said}");
    }
    for value in [
        "someone-else",
        "adopted-web",
        "acc_other",
        "acc_e2e",
        "4242",
    ] {
        assert!(!said.contains(value), "{value}: {said}");
    }
    // Control: the same input again answers the same server.
    let (status, again) = act(&mut owner, "compute.servers.create", &adopted).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["id"], first["id"], "{again}");
}

/// A server's view shows its machine's id at its provider (`provider_ref`) when the machine is in
/// the team's own account: an adopted `byo` server, a `cloud` one; not a `managed` server's, whose
/// machine is in the installation's account; `null` for a server of the team's that names no
/// machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_servers_view_shows_its_machine_at_the_provider_when_the_team_owns_the_account() {
    let Some((app, mut owner, adopted)) = t19_setting("t19-view").await else {
        return;
    };
    let (status, first) = act(&mut owner, "compute.servers.create", &adopted).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let adopted_id = first["id"].as_str().unwrap().to_owned();
    let (status, shown) = view(&mut owner, adopted_id.clone()).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        (&shown["provider"], &shown["provider_ref"]),
        (&json!("digitalocean"), &json!("4242")),
        "{shown}"
    );
    let (_, list) = owner.call(Method::GET, "/v1/compute/servers", None).await;
    let listed = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == adopted_id.as_str())
        .unwrap();
    assert_eq!(listed["provider_ref"], "4242", "{listed}");
    // A server the connected cloud made: its droplet's id.
    let (status, made) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(
                json!({ "name": "made-by-the-cloud", "kind": "cloud", "provider": "digitalocean" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let cloud_id = made["id"].as_str().unwrap().to_owned();
    let (_, shown) = view(&mut owner, cloud_id.clone()).await;
    assert!(
        shown["provider_ref"]
            .as_str()
            .is_some_and(|r| !r.is_empty()),
        "{shown}"
    );
    // A `managed` server's machine is in the installation's account: not shown (the row is made
    // one here, as the installation's own cloud account is not configured in this test).
    sqlx::query("UPDATE p_compute.servers SET kind = 'managed' WHERE id = $1")
        .bind(&cloud_id)
        .execute(app.inspect())
        .await
        .unwrap();
    let (_, shown) = view(&mut owner, cloud_id).await;
    assert_eq!(
        (&shown["kind"], &shown["provider_ref"]),
        (&json!("managed"), &Value::Null),
        "{shown}"
    );
    // A server of the team's that names no machine.
    let (status, rest) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "rest-byo" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{rest}");
    let (_, shown) = view(&mut owner, rest["id"].as_str().unwrap().to_owned()).await;
    assert_eq!(shown["provider_ref"], Value::Null, "{shown}");
}

/// The action's input schema says what is enforced. `provider` is one of the providers installed
/// here, listed in the schema, and another is refused naming them (it would otherwise become the
/// server's `ever.provider`); `labels` take at most 64, the limit of `compute.servers.labels.set`,
/// as the schema says. Controls: an installed provider is taken; 64 labels are taken, 65 refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_creation_takes_only_an_installed_provider_and_as_many_labels_as_its_schema_says() {
    let Some((app, mut owner, adopted)) = t19_setting("t19-schema").await else {
        return;
    };
    let action = app
        .assembled
        .state
        .actions
        .all()
        .into_iter()
        .find(|a| a.name() == "compute.servers.create")
        .unwrap();
    let schema = action.input_schema();
    assert_eq!(
        schema["properties"]["labels"]["maxProperties"], 64,
        "{schema}"
    );
    let offered = schema["properties"]["provider"]["enum"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(offered.contains(&json!("digitalocean")), "{schema}");
    assert!(!offered.contains(&json!("nope")), "{schema}");

    let mut unknown = adopted.clone();
    unknown["provider"] = json!("nope");
    unknown["request_key"] = json!("acc_e2e:adopt:nope");
    let (status, refused) = act(&mut owner, "compute.servers.create", &unknown).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("digitalocean"),
        "names the installed ones: {refused}"
    );
    // Control: an installed provider is taken.
    let (status, made) = act(&mut owner, "compute.servers.create", &adopted).await;
    assert_eq!(status, StatusCode::OK, "{made}");

    let labels = |n: usize| -> Value {
        (0..n)
            .map(|i| (format!("l{i}"), json!("v")))
            .collect::<serde_json::Map<String, Value>>()
            .into()
    };
    let with = |n: usize, name: &str| json!({ "name": name, "labels": labels(n), "request_key": format!("labels-{name}") });
    let (status, body) = act(
        &mut owner,
        "compute.servers.create",
        &with(64, "sixty-four"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = act(
        &mut owner,
        "compute.servers.create",
        &with(65, "sixty-five"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("at most 64 labels"), "{body}");
}

/// Winds a server's metering back `minutes` and marks its agent as just heard from, then runs
/// the meter job.
async fn meter_node(app: &App, server: &str, minutes: i64) {
    sqlx::query(
        "UPDATE p_compute.servers
            SET last_seen_at = now(), metered_until = now() - make_interval(mins => $2::int)
          WHERE id = $1",
    )
    .bind(server)
    .bind(i32::try_from(minutes).unwrap())
    .execute(app.inspect())
    .await
    .unwrap();
    run_job(app, "compute.meter").await;
}

/// What the control plane accrued for a team, and its guard rows.
async fn control_plane_of(pool: &sqlx::PgPool, ws: &str) -> (i64, Vec<(i64, i64)>) {
    use sqlx::Row as _;
    let charged: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(quantity), 0)::bigint FROM p_billing.usage
          WHERE workspace_id = $1 AND meter = 'control_plane_cents'",
    )
    .bind(ws)
    .fetch_one(pool)
    .await
    .unwrap();
    let guards = sqlx::query(
        "SELECT node_minutes, accrued_cents FROM p_billing.control_plane
          WHERE workspace_id = $1 ORDER BY period_end",
    )
    .bind(ws)
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| (r.get("node_minutes"), r.get("accrued_cents")))
    .collect();
    (charged, guards)
}

/// Spec 013 / R123: a connected cloud is a cluster paying $3 per node per month by the hour, with
/// a $10 minimum from the moment it connects; replays never charge twice; Hobby cannot connect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connected_cloud_nodes_pay_by_the_node_hour_with_a_ten_dollar_minimum() {
    use sqlx::Row as _;

    let scratch = std::env::temp_dir().join(format!("one-cloud-{}", ulid::Ulid::new()));
    let Some(app) = cloud_app(&scratch).await else {
        return;
    };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let email = unique("clouds");
    let mut owner = app.sign_in(&email).await;
    let (_, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Clouds {tag}") })),
        )
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();
    let connect = json!({ "token": "dop_v1_e2e" });
    let (status, body) = owner
        .call(
            Method::PUT,
            "/v1/compute/clouds/digitalocean",
            Some(connect.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "Hobby: {body}");
    assert!(
        body.to_string()
            .contains("Connected clouds need the Pro plan"),
        "{body}"
    );

    let (status, c) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    pay(&mut owner, c["url"].as_str().unwrap()).await;
    billing_until(&app, &mut owner, |b| b["plan"]["key"] == "pro").await;

    // Connecting starts the cluster's $10 minimum at once.
    let (status, body) = owner
        .call(
            Method::PUT,
            "/v1/compute/clouds/digitalocean",
            Some(connect),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let b = billing_until(&app, &mut owner, |b| {
        used_of(b, "control_plane_cents") == 1_000
    })
    .await;
    assert_eq!(b["spent_minor"], 1_000, "{b}");
    assert_eq!(b["clusters"][0]["cluster"], "cloud:digitalocean");
    assert_eq!(b["clusters"][0]["fee_minor"], 1_000);
    assert_eq!(b["rates"]["node_month_minor"], 300);
    assert_eq!(b["rates"]["cluster_minimum_minor"], 1_000);

    // A node in it: 146,000 node-minutes is still the minimum; 300,000 is $20.55.
    let (status, server) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "node-1", "kind": "cloud", "provider": "digitalocean" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    let id = server["id"].as_str().unwrap().to_owned();
    meter_node(&app, &id, 146_000).await;
    app.drain_consumers().await;
    let mut seen = (0, Vec::new());
    for _ in 0..looks(50) {
        app.drain_consumers().await;
        seen = control_plane_of(pool, &team_id).await;
        if seen.1.first().is_some_and(|g| g.0 == 146_000) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(seen, (1_000, vec![(146_000, 1_000)]), "still the minimum");
    // A later pass (its event id is the second it metered up to).
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    meter_node(&app, &id, 154_000).await;
    let b = billing_until(&app, &mut owner, |b| {
        used_of(b, "control_plane_cents") == 2_055
    })
    .await;
    assert_eq!(b["clusters"][0]["node_minutes"], 300_000);
    let deltas: Vec<i64> = sqlx::query(
        "SELECT quantity FROM p_billing.usage
          WHERE workspace_id = $1 AND meter = 'control_plane_cents' ORDER BY quantity",
    )
    .bind(&team_id)
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| r.get("quantity"))
    .collect();
    assert_eq!(deltas, [1_000, 1_055], "the minimum, then the difference");

    // A replayed node event changes nothing.
    let (event_id, minutes): (String, i64) = sqlx::query_as(
        "SELECT id, minutes FROM p_billing.node_minutes
          WHERE workspace_id = $1 AND server_id = $2 ORDER BY minutes DESC LIMIT 1",
    )
    .bind(&team_id)
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(event_id.starts_with(&format!("compute-node:{id}:")));
    let mut tx = pool.begin().await.unwrap();
    ever_one_db::OutboxWriter::append(
        &mut tx,
        &ever_one_core::PendingEvent::new(
            format!("compute:{team_id}"),
            "compute.byo_node_minutes",
            json!({ "id": event_id, "workspace_id": team_id, "server_id": id,
                    "cluster": "cloud:digitalocean", "minutes": minutes }),
        ),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    app.drain_consumers().await;
    run_job(&app, "billing.settle_control_plane").await;
    assert_eq!(
        control_plane_of(pool, &team_id).await,
        (2_055, vec![(300_000, 2_055)])
    );
}

/// Spec 013 decision 9: the minimum is charged once per cluster per billing period — not again
/// after a plan change or a reconnect — and time past the period's end waits for the renewal,
/// which starts a new minimum.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_minimum_is_charged_once_per_billing_period() {
    use sqlx::Row as _;

    let scratch = std::env::temp_dir().join(format!("one-cluster-{}", ulid::Ulid::new()));
    let Some(app) = cloud_app(&scratch).await else {
        return;
    };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut owner, ws) = pro_team(&app, &unique("cluster"), &format!("Cluster {tag}")).await;
    let team_id = ws.to_string();
    let cloud = "/v1/compute/clouds/digitalocean";
    let (status, _) = owner
        .call(Method::PUT, cloud, Some(json!({ "token": "dop_v1_e2e" })))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    billing_until(&app, &mut owner, |b| {
        used_of(b, "control_plane_cents") == 1_000
    })
    .await;

    // A plan change inside the period: the old split closes, the period's end stays.
    sqlx::query("UPDATE p_payments_fake.customers SET plan = 'enterprise' WHERE workspace_id = $1")
        .bind(&team_id)
        .execute(pool)
        .await
        .unwrap();
    let (status, _) = owner.call(Method::POST, "/v1/billing/sync", None).await;
    assert_eq!(status, StatusCode::OK);
    billing_until(&app, &mut owner, |b| b["plan"]["key"] == "enterprise").await;
    // Disconnected and connected again, and seen again under management: no second minimum.
    let (status, _) = owner.call(Method::DELETE, cloud, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = owner
        .call(Method::PUT, cloud, Some(json!({ "token": "dop_v1_e2e" })))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    sqlx::query(
        "INSERT INTO p_billing.node_minutes (id, workspace_id, cluster, minutes, at)
         VALUES ($1, $2, 'cloud:digitalocean', 0, now())",
    )
    .bind(format!("cluster:{team_id}:cloud:digitalocean:e2e-{tag}"))
    .bind(&team_id)
    .execute(pool)
    .await
    .unwrap();
    app.drain_consumers().await;
    run_job(&app, "billing.settle_control_plane").await;
    assert_eq!(
        control_plane_of(pool, &team_id).await,
        (1_000, vec![(0, 1_000)]),
        "one minimum this period"
    );

    // The period ended an hour ago; presence since then waits for the renewal.
    sqlx::query(
        "UPDATE p_billing.accounts
            SET period_start = now() - interval '2 hours', period_end = now() - interval '1 hour'
          WHERE workspace_id = $1",
    )
    .bind(&team_id)
    .execute(pool)
    .await
    .unwrap();
    let late = format!("cluster:{team_id}:cloud:digitalocean:late-{tag}");
    sqlx::query(
        "INSERT INTO p_billing.node_minutes (id, workspace_id, cluster, minutes, at)
         VALUES ($1, $2, 'cloud:digitalocean', 0, now() - interval '30 minutes')",
    )
    .bind(&late)
    .bind(&team_id)
    .execute(pool)
    .await
    .unwrap();
    run_job(&app, "billing.settle_control_plane").await;
    let state: String =
        sqlx::query_scalar("SELECT state FROM p_billing.node_minutes WHERE id = $1")
            .bind(&late)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(state, "pending", "time past the period's end waits");
    // The renewal: the provider's next period began an hour ago.
    sqlx::query(
        "UPDATE p_payments_fake.customers
            SET period_start = now() - interval '1 hour', period_end = now() + interval '30 days'
          WHERE workspace_id = $1",
    )
    .bind(&team_id)
    .execute(pool)
    .await
    .unwrap();
    let (status, _) = owner.call(Method::POST, "/v1/billing/sync", None).await;
    assert_eq!(status, StatusCode::OK);
    run_job(&app, "billing.settle_control_plane").await;
    let row = sqlx::query(
        "SELECT n.state, n.period_end = a.period_end AS current
           FROM p_billing.node_minutes n JOIN p_billing.accounts a USING (workspace_id)
          WHERE n.id = $1",
    )
    .bind(&late)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(row.get::<String, _>("state"), "settled");
    assert!(row.get::<bool, _>("current"), "into the renewed period");
    let (charged, guards) = control_plane_of(pool, &team_id).await;
    assert_eq!(guards, [(0, 1_000), (0, 1_000)], "a new minimum per period");
    assert_eq!(charged, 2_000);
}

/// Spec 013 decision 14: a close (here an immediate cancel) first rolls the open builder minutes
/// and settles pending node time, so the final invoice has them; the closed period keeps its lines
/// and rates.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_period_flushes_builder_and_node_time() {
    use sqlx::Row as _;

    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut owner, ws) = pro_team(&app, &unique("closing"), &format!("Closing {tag}")).await;
    let team_id = ws.to_string();
    let (status, t) = owner
        .call(
            Method::POST,
            "/v1/billing/top-up",
            Some(json!({ "amount_minor": 500 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{t}");
    pay(&mut owner, t["url"].as_str().unwrap()).await;
    let b = billing_until(&app, &mut owner, |b| b["credit_minor"] == 500).await;
    assert_eq!(b["credit_minor"], 500, "a top-up is credited at face value");
    sqlx::query(
        "UPDATE p_billing.accounts SET period_start = period_start - interval '1 hour'
          WHERE workspace_id = $1",
    )
    .bind(&team_id)
    .execute(pool)
    .await
    .unwrap();
    // An open builder minute and node time not yet settled.
    let (_, body) = beat(&mut owner, &team_id).await;
    assert_eq!(body["recorded"], true, "{body}");
    sqlx::query(
        "INSERT INTO p_billing.node_minutes (id, workspace_id, cluster, server_id, minutes, at)
         VALUES ($1, $2, 'cloud:digitalocean', 'srv_e2e', 60, now())",
    )
    .bind(format!("compute-node:e2e-{tag}:1"))
    .bind(&team_id)
    .execute(pool)
    .await
    .unwrap();

    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/billing/cancel",
            Some(json!({ "at_period_end": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let unrolled: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_billing.builder_minutes WHERE workspace_id = $1 AND rolled_at IS NULL",
    )
    .bind(&team_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(unrolled, 0, "the open minute was rolled before the close");
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_billing.node_minutes WHERE workspace_id = $1 AND state = 'pending'",
    )
    .bind(&team_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(pending, 0, "node time was settled before the close");
    let customer: String =
        sqlx::query_scalar("SELECT customer_id FROM p_billing.accounts WHERE workspace_id = $1")
            .bind(&team_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let reported: Vec<String> = sqlx::query(
        "SELECT DISTINCT meter FROM p_payments_fake.usage WHERE customer_id = $1 ORDER BY meter",
    )
    .bind(&customer)
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| r.get("meter"))
    .collect();
    assert_eq!(
        reported,
        ["builder_seconds", "control_plane_cents"],
        "both reached the provider before the final invoice"
    );
    let period = sqlx::query(
        "SELECT spent_minor, credit_drawn_minor, lines, rates FROM p_billing.periods
          WHERE workspace_id = $1 AND paid ORDER BY spent_minor DESC LIMIT 1",
    )
    .bind(&team_id)
    .fetch_one(pool)
    .await
    .unwrap();
    let spent: i64 = period.get("spent_minor");
    assert_eq!(spent, 1 + 1_000, "a builder minute and the cluster minimum");
    assert_eq!(period.get::<i64, _>("credit_drawn_minor"), spent.min(500));
    let lines: Value = period.get("lines");
    assert_eq!(lines.as_array().unwrap().len(), 7, "{lines}");
    let rates: Value = period.get("rates");
    assert_eq!(rates["control_plane"]["hours_per_month"], 730, "{rates}");
    assert_eq!(rates["builder_hour_micro_usd"], 100_000, "{rates}");
}

/// Spec 013 decision 9: node time is dated by the span it covers. A closed period's node time never
/// opens the next period's minimum, and after a lapse to Hobby nothing a connected cloud reports is
/// charged, so a churned team is never billed $10 (or paused) for a cluster.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stragglers_and_lapses_never_charge_a_cluster_minimum() {
    let scratch = std::env::temp_dir().join(format!("one-straggler-{}", ulid::Ulid::new()));
    let Some(app) = cloud_app(&scratch).await else {
        return;
    };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut owner, ws) = pro_team(&app, &unique("straggler"), &format!("Stragglers {tag}")).await;
    let team_id = ws.to_string();
    let (status, _) = owner
        .call(
            Method::PUT,
            "/v1/compute/clouds/digitalocean",
            Some(json!({ "token": "dop_v1_e2e" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    billing_until(&app, &mut owner, |b| {
        used_of(b, "control_plane_cents") == 1_000
    })
    .await;

    // The period ended an hour ago, and the provider's next one began then (a renewal). The
    // provider moves first: other test apps' period-close job may converge this account as soon
    // as its period has ended, and must then find the renewal too.
    sqlx::query(
        "UPDATE p_payments_fake.customers
            SET period_start = now() - interval '1 hour', period_end = now() + interval '30 days'
          WHERE workspace_id = $1",
    )
    .bind(&team_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE p_billing.accounts
            SET period_start = now() - interval '2 hours', period_end = now() - interval '1 hour'
          WHERE workspace_id = $1",
    )
    .bind(&team_id)
    .execute(pool)
    .await
    .unwrap();
    let (status, _) = owner.call(Method::POST, "/v1/billing/sync", None).await;
    assert_eq!(status, StatusCode::OK);
    // Node time that began before the renewal, from a cluster not yet seen in the new period.
    let (team, on) = (team_id.as_str(), &app);
    let observe = |id: String, minutes: i64, at: &'static str, since: &'static str| async move {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO p_billing.node_minutes
                 (id, workspace_id, cluster, server_id, minutes, at, since)
             VALUES ($1, $2, 'cloud:digitalocean', 'srv_e2e', $3, {at}, {since})"
        )))
        .bind(&id)
        .bind(team)
        .bind(minutes)
        .execute(pool)
        .await
        .unwrap();
        run_job(on, "billing.settle_control_plane").await;
        sqlx::query_scalar::<_, String>("SELECT state FROM p_billing.node_minutes WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    let state = observe(
        format!("compute-node:straggler-{tag}:1"),
        20,
        "now() - interval '50 minutes'",
        "now() - interval '70 minutes'",
    )
    .await;
    assert_eq!(state, "expired", "a closed period's time opens nothing");
    assert_eq!(
        control_plane_of(pool, &team_id).await,
        (1_000, vec![(0, 1_000)]),
        "no second minimum for time the old period already charged"
    );
    // Presence in the new period opens its minimum as before.
    let state = observe(
        format!("cluster:{team_id}:cloud:digitalocean:renewed-{tag}"),
        0,
        "now()",
        "now()",
    )
    .await;
    assert_eq!(state, "settled");
    assert_eq!(control_plane_of(pool, &team_id).await.0, 2_000);

    // A lapse: the subscription ended. What the cloud reports afterwards charges Hobby nothing.
    sqlx::query("UPDATE p_payments_fake.customers SET status = 'canceled' WHERE workspace_id = $1")
        .bind(&team_id)
        .execute(pool)
        .await
        .unwrap();
    let (status, _) = owner.call(Method::POST, "/v1/billing/sync", None).await;
    assert_eq!(status, StatusCode::OK);
    billing_until(&app, &mut owner, |b| b["plan"]["key"] == "hobby").await;
    for (i, (minutes, since)) in [(5, "now() - interval '5 minutes'"), (0, "now()")]
        .into_iter()
        .enumerate()
    {
        let state = observe(
            format!("compute-node:lapsed-{tag}:{i}"),
            minutes,
            "now()",
            since,
        )
        .await;
        assert_eq!(state, "expired", "Hobby is never charged for a cloud");
    }
    assert_eq!(
        control_plane_of(pool, &team_id).await.0,
        2_000,
        "nothing new"
    );
    let (_, b) = owner.call(Method::GET, "/v1/billing", None).await;
    assert_eq!(b["spent_minor"], 0, "the Hobby period owes nothing: {b}");
    assert_ne!(b["standing"], "paused_by_cap", "{b}");
}

/// Spec 013 decision 2: builder time needs membership only. A custom role that leaves out
/// `billing:read` but can still build is billed like any builder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_custom_role_without_billing_read_still_pays_builder_time() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut owner, ws) = pro_team(&app, &unique("roles"), &format!("Roles {tag}")).await;
    let team_id = ws.to_string();
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/teams/{team_id}/roles/dev"),
            Some(json!({ "label": "Developer",
                         "permissions": ["teams:read", "projects:read", "projects:create", "console:create"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let mut dev = join(&app, &mut owner, &unique("dev"), "dev").await;
    switch_to(&mut dev, ws).await;
    let (status, body) = dev.call(Method::GET, "/v1/billing", None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the role cannot read billing: {body}"
    );
    mid_minute().await;
    let (status, body) = beat(&mut dev, &team_id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recorded"], true, "{body}");
}

/// Spec 013 decision 9: when the same period's end moves without a close (a close that fell back to
/// a calendar month, then the provider's real date; a trial extended in place), its accruals move
/// with it, so a cluster's minimum is charged once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_period_end_that_moves_in_place_keeps_one_minimum() {
    let scratch = std::env::temp_dir().join(format!("one-rekey-{}", ulid::Ulid::new()));
    let Some(app) = cloud_app(&scratch).await else {
        return;
    };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut owner, ws) = pro_team(&app, &unique("rekey"), &format!("Rekey {tag}")).await;
    let team_id = ws.to_string();
    let (status, _) = owner
        .call(
            Method::PUT,
            "/v1/compute/clouds/digitalocean",
            Some(json!({ "token": "dop_v1_e2e" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    billing_until(&app, &mut owner, |b| {
        used_of(b, "control_plane_cents") == 1_000
    })
    .await;
    sqlx::query(
        "UPDATE p_payments_fake.customers SET period_end = period_end + interval '9 days'
          WHERE workspace_id = $1",
    )
    .bind(&team_id)
    .execute(pool)
    .await
    .unwrap();
    let (status, _) = owner.call(Method::POST, "/v1/billing/sync", None).await;
    assert_eq!(status, StatusCode::OK);
    let moved: bool = sqlx::query_scalar(
        "SELECT c.period_end = a.period_end FROM p_billing.control_plane c
           JOIN p_billing.accounts a USING (workspace_id) WHERE c.workspace_id = $1",
    )
    .bind(&team_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(moved, "the accrual follows the period's new end");
    sqlx::query(
        "INSERT INTO p_billing.node_minutes (id, workspace_id, cluster, minutes, at, since)
         VALUES ($1, $2, 'cloud:digitalocean', 0, now(), now())",
    )
    .bind(format!("cluster:{team_id}:cloud:digitalocean:moved-{tag}"))
    .bind(&team_id)
    .execute(pool)
    .await
    .unwrap();
    run_job(&app, "billing.settle_control_plane").await;
    assert_eq!(
        control_plane_of(pool, &team_id).await,
        (1_000, vec![(0, 1_000)]),
        "one minimum for the one period"
    );
}

/// Phase 7's check: every action is well-formed and reachable on every surface — the API
/// (`/v1/actions`, which `ever-one call` uses), an API key, and MCP — for a team owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_action_is_reachable_on_every_surface() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("surfaces")).await;
    let _ = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Surfaces {tag}") })),
        )
        .await;
    let mut registry: Vec<String> = app
        .assembled
        .state
        .actions
        .all()
        .iter()
        .map(|a| {
            let name = a.name();
            assert!(name.contains('.'), "`{name}` is not plugin-prefixed");
            assert!(
                a.permission().contains(':'),
                "`{name}` has a bare permission"
            );
            assert!(!a.description().is_empty(), "`{name}` has no description");
            assert_eq!(
                a.input_schema()["type"],
                "object",
                "`{name}`'s input is not an object schema"
            );
            name.to_owned()
        })
        .collect();
    registry.sort();
    assert!(registry.len() >= 5, "{registry:?}");

    let names = |v: &Value, key: &str| {
        let mut out: Vec<String> = v
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a[key].as_str().map(str::to_owned))
            .collect();
        out.sort();
        out
    };
    let (_, api) = owner.call(Method::GET, "/v1/actions", None).await;
    assert_eq!(names(&api, "name"), registry, "the API offers every action");

    let (status, issued) = owner
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "operator" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut cli = app.client();
    cli.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    let (_, by_key) = cli.call(Method::GET, "/v1/actions", None).await;
    assert_eq!(
        names(&by_key, "name"),
        registry,
        "an API key (the CLI) reaches them"
    );

    let (_, mcp) = cli
        .call(
            Method::POST,
            "/mcp",
            Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })),
        )
        .await;
    let mut tools: Vec<String> = names(&mcp["result"]["tools"], "name")
        .iter()
        .map(|t| t.replace("__", "."))
        .collect();
    tools.sort();
    assert_eq!(tools, registry, "MCP offers every action");
}

// ── Spec 081: every credential input is `writeOnly` ────────────────────────────────────────

/// Words that make a property name a credential's (the name is split on `_`, `-` and case).
const CREDENTIAL_WORDS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "token",
    "tokens",
    "secret",
    "secrets",
    "credential",
    "credentials",
    "dsn",
    "pat",
    // A kubeconfig holds a token or a client key; a cookie and an authorization header are a
    // session's or a bearer's.
    "kubeconfig",
    "cookie",
    "cookies",
    "authorization",
    "bearer",
];

/// Pairs of words that do (`private_key`, `apiKey`, `access_key`, …).
const CREDENTIAL_PAIRS: &[(&str, &str)] = &[
    ("private", "key"),
    ("api", "key"),
    ("access", "key"),
    ("secret", "key"),
    ("signing", "key"),
    ("auth", "key"),
    ("master", "key"),
    ("client", "secret"),
    ("webhook", "secret"),
    // Spec 081.
    ("ssh", "key"),
    ("tls", "key"),
    ("client", "key"),
    ("encryption", "key"),
    ("license", "key"),
];

/// What a property's description says when it holds a secret, whatever its name: it is kept sealed,
/// it is never shown again, or it is a credential. Matched as whole words in the lower-cased
/// description.
const SECRET_PHRASES: &[&str] = &["sealed", "never shown again", "credential", "credentials"];

/// Input properties whose description reads like a secret's that are not one, each with the reason;
/// entries as in [`NOT_CREDENTIALS`]. A property that is a secret only in some calls is not listed
/// here: it carries `x-kept-when`, which the assistant's kept copy reads, and passes the rule.
const NOT_SECRET_DESCRIPTIONS: &[(&str, &str)] = &[
    // H09 decision 19: a binding's settings (an address, a mount, a region); its description says
    // "never a credential", which goes in the binding's `writeOnly` `credential`. A free-form
    // object the test cannot look into.
    (
        "secrets.bind /config",
        "the manager's settings, never a credential",
    ),
];

/// Input properties named like a credential that are not one, each with the reason. An entry is
/// a property name (anywhere) or `<action> <path>` (that property only). Nothing goes here
/// without its reason; a new entry is reviewed like code.
const NOT_CREDENTIALS: &[(&str, &str)] = &[
    // A flag or a count says something about a credential; it is not one.
    (
        "secret_like",
        "a flag: whether a name looks like a secret's",
    ),
    ("token_count", "a number of tokens"),
    ("has_password", "a flag: whether a password is set"),
    // H09: `variables.import` takes the names it imports as secrets; their values are in `text`.
    (
        "variables.import /secret",
        "names to import as secrets, never their values",
    ),
    // H09: a variable's kind is the word `secret`, an enum, never a value.
    (
        "variables.set /kind",
        "the variable's kind (`secret` is an enum value)",
    ),
    // H23: an access token's actions name the token by its id, as listed; the key is never input.
    (
        "access.tokens.pause /token_id",
        "the token's id, never its key",
    ),
    (
        "access.tokens.resume /token_id",
        "the token's id, never its key",
    ),
    (
        "access.tokens.revoke /token_id",
        "the token's id, never its key",
    ),
    (
        "access.tokens.roll /token_id",
        "the token's id, never its key",
    ),
];

/// The words of a property name: `clientSecret` and `client_secret` are both `client`, `secret`.
fn name_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut previous_lower = false;
    for c in name.chars() {
        if c == '_' || c == '-' || c == '.' || c.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            previous_lower = false;
            continue;
        }
        if c.is_uppercase() && previous_lower && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        previous_lower = c.is_lowercase() || c.is_ascii_digit();
        word.extend(c.to_lowercase());
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Whether a property name reads like a credential's.
fn credential_like(name: &str) -> bool {
    let words = name_words(name);
    words.iter().any(|w| CREDENTIAL_WORDS.contains(&w.as_str()))
        || words.windows(2).any(|pair| {
            CREDENTIAL_PAIRS
                .iter()
                .any(|(a, b)| pair[0] == *a && pair[1] == *b)
        })
        || words
            .iter()
            .any(|w| matches!(w.as_str(), "apikey" | "privatekey" | "accesskey"))
}

/// Whether a property's description says it holds a secret ([`SECRET_PHRASES`]).
fn described_as_secret(description: &str) -> bool {
    let words: Vec<String> = description
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    SECRET_PHRASES.iter().any(|phrase| {
        let phrase: Vec<&str> = phrase.split(' ').collect();
        words
            .windows(phrase.len())
            .any(|w| w.iter().zip(&phrase).all(|(a, b)| a == b))
    })
}

/// Calls `visit(path, name, property)` for every property under `schema` (at `path`) that is not
/// `writeOnly` or beneath one: its `properties`, `items`, `additionalProperties`,
/// `patternProperties`, `oneOf`/`anyOf`/`allOf` and local `$ref`s are followed (to a bounded
/// depth: a cycle of `$ref`s ends).
fn each_property(
    root: &Value,
    schema: &Value,
    path: &str,
    depth: usize,
    visit: &mut dyn FnMut(&str, &str, &Value),
) {
    let Some(map) = schema.as_object() else {
        return;
    };
    if depth > 32 {
        return;
    }
    let next = depth + 1;
    if let Some(reference) = map.get("$ref").and_then(Value::as_str)
        && let Some(target) = reference
            .strip_prefix('#')
            .and_then(|pointer| root.pointer(pointer))
    {
        each_property(root, target, path, next, visit);
    }
    for combinator in ["oneOf", "anyOf", "allOf"] {
        for branch in map
            .get(combinator)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            each_property(root, branch, path, next, visit);
        }
    }
    if let Some(items) = map.get("items") {
        each_property(root, items, &format!("{path}/[]"), next, visit);
    }
    if let Some(extra) = map.get("additionalProperties").filter(|v| v.is_object()) {
        each_property(root, extra, &format!("{path}/*"), next, visit);
    }
    for (pattern, field) in map
        .get("patternProperties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        each_property(root, field, &format!("{path}/~{pattern}"), next, visit);
    }
    for (name, field) in map
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let at = format!("{path}/{name}");
        if field.get("writeOnly") == Some(&Value::Bool(true)) {
            continue;
        }
        visit(&at, name, field);
        each_property(root, field, &at, next, visit);
    }
}

/// An object that declares each of its fields (`additionalProperties: false`): it is looked into
/// instead of being taken whole (a registry login's `username` is not secret, its `password` is).
fn declared_object(field: &Value) -> bool {
    field.get("properties").is_some()
        && field.get("additionalProperties") == Some(&Value::Bool(false))
}

/// Every property under `schema` (at `path`) named like a credential that is not `writeOnly` (see
/// [`each_property`]); a credential-named [`declared_object`] has its own fields checked.
fn unmarked_credentials(root: &Value, schema: &Value, path: &str, out: &mut Vec<String>) {
    each_property(root, schema, path, 0, &mut |at, name, field| {
        if credential_like(name) && !declared_object(field) {
            out.push(at.to_owned());
        }
    });
}

/// Every property under `schema` (at `path`) whose description says it holds a secret
/// ([`described_as_secret`]) that is not `writeOnly` and carries no kept-copy annotation
/// (`x-kept-when`); a [`declared_object`] has its own fields checked. The second, independent rule
/// (spec 081): a credential whose name says nothing (`kubeconfig` was one) is still caught by what
/// its description says.
fn described_unmarked(root: &Value, schema: &Value, path: &str, out: &mut Vec<String>) {
    use ever_one_plugin_api::schema::KEPT_WHEN;
    each_property(root, schema, path, 0, &mut |at, _name, field| {
        let annotated = field.get(KEPT_WHEN).is_some();
        if field
            .get("description")
            .and_then(Value::as_str)
            .is_some_and(described_as_secret)
            && !annotated
            && !declared_object(field)
        {
            out.push(at.to_owned());
        }
    });
}

/// The naming rule itself: what it catches and what it leaves.
#[test]
fn credential_names_are_recognised() {
    for name in [
        "password",
        "token",
        "client_secret",
        "clientSecret",
        "private_key",
        "privateKey",
        "api_key",
        "apiKey",
        "access_key_id",
        "webhook_secret",
        "dsn",
        "credential",
        "db_password",
        "PERSONAL_ACCESS_TOKEN",
        // Spec 081.
        "kubeconfig",
        "ssh_key",
        "sshKey",
        "tls_key",
        "client_key",
        "clientKey",
        "encryption_key",
        "license_key",
        "cookie",
        "session_cookies",
        "authorization",
        "Authorization",
        "bearer",
    ] {
        assert!(credential_like(name), "{name}");
    }
    for name in [
        "name",
        "label",
        "user",
        "username",
        "public_key",
        "host_key",
        "key",
        "tokenizer_model",
        "passage",
        "secretary",
        "description",
        "kube_context",
        "ssh_user",
        "tls",
        "client_id",
        "license",
        "encryption",
    ] {
        assert!(!credential_like(name), "{name}");
    }
    // The description rule: whole words, case aside.
    for said in [
        "Stored sealed, never shown again.",
        "A kubeconfig. Never shown again",
        "The registry's credential",
        "Credentials for the mirror",
    ] {
        assert!(described_as_secret(said), "{said}");
    }
    for said in [
        "The cluster's target id",
        "Unsealed later",
        "Shown again on the next page",
        "A credentialing body's name",
    ] {
        assert!(!described_as_secret(said), "{said}");
    }
    let mut found = Vec::new();
    let schema = json!({ "type": "object", "properties": {
        "kubeconfig_text": { "type": "string", "description": "Stored sealed, never shown again." },
        "blob": { "type": "string", "description": "A credential for the mirror" },
        "marked": { "type": "string", "writeOnly": true, "description": "Stored sealed" },
        "value": { "type": "string", "description": "A secret's is never shown again",
                   "x-kept-when": [ { "kind": "plain" } ] },
        "text": { "type": "string", "description": "Credentials as KEY=value lines",
                  "x-kept-when": [] },
        "login": { "type": "object", "description": "The registry's credential",
                   "properties": { "username": { "type": "string" },
                                   "secret": { "type": "string", "description": "Sealed" } },
                   "additionalProperties": false },
        "id": { "type": "string", "description": "The cluster's target id" }
    } });
    described_unmarked(&schema, &schema, "", &mut found);
    found.sort();
    assert_eq!(found, vec!["/blob", "/kubeconfig_text", "/login/secret"]);
    let mut found = Vec::new();
    let schema = json!({ "type": "object", "properties": {
        "token": { "type": "string" },
        "nested": { "type": "object", "properties": { "password": { "type": "string" } } },
        "list": { "type": "array", "items": { "type": "object", "properties": { "api_key": { "type": "string" } } } },
        "map": { "type": "object", "additionalProperties": { "type": "object", "properties": { "secret": { "type": "string" } } } },
        "either": { "oneOf": [ { "type": "object", "properties": { "dsn": { "type": "string" } } } ] },
        "linked": { "$ref": "#/$defs/login" },
        "covered": { "type": "object", "writeOnly": true, "properties": { "password": { "type": "string" } } },
        "marked": { "type": "string", "writeOnly": true },
        "login": { "type": "object", "properties": { "username": { "type": "string" },
                   "password": { "type": "string", "writeOnly": true } }, "additionalProperties": false }
    }, "$defs": { "login": { "type": "object", "properties": { "passphrase": { "type": "string" } } } } });
    unmarked_credentials(&schema, &schema, "", &mut found);
    found.sort();
    assert_eq!(
        found,
        vec![
            "/either/dsn",
            "/linked/passphrase",
            "/list/[]/api_key",
            "/map/*/secret",
            "/nested/password",
            "/token",
        ]
    );
}

/// Spec 081: every action input that carries a credential is `writeOnly`, so the assistant is never
/// offered it and no surface that keeps inputs keeps it. The registry sees every plugin's actions;
/// a property named like a credential that is not marked fails here unless [`NOT_CREDENTIALS`] says
/// why it is not one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_credential_input_is_write_only() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({
            "account-fake": { "enabled": true },
            "registry-fake": { "enabled": true },
            "cloud-digitalocean": { "enabled": true }
        }),
    )
    .await
    else {
        return;
    };
    let allowed = |list: &[(&str, &str)], action: &str, path: &str| {
        let name = path.rsplit('/').next().unwrap_or_default();
        list.iter()
            .any(|(entry, _)| *entry == name || *entry == format!("{action} {path}"))
    };
    let actions = app.assembled.state.actions.all();
    let mut unmarked = Vec::new();
    let mut described = Vec::new();
    let mut marked = Vec::new();
    for action in &actions {
        let schema = action.input_schema();
        let mut found = Vec::new();
        unmarked_credentials(&schema, &schema, "", &mut found);
        unmarked.extend(
            found
                .into_iter()
                .filter(|path| !allowed(NOT_CREDENTIALS, action.name(), path))
                .map(|path| format!("{} {path}", action.name())),
        );
        let mut found = Vec::new();
        described_unmarked(&schema, &schema, "", &mut found);
        described.extend(
            found
                .into_iter()
                .filter(|path| !allowed(NOT_SECRET_DESCRIPTIONS, action.name(), path))
                .map(|path| format!("{} {path}", action.name())),
        );
        if ever_one_plugin_api::schema::has_write_only(&schema) {
            marked.push(action.name().to_owned());
        }
    }
    assert!(
        actions.len() > 100,
        "every plugin's actions: {}",
        actions.len()
    );
    assert_eq!(
        unmarked,
        Vec::<String>::new(),
        "inputs named like a credential that are not writeOnly (mark them, or add a reasoned \
         entry to NOT_CREDENTIALS)"
    );
    assert_eq!(
        described,
        Vec::<String>::new(),
        "inputs described as sealed, never shown again or a credential that are not writeOnly \
         (mark them, annotate a conditional secret with x-kept-when, or add a reasoned entry to \
         NOT_SECRET_DESCRIPTIONS)"
    );
    // Control: the known credential inputs are among the marked.
    marked.sort();
    for name in [
        "accounts.connect",
        "secrets.bind",
        "registry.create",
        "sources.connect",
        "compute.servers.ssh.set",
        "kubernetes.attach",
        "kubernetes.update",
    ] {
        assert!(marked.iter().any(|m| m == name), "{name}: {marked:?}");
    }
}

/// An action whose description says its answer shows a value once declares where
/// (`Action::shown_once`), so a call to it through the assistant waits for the person, whose
/// confirmation's answer alone shows the value, and the conversation keeps a label in its place;
/// and an action that declares one says so to the person. Control: the twelve that answer a value
/// issued once today are the ones declared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_value_an_answer_shows_once_is_declared() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({
            "account-fake": { "enabled": true },
            "registry-fake": { "enabled": true },
            "cloud-digitalocean": { "enabled": true }
        }),
    )
    .await
    else {
        return;
    };
    let says_shown_once = |description: &str| {
        let lower = description.to_lowercase();
        ["shown once", "shown this once"]
            .iter()
            .any(|phrase| lower.contains(phrase))
    };
    let actions = app.assembled.state.actions.all();
    assert!(actions.len() > 100, "{}", actions.len());
    let mut undeclared = Vec::new();
    let mut unsaid = Vec::new();
    let mut declared = Vec::new();
    for action in &actions {
        let says = says_shown_once(action.description());
        let shown = action.shown_once();
        if says && shown.is_empty() {
            undeclared.push(action.name());
        }
        if !says && !shown.is_empty() {
            unsaid.push(action.name());
        }
        if !shown.is_empty() {
            declared.push(action.name());
        }
    }
    assert_eq!(
        undeclared,
        Vec::<&str>::new(),
        "actions whose answer shows a value once without declaring where (shown_once)"
    );
    assert_eq!(
        unsaid,
        Vec::<&str>::new(),
        "actions that declare a value shown once without saying so in their description"
    );
    declared.sort_unstable();
    assert_eq!(
        declared,
        [
            "access.tokens.create",
            "access.tokens.roll",
            "accounts.adopt_server",
            "compute.node_tokens.create",
            "compute.servers.create",
            "compute.servers.token.rotate",
            "databases.ephemeral_credential",
            "deployments.hooks_create",
            "deployments.hooks_rotate",
            "sources.hook_create",
            "sources.hook_rotate",
            "sources.image_hook_create",
        ]
    );
}

/// Phases 6–7: search, contact, flags, analytics and the staff step-up that guards their
/// staff-only surfaces.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_contact_flags_analytics_and_staff_step_up() {
    use sqlx::Row as _;

    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let pool = app.inspect();
    let mut alice = app.sign_in(&unique("breadth")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Breadth {tag}") })),
        )
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();

    // ── search: a project and the team's members are found; blank is empty ──
    let name = format!("searchable-{tag}");
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let mut found = Value::Null;
    for _ in 0..looks(50) {
        app.drain_consumers().await;
        let (status, body) = alice
            .call(Method::GET, &format!("/v1/search?q=searchable-{tag}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if body["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "project")
        {
            found = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let project = found["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "project")
        .unwrap()
        .clone();
    assert_eq!(project["href"], format!("/projects/{name}"));
    // Archived, it is hidden; restored, it is back (without waiting for new events).
    let projects_found = |body: &Value| {
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "project")
    };
    for (path, visible) in [("disconnect", false), ("reconnect", true)] {
        let (status, body) = alice
            .call(Method::POST, &format!("/v1/projects/{name}/{path}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut seen = !visible;
        for _ in 0..looks(50) {
            app.drain_consumers().await;
            let (_, body) = alice
                .call(Method::GET, &format!("/v1/search?q=searchable-{tag}"), None)
                .await;
            seen = projects_found(&body);
            if seen == visible {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(seen, visible, "after {path}");
    }
    let (_, blank) = alice.call(Method::GET, "/v1/search?q=%20%20", None).await;
    assert_eq!(blank["results"].as_array().unwrap().len(), 0);
    let (_, actions) = alice.call(Method::GET, "/v1/search?q=rename", None).await;
    assert!(
        actions["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "action" && r["id"] == "teams.rename"),
        "{actions}"
    );
    // Another team never sees it (R70).
    let mut eve = app.sign_in(&unique("eve")).await;
    let (_, other) = eve
        .call(Method::GET, &format!("/v1/search?q=searchable-{tag}"), None)
        .await;
    assert_eq!(
        other["results"].as_array().unwrap().len(),
        0,
        "no leak across teams: {other}"
    );
    // An API key finds only what its scopes allow: `teams:read` is not `projects:read`.
    let (status, issued) = alice
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": format!("search-{tag}"), "scopes": ["teams:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut robot = app.client();
    robot.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    let (status, scoped) = robot
        .call(Method::GET, &format!("/v1/search?q=searchable-{tag}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{scoped}");
    assert!(
        scoped["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["kind"] != "project"),
        "scoped out: {scoped}"
    );
    // A team that requires SSO refuses other sessions here too (R24), as on every surface.
    sqlx::query("UPDATE one_workspaces SET sso_provider = 'rauthy' WHERE id = $1")
        .bind(&team_id)
        .execute(pool)
        .await
        .unwrap();
    let (status, refused) = alice
        .call(Method::GET, &format!("/v1/search?q=searchable-{tag}"), None)
        .await;
    sqlx::query("UPDATE one_workspaces SET sso_provider = NULL WHERE id = $1")
        .bind(&team_id)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");

    // ── contact: stored, limited, validated ─────────────────────────────────
    let lead = json!({ "first_name": "Ada", "last_name": "L", "email": "ada@example.com",
                       "company": format!("Acme {tag}"), "message": "Enterprise please",
                       "kubernetes": true });
    let (status, created) = alice
        .call(Method::POST, "/v1/contact", Some(lead.clone()))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["reason"], "Enterprise");
    let mut bad = lead.clone();
    bad["email"] = json!("nope");
    let (status, _) = alice.call(Method::POST, "/v1/contact", Some(bad)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for _ in 0..4 {
        let (status, _) = alice
            .call(Method::POST, "/v1/contact", Some(lead.clone()))
            .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let (status, _) = alice
        .call(Method::POST, "/v1/contact", Some(lead.clone()))
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "five an hour");

    // ── staff surfaces are invisible to non-staff ───────────────────────────
    for path in [
        "/v1/contact/leads",
        "/v1/flags/admin",
        "/v1/analytics/summary",
    ] {
        let (status, _) = alice.call(Method::GET, path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path} is hidden");
    }
    let (_, me) = alice.call(Method::GET, "/v1/admin/me", None).await;
    assert_eq!(me["staff"], false);

    // ── staff: enrol TOTP, confirm (elevates), then use staff tools ─────────
    let account: String = sqlx::query(
        "SELECT account_id FROM one_memberships WHERE workspace_id = $1 AND role = 'owner'",
    )
    .bind(&team_id)
    .fetch_one(pool)
    .await
    .unwrap()
    .get("account_id");
    sqlx::query(
        "INSERT INTO p_admin.staff (account_id, scopes, created_by) VALUES ($1, $2, 'e2e')",
    )
    .bind(&account)
    .bind(vec!["admin:read", "admin:staff", "admin:flags"])
    .execute(pool)
    .await
    .unwrap();
    let (_, me) = alice.call(Method::GET, "/v1/admin/me", None).await;
    assert_eq!(me["staff"], true, "{me}");
    assert_eq!(me["totp"], "none");
    let (status, _) = alice
        .call(Method::GET, "/v1/admin/accounts?q=ada", None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "step-up first");
    let (status, enrolled) = alice
        .call(Method::POST, "/v1/admin/totp/enroll", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{enrolled}");
    let secret =
        ever_one_plugin_admin::totp::base32_decode(enrolled["secret"].as_str().unwrap()).unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/admin/totp/confirm",
            Some(json!({ "code": "000000" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a wrong code");
    let code = ever_one_plugin_admin::totp::code_at(&secret, now / 30, 6);
    let (status, elevated) = alice
        .call(
            Method::POST,
            "/v1/admin/totp/confirm",
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{elevated}");
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/admin/elevate",
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a code works once");
    let (status, accounts) = alice
        .call(
            Method::GET,
            &format!("/v1/admin/workspaces?q={team_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{accounts}");
    assert_eq!(accounts[0]["id"], team_id);
    let (status, leads) = alice.call(Method::GET, "/v1/contact/leads", None).await;
    assert_eq!(status, StatusCode::OK, "{leads}");
    assert!(leads.to_string().contains(&format!("Acme {tag}")));

    // ── flags: staff set one; it evaluates for the allow-listed account ─────
    let key = format!("beta-{tag}");
    let (status, _) = alice
        .call(
            Method::PUT,
            &format!("/v1/flags/admin/{key}"),
            Some(json!({ "enabled": true, "accounts": [account] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, mine) = alice.call(Method::GET, "/v1/flags", None).await;
    assert_eq!(mine[&key], true, "{mine}");
    let (_, theirs) = eve.call(Method::GET, "/v1/flags", None).await;
    assert!(
        theirs.get(&key).is_none(),
        "an off flag's name is not sent: {theirs}"
    );

    // ── analytics: the beacon keeps ids and scalars, never identities ───────
    let event_id = ulid::Ulid::new().to_string();
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/analytics/events",
            Some(json!([{ "id": event_id, "name": "page.viewed",
                          "properties": { "path": "/settings", "email": "ada@example.com" } }])),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let stored: Value = sqlx::query("SELECT properties FROM p_analytics.events WHERE id = $1")
        .bind(format!("client:{account}:{event_id}"))
        .fetch_one(pool)
        .await
        .unwrap()
        .get("properties");
    assert_eq!(stored, json!({ "path": "/settings" }), "R91");
    let (status, summary) = alice
        .call(Method::GET, "/v1/analytics/summary?days=1", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert!(summary.to_string().contains("page.viewed"));
}

/// The next presence snapshot whose members satisfy `want`.
async fn presence_until(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    want: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + GIVE_UP;
    loop {
        let frame = tokio::time::timeout_at(deadline, futures_util::StreamExt::next(socket))
            .await
            .expect("a snapshot that satisfies the test");
        if let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) = frame {
            let v: Value = serde_json::from_str(&text).unwrap();
            if want(&v) {
                return v;
            }
        }
    }
}

/// Spec 001 D7: two people on a page see each other and each other's cursor; a stranger cannot
/// join.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presence_shows_members_and_cursors() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let scratch = std::env::temp_dir().join(format!("one-presence-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_http_api::PublicUrl>()
        .unwrap()
        .0;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("present")).await;
    let _ = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Presence {tag}") })),
        )
        .await;
    let cookie_of = |c: &Client| {
        c.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    };
    let url = format!(
        "{}/rt/presence?room=/projects",
        base.replace("http://", "ws://")
    );
    let open = |cookie: String| {
        let url = url.clone();
        async move {
            let mut request = url.into_client_request().unwrap();
            request
                .headers_mut()
                .insert("cookie", cookie.parse().unwrap());
            tokio_tungstenite::connect_async(request).await
        }
    };
    let (mut one, _) = open(cookie_of(&alice)).await.unwrap();
    let first = presence_until(&mut one, |v| v["members"].as_array().unwrap().len() == 1).await;
    assert_eq!(first["members"][0]["id"], first["you"]);
    let (mut two, _) = open(cookie_of(&alice)).await.unwrap();
    presence_until(&mut two, |v| v["members"].as_array().unwrap().len() == 2).await;
    one.send(Message::Text(
        json!({ "cursor": { "x": 0.25, "y": 0.5 } })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let seen = presence_until(&mut two, |v| {
        v["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["cursor"]["x"] == 0.25)
    })
    .await;
    assert!(seen.to_string().contains("\"y\":0.5"), "{seen}");
    drop(one);
    presence_until(&mut two, |v| v["members"].as_array().unwrap().len() == 1).await;

    // A different team's page is a different room; a stranger cannot join this team's.
    let mut eve = app.sign_in(&unique("eve")).await;
    let (_, _) = eve.call(Method::GET, "/v1/teams", None).await;
    let (mut theirs, _) = open(cookie_of(&eve)).await.unwrap();
    let alone = presence_until(&mut theirs, |v| v["members"].as_array().unwrap().len() == 1).await;
    assert_eq!(
        alone["members"][0]["id"], alone["you"],
        "eve's own team only: {alone}"
    );
    // Another site's page cannot open a socket with alice's cookie (cross-site hijacking).
    let mut forged = url.clone().into_client_request().unwrap();
    forged
        .headers_mut()
        .insert("cookie", cookie_of(&alice).parse().unwrap());
    forged
        .headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    assert!(tokio_tungstenite::connect_async(forged).await.is_err());
    let mut ours = url.clone().into_client_request().unwrap();
    ours.headers_mut()
        .insert("cookie", cookie_of(&alice).parse().unwrap());
    ours.headers_mut()
        .insert("origin", base.trim_end_matches('/').parse().unwrap());
    assert!(tokio_tungstenite::connect_async(ours).await.is_ok());
    let bad = format!("{}/rt/presence?room=../x", base.replace("http://", "ws://"));
    let mut request = bad.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("cookie", cookie_of(&alice).parse().unwrap());
    assert!(tokio_tungstenite::connect_async(request).await.is_err());
}

/// A stand-in GitLab: one project `group/sub/<site>`, branch `main`, hooks captured.
async fn mock_gitlab(site: &str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use axum::extract::{Path, State};
    use axum::routing::{get, post};
    let hooks: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = std::sync::Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let project = {
        let base = base.clone();
        let site = site.to_owned();
        move |Path(p): Path<String>| {
            let base = base.clone();
            let site = site.clone();
            async move {
                // GitLab answers a path in any case with its own spelling.
                if p.eq_ignore_ascii_case(&format!("group/sub/{site}")) || p == "42" {
                    (
                        StatusCode::OK,
                        axum::Json(json!({ "id": 42, "path": site,
                            "namespace": { "full_path": "group/sub" }, "visibility": "private",
                            "default_branch": "main",
                            "web_url": format!("{base}/group/sub/{site}") })),
                    )
                } else {
                    (
                        StatusCode::NOT_FOUND,
                        axum::Json(json!({ "message": "404" })),
                    )
                }
            }
        }
    };
    let app = axum::Router::new()
        .route(
            "/oauth/token",
            post(|| async {
                axum::Json(
                    json!({ "access_token": "glpat-oauth", "refresh_token": "glrt-1",
                                   "expires_in": 7200, "token_type": "Bearer" }),
                )
            }),
        )
        .route(
            "/api/v4/user",
            get(|| async { axum::Json(json!({ "id": 7, "username": "gl-alice" })) }),
        )
        .route("/api/v4/projects/{p}", get(project))
        .route(
            "/api/v4/projects/{p}/repository/branches",
            get(|| async { axum::Json(json!([{ "name": "main" }])) }),
        )
        .route(
            "/api/v4/projects/{p}/repository/branches/{b}",
            get(|| async { axum::Json(json!({ "name": "main", "commit": { "id": "abc123" } })) }),
        )
        .route(
            "/api/v4/projects/{p}/repository/files/{f}",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    axum::Json(json!({ "message": "404" })),
                )
            }),
        )
        .route(
            "/api/v4/projects/{p}/repository/compare",
            get(|| async {
                axum::Json(json!({ "diffs": [
                    { "new_path": "content/a.md", "old_path": "content/a.md", "new_file": true }
                ] }))
            }),
        )
        .route(
            "/api/v4/projects/{p}/hooks",
            post(
                |State(hooks): State<std::sync::Arc<std::sync::Mutex<Vec<Value>>>>,
                 axum::Json(body): axum::Json<Value>| async move {
                    let mut hooks = hooks.lock().unwrap();
                    hooks.push(body);
                    let id = hooks.len();
                    (StatusCode::CREATED, axum::Json(json!({ "id": id })))
                },
            ),
        )
        .route(
            "/api/v4/projects/{p}/hooks/{h}",
            axum::routing::delete(|| async { StatusCode::NO_CONTENT }),
        )
        .with_state(hooks.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, hooks)
}

/// Phase 6: a GitLab repo (nested group) is imported, the platform adds the push hook as the
/// person, and verified pushes become `vcs.push` events like GitHub's. Watches are per team: a
/// second team importing the same project gets its own hook, and each hook speaks for its own team
/// only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gitlab_repos_import_watch_and_push() {
    use sqlx::Row as _;

    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let site = format!("site-{tag}");
    let (gitlab, hooks) = mock_gitlab(&site).await;
    let scratch = std::env::temp_dir().join(format!("one-gitlab-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "vcs-gitlab": { "client_id": "cid", "client_secret": "cs", "url": gitlab } }),
    )
    .await
    else {
        return;
    };
    let pool = app.inspect();
    let mut alice = app.sign_in(&unique("gitlab")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("GitLab {tag}") })),
        )
        .await;
    let account: String = sqlx::query(
        "SELECT account_id FROM one_memberships WHERE workspace_id = $1 AND role = 'owner'",
    )
    .bind(team["id"].as_str().unwrap())
    .fetch_one(pool)
    .await
    .unwrap()
    .get("account_id");

    // Not connected yet: the import says so.
    let url = format!("{gitlab}/group/sub/{site}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/projects/import",
            Some(json!({ "repo_url": url, "name": format!("gl-{tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("not-connected"), "{body}");

    // Connected through OAuth: PKCE, and the state is bound to the browser that started it.
    let (status, to) = alice.redirect("/v1/vcs-gitlab/connect").await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(
        to.starts_with(&format!("{gitlab}/oauth/authorize?")),
        "{to}"
    );
    assert!(to.contains("code_challenge_method=S256"), "{to}");
    let state = to
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("state="))
        .unwrap()
        .to_owned();
    let callback = format!("/v1/vcs-gitlab/callback?code=c0de&state={state}");
    let mut stranger = app.sign_in(&unique("gitlab-stranger")).await;
    let (_, refused) = stranger.redirect(&callback).await;
    assert!(
        refused.contains("error="),
        "another browser cannot finish it: {refused}"
    );
    let (status, done) = alice.redirect(&callback).await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(!done.contains("error="), "{done}");
    let (_, replay) = alice.redirect(&callback).await;
    assert!(
        replay.contains("error="),
        "a finished flow cannot be replayed: {replay}"
    );
    let seal_keys = app
        .assembled
        .composition
        .host
        .resources()
        .get::<std::sync::Arc<ever_one_crypto::Sealer>>()
        .unwrap();
    let (_, status) = alice.call(Method::GET, "/v1/vcs-gitlab/status", None).await;
    assert_eq!(status["connected"]["login"], "gl-alice", "{status}");

    // Imported from a nested group (typed in another case, with `.git`): the project and its
    // watch use GitLab's own spelling; the push hook was added as the person.
    let typed = format!("{gitlab}/Group/Sub/{}.git", site.to_uppercase());
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects/import",
            Some(json!({ "repo_url": typed, "name": format!("gl-{tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    assert_eq!(project["provider"], "gitlab");
    assert_eq!(project["owner"], "group/sub");
    assert_eq!(project["repo"], site.as_str());
    let hook = hooks
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("a hook was added");
    let hook_url = hook["url"].as_str().unwrap().to_owned();
    assert!(hook_url.contains("/v1/hooks/gitlab/"), "{hook_url}");
    assert_eq!(hook["push_events"], true);
    let secret = hook["token"].as_str().unwrap().to_owned();
    let hook_path = hook_url[hook_url.find("/v1/hooks/gitlab/").unwrap()..].to_owned();
    let watched: String = sqlx::query(
        "SELECT path FROM p_vcs_gitlab.watches WHERE workspace_id = $1 AND project_id = 42",
    )
    .bind(team["id"].as_str().unwrap())
    .fetch_one(pool)
    .await
    .unwrap()
    .get("path");
    assert_eq!(watched, format!("group/sub/{site}"), "the canonical path");

    // Pushes: a wrong secret or an unknown watch is refused alike; a right one becomes vcs.push
    // for this team, once per delivery.
    let push = json!({
        "object_kind": "push", "ref": "refs/heads/main", "before": "000", "after": "abc123",
        "project": { "id": 42, "path_with_namespace": format!("group/sub/{site}") },
        "commits": [{ "added": ["content/jobs.md"], "modified": [], "removed": [] }],
        "total_commits_count": 1,
    });
    let deliver_to = |path: String, token: &str, uuid: &str| {
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-gitlab-event", "Push Hook")
            .header("x-gitlab-token", token)
            .header("x-gitlab-event-uuid", uuid)
            .body(Body::from(push.to_string()))
            .unwrap();
        app.assembled.router.clone().oneshot(request)
    };
    assert_eq!(
        deliver_to(
            "/v1/hooks/gitlab/not-a-watch".into(),
            &secret,
            &ulid::Ulid::new().to_string()
        )
        .await
        .unwrap()
        .status(),
        StatusCode::UNAUTHORIZED,
        "an unknown watch looks like a bad secret"
    );
    let deliver = |token: &str, uuid: &str| {
        let request = Request::builder()
            .method(Method::POST)
            .uri(hook_path.as_str())
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-gitlab-event", "Push Hook")
            .header("x-gitlab-token", token)
            .header("x-gitlab-event-uuid", uuid)
            .body(Body::from(push.to_string()))
            .unwrap();
        app.assembled.router.clone().oneshot(request)
    };
    let uuid = ulid::Ulid::new().to_string();
    assert_eq!(
        deliver("wrong", &uuid).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        deliver(&secret, &uuid).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        deliver(&secret, &uuid).await.unwrap().status(),
        StatusCode::OK
    );
    let events: i64 = sqlx::query(
        "SELECT count(*) AS n FROM one_outbox
          WHERE event_type = 'vcs.push' AND data->>'host' = 'gitlab' AND data->>'delivery' = $1",
    )
    .bind(&uuid)
    .fetch_one(pool)
    .await
    .unwrap()
    .get("n");
    assert_eq!(events, 1, "one event per delivery");
    let files: Value = sqlx::query(
        "SELECT data->'files' AS f FROM one_outbox
          WHERE event_type = 'vcs.push' AND data->>'delivery' = $1",
    )
    .bind(&uuid)
    .fetch_one(pool)
    .await
    .unwrap()
    .get("f");
    assert_eq!(files["added"], json!(["content/jobs.md"]));
    let scoped: Option<String> = sqlx::query(
        "SELECT data->>'workspace' AS w FROM one_outbox
          WHERE event_type = 'vcs.push' AND data->>'delivery' = $1",
    )
    .bind(&uuid)
    .fetch_one(pool)
    .await
    .unwrap()
    .get("w");
    assert_eq!(
        scoped.as_deref(),
        team["id"].as_str(),
        "the push names its team"
    );

    // Another team imports the same GitLab project: its own hook, its own member's token.
    let mut bob = app.sign_in(&unique("gitlab-bob")).await;
    let (_, team_b) = bob
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("GitLab B {tag}") })),
        )
        .await;
    let bob_account: String = sqlx::query(
        "SELECT account_id FROM one_memberships WHERE workspace_id = $1 AND role = 'owner'",
    )
    .bind(team_b["id"].as_str().unwrap())
    .fetch_one(pool)
    .await
    .unwrap()
    .get("account_id");
    let bob_sealed = seal_keys
        .seal_str("glpat-bob", &format!("vcs-gitlab:access:{bob_account}"))
        .unwrap();
    sqlx::query(
        "INSERT INTO p_vcs_gitlab.connections (account_id, gitlab_user_id, login, access_token)
         VALUES ($1, '8', 'gl-bob', $2)",
    )
    .bind(&bob_account)
    .bind(&bob_sealed)
    .execute(pool)
    .await
    .unwrap();
    let hooks_before = hooks.lock().unwrap().len();
    let (status, theirs) = bob
        .call(
            Method::POST,
            "/v1/projects/import",
            Some(json!({ "repo_url": url, "name": format!("gl-b-{tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{theirs}");
    assert_eq!(
        hooks.lock().unwrap().len(),
        hooks_before + 1,
        "a hook per team"
    );
    let readers: Vec<String> = sqlx::query(
        "SELECT account_id FROM p_vcs_gitlab.watches
          WHERE project_id = 42 AND workspace_id = ANY($1) ORDER BY workspace_id = $2 DESC",
    )
    .bind(vec![
        team["id"].as_str().unwrap().to_owned(),
        team_b["id"].as_str().unwrap().to_owned(),
    ])
    .bind(team["id"].as_str().unwrap())
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| r.get("account_id"))
    .collect();
    assert_eq!(
        readers,
        [account.clone(), bob_account.clone()],
        "each team reads as its own member"
    );
    // Bob disconnects: nobody else in his team can read the project, so its watch stops.
    let (status, _) = bob
        .call(Method::DELETE, "/v1/vcs-gitlab/connection", None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let left: i64 =
        sqlx::query("SELECT count(*) AS n FROM p_vcs_gitlab.watches WHERE workspace_id = $1")
            .bind(team_b["id"].as_str().unwrap())
            .fetch_one(pool)
            .await
            .unwrap()
            .get("n");
    assert_eq!(left, 0);
    let kept: i64 =
        sqlx::query("SELECT count(*) AS n FROM p_vcs_gitlab.watches WHERE workspace_id = $1")
            .bind(team["id"].as_str().unwrap())
            .fetch_one(pool)
            .await
            .unwrap()
            .get("n");
    assert_eq!(kept, 1, "the other team's watch is untouched");
}

/// R143: every table and column the platform stores is on a reviewed allow-list
/// (`specs/001-platform/residency.txt`). A new column fails this test until the list is
/// updated in the same change, so what is stored (and where personal data could live) is always
/// a reviewed decision. `ONE_RESIDENCY_WRITE=1` rewrites the list from the migrated schema.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn residency_guard_matches_the_allow_list() {
    use sqlx::Row as _;

    let Some(app) = app().await else { return };
    let mut schemas: Vec<String> = crate::composition::migration_sets()
        .iter()
        .map(|s| s.schema.to_owned())
        .filter(|s| s != "core")
        .collect();
    schemas.sort();
    schemas.dedup();
    let rows = sqlx::query(
        // A partition holds its parent's columns: only the parent is listed (day partitions
        // come and go, spec 037 / H16 decision 7).
        "SELECT c.table_schema, c.table_name, c.column_name, c.data_type
           FROM information_schema.columns c
           JOIN pg_namespace n ON n.nspname = c.table_schema
           JOIN pg_class k ON k.relnamespace = n.oid AND k.relname = c.table_name
          WHERE NOT k.relispartition
            AND ((c.table_schema = 'public'
                  AND (c.table_name LIKE 'one\\_%' OR c.table_name LIKE 'ledger\\_%'))
                 OR c.table_schema = ANY($1))
          ORDER BY 1, 2, 3",
    )
    .bind(&schemas)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let mut actual: Vec<String> = rows
        .iter()
        .map(|r| {
            format!(
                "{}.{}.{} {}",
                r.get::<String, _>("table_schema"),
                r.get::<String, _>("table_name"),
                r.get::<String, _>("column_name"),
                r.get::<String, _>("data_type")
            )
        })
        .collect();
    actual.sort();
    // `information_schema` lists only what the connecting role may touch (spec 010).
    assert!(
        actual.iter().any(|c| c.starts_with("p_"))
            && actual.iter().any(|c| c.starts_with("public.")),
        "the guard sees plugin and core tables: {} columns",
        actual.len()
    );
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../specs/001-platform/residency.txt");
    if std::env::var("ONE_RESIDENCY_WRITE").is_ok_and(|v| v == "1") {
        let header = "# R143 data-residency allow-list: every stored table.column and its type.\n\
                      # Regenerate with ONE_RESIDENCY_WRITE=1 cargo test residency_guard, and review\n\
                      # each new line: what is stored, whether it is personal data, where it lives.\n";
        std::fs::write(&path, format!("{header}{}\n", actual.join("\n"))).unwrap();
        return;
    }
    let listed: Vec<String> = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(str::to_owned)
        .collect();
    let unlisted: Vec<&String> = actual.iter().filter(|c| !listed.contains(c)).collect();
    let gone: Vec<&String> = listed.iter().filter(|c| !actual.contains(c)).collect();
    assert!(
        unlisted.is_empty() && gone.is_empty(),
        "the stored schema differs from the residency allow-list (R143).\n\
         not listed: {unlisted:#?}\nlisted but gone: {gone:#?}\n\
         Review, then regenerate with ONE_RESIDENCY_WRITE=1."
    );
}

/// Spec 007 T3: captured mail (it holds sign-in links) answers only this machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_capture_answers_only_this_machine() {
    use axum::extract::connect_info::MockConnectInfo;

    let Some(app) = app().await else { return };
    let ask = |peer: std::net::IpAddr| {
        app.assembled
            .router
            .clone()
            .layer(MockConnectInfo(std::net::SocketAddr::from((peer, 40_000))))
            .oneshot(
                Request::builder()
                    .uri("/v1/mail/captured?limit=1")
                    .body(Body::empty())
                    .unwrap(),
            )
    };
    let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
    assert_eq!(ask(ip("127.0.0.1")).await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        ask(ip("::ffff:127.0.0.1")).await.unwrap().status(),
        StatusCode::OK,
        "IPv4 loopback on a dual-stack bind"
    );
    assert_eq!(
        ask(ip("10.0.0.7")).await.unwrap().status(),
        StatusCode::NOT_FOUND,
        "another machine"
    );
}

/// The development mail preview: every plugin's mail, rendered with sample data, on loopback
/// installations only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_previews_render_on_development_installations() {
    let Some(app) = app().await else { return };
    let mut someone = app.client();
    for name in ["auth.sign-in", "teams.invitation"] {
        let (status, _) = someone
            .call(Method::GET, &format!("/v1/mail/previews/{name}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{name}");
    }
    let (status, _) = someone
        .call(Method::GET, "/v1/mail/previews/nope", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Spec 006 decision 8: elevated staff grant prepaid credit (once per key) and hold a team; a held
/// team's gates refuse new work until the hold is released. Others never see these routes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staff_grant_credit_and_hold_a_team() {
    use ever_one_billing_api::{BillingGates, GatedWork};
    use sqlx::Row as _;

    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let pool = app.inspect();
    let mut ada = app.sign_in(&unique("held")).await;
    let (_, team) = ada
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Held {tag}") })),
        )
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();
    let ws: ever_one_core::WorkspaceId = team_id.parse().unwrap();
    let detail = format!("/v1/billing/admin/{team_id}");
    let (status, _) = ada.call(Method::GET, &detail, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "not staff: the route does not exist"
    );

    // Sam is staff with every scope, and steps up with TOTP.
    let mut sam = app.sign_in(&unique("staff")).await;
    let (_, me) = sam.call(Method::GET, "/v1/auth/me", None).await;
    let sam_account = me["account"]["id"].as_str().unwrap().to_owned();
    sqlx::query(
        "INSERT INTO p_admin.staff (account_id, scopes, created_by) VALUES ($1, $2, 'e2e')",
    )
    .bind(&sam_account)
    .bind(ever_one_plugin_admin::SCOPES.map(str::to_owned).to_vec())
    .execute(pool)
    .await
    .unwrap();
    let (status, _) = sam.call(Method::GET, &detail, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "step up first");
    let (_, enrolled) = sam
        .call(Method::POST, "/v1/admin/totp/enroll", Some(json!({})))
        .await;
    let secret =
        ever_one_plugin_admin::totp::base32_decode(enrolled["secret"].as_str().unwrap()).unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let code = ever_one_plugin_admin::totp::code_at(&secret, now / 30, 6);
    let (status, elevated) = sam
        .call(
            Method::POST,
            "/v1/admin/totp/confirm",
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{elevated}");

    // Credit: granted once per key, through the ledger, audited.
    let grant = json!({ "amount_minor": 2500, "reason": "goodwill", "key": format!("g-{tag}") });
    let path = format!("{detail}/credit");
    let (status, first) = sam.call(Method::POST, &path, Some(grant.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(first["credit_minor"], 2500);
    let (status, again) = sam.call(Method::POST, &path, Some(grant)).await;
    assert_eq!(status, StatusCode::OK, "a retry grants once: {again}");
    assert_eq!(again["entry"], first["entry"]);
    assert_eq!(again["credit_minor"], 2500);
    let (status, _) = sam
        .call(
            Method::POST,
            &path,
            Some(json!({ "amount_minor": 2_000_000, "reason": "x", "key": format!("big-{tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "over the per-grant limit");
    let (status, second_grant) = sam
        .call(
            Method::POST,
            &path,
            Some(json!({ "amount_minor": 9_900, "reason": "goodwill", "key": format!("g-{tag}") })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a key reused for another amount: {second_grant}"
    );
    let (status, seen) = sam.call(Method::GET, &detail, None).await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["credit_minor"], 2500);
    assert_eq!(seen["grants"].as_array().unwrap().len(), 1, "{seen}");
    assert_eq!(seen["hold"], Value::Null);

    // A hold stops new work; releasing it restores the team.
    let gates = app
        .assembled
        .composition
        .host
        .resources()
        .get::<BillingGates>()
        .unwrap();
    assert!(gates.check(ws, GatedWork::TaskStart).await.is_ok());
    let (status, _) = sam
        .call(
            Method::PUT,
            &format!("{detail}/hold"),
            Some(json!({ "reason": "abuse report #1" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    for work in [
        GatedWork::TaskStart,
        GatedWork::ConsoleStart,
        GatedWork::AiCall,
    ] {
        let refused = gates.check(ws, work).await.unwrap_err();
        assert!(refused.to_string().contains("on hold"), "{refused}");
    }
    // Only starts are held: whether existing servers may keep running and be metered is a plan
    // question, never answered "on hold" (a hold must not get servers removed or usage dropped).
    for work in [
        GatedWork::ManagedServer,
        GatedWork::ByoMeter,
        GatedWork::ByoCloud,
    ] {
        if let Err(e) = gates.check(ws, work).await {
            assert!(!e.to_string().contains("on hold"), "{e}");
        }
    }
    let (_, held) = sam.call(Method::GET, &detail, None).await;
    assert_eq!(held["hold"]["reason"], "abuse report #1");
    // Enough to explain a charge (spec 013): this period's lines, builders and clusters.
    assert_eq!(held["lines"].as_array().unwrap().len(), 7, "{held}");
    assert_eq!(held["builders"]["count"], 1, "{held}");
    assert_eq!(held["builders"]["active_minutes"], 0);
    assert_eq!(held["clusters"], json!([]));
    assert_eq!(held["unreported"], 0);
    assert_eq!(held["refused"], 0);
    assert!(held["period"]["start"].is_string(), "{held}");
    let (status, overview) = ada.call(Method::GET, "/v1/billing", None).await;
    assert_eq!(status, StatusCode::OK, "reading still works: {overview}");
    let (status, _) = sam
        .call(Method::DELETE, &format!("{detail}/hold"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(gates.check(ws, GatedWork::TaskStart).await.is_ok());
    let actions: Vec<String> = sqlx::query(
        "SELECT action FROM one_audit WHERE target = $1 AND action LIKE 'admin.%' ORDER BY at",
    )
    .bind(format!("workspace:{team_id}"))
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| r.get("action"))
    .collect();
    assert_eq!(
        actions,
        [
            "admin.credit_granted",
            "admin.hold_set",
            "admin.hold_released"
        ]
    );
    // R133: the hold keeps the staff member's reason and the request that lifts it.
    let (reason, undo): (Option<String>, Option<Value>) = sqlx::query_as(
        "SELECT reason, undo FROM one_audit WHERE action = 'admin.hold_set' AND target = $1",
    )
    .bind(format!("workspace:{team_id}"))
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(reason.is_some_and(|r| !r.is_empty()));
    assert_eq!(undo.unwrap()["method"], "DELETE");
}

/// R20: the hosts listing says, per Git host, whether the person is connected and whether a grant
/// needs renewing (the landing page asks for either before anything else).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_hosts_say_whether_to_connect_or_reconnect() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("hosts")).await;
    let (status, hosts) = alice.call(Method::GET, "/v1/projects/hosts", None).await;
    assert_eq!(status, StatusCode::OK, "{hosts}");
    let fake = hosts
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "fake")
        .unwrap_or_else(|| panic!("{hosts}"));
    assert_eq!(fake["connected"], true, "{fake}");
    assert_eq!(fake["reconnect"], false, "{fake}");
}

/// R45, R41: a team's defaults (render kit, deploy target, visibility) are admin-set tokens that
/// projects fall back to — project → workspace → built-in, each shown with its source — and live
/// in the registry's `ever.yml`, where Git wins on read-back. A new project records its seed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_defaults_and_project_seeds() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("defaults")).await;
    let (_, _) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Defaults {tag}") })),
        )
        .await;
    let (status, d) = alice.call(Method::GET, "/v1/projects/defaults", None).await;
    assert_eq!(status, StatusCode::OK, "{d}");
    assert_eq!(d["builtIn"]["renderer"], "solid");
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/projects/defaults",
            Some(json!({ "renderer": "kit-html", "visibility": "public" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = alice
        .call(
            Method::PUT,
            "/v1/projects/defaults",
            Some(json!({ "renderer": "not a token" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "tokens only");

    // A project created without a visibility takes the team's; its seed is recorded.
    let name = format!("dflt-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake",
                         "seed": { "kind": "prompt", "prompt": "A jobs board for Lisbon" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    assert_eq!(project["visibility"], "public", "the team's default");
    assert_eq!(project["seeded_from"], "prompt");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (_, detail) = alice
        .call(Method::GET, &format!("/v1/projects/{slug}"), None)
        .await;
    assert_eq!(
        detail["effective"]["renderer"]["value"], "kit-html",
        "{detail}"
    );
    assert_eq!(detail["effective"]["renderer"]["source"], "workspace");
    assert_eq!(detail["effective"]["deployTarget"]["source"], "built-in");

    // In Git: a registry sync writes them to the workspace ever.yml, and Git wins on read-back.
    let registry_repo = format!("dreg-{tag}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/projects/registry",
            Some(json!({ "provider": "fake", "repo": registry_repo, "create": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let file = fake_file(&app, &registry_repo, "ever.yml")
        .await
        .unwrap_or_default();
    assert!(file.contains("renderer: kit-html"), "{file}");
    let edited = file.replace("renderer: kit-html", "renderer: solid-pro");
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/vcs-fake/push")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "owner": "fake-user", "repo": registry_repo,
                            "files": { "ever.yml": edited } })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut renderer = Value::Null;
    for _ in 0..looks(50) {
        app.drain_consumers().await;
        let (_, d) = alice.call(Method::GET, "/v1/projects/defaults", None).await;
        renderer = d["defaults"]["renderer"].clone();
        if renderer == "solid-pro" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(renderer, "solid-pro", "Git wins");

    // Clearing one default removes it from Git too (and a read-back does not bring it back).
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/projects/defaults",
            Some(json!({ "visibility": "public" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let file = fake_file(&app, &registry_repo, "ever.yml")
        .await
        .unwrap_or_default();
    assert!(!file.contains("renderer"), "cleared in Git: {file}");
    assert!(file.contains("visibility: public"), "{file}");
    for _ in 0..20 {
        app.drain_consumers().await;
    }
    let (_, d) = alice.call(Method::GET, "/v1/projects/defaults", None).await;
    assert!(d["defaults"]["renderer"].is_null(), "{d}");
    assert_eq!(d["defaults"]["visibility"], "public");

    // Connecting an existing registry whose ever.yml has no defaults keeps the team's.
    let mut bob = app.sign_in(&unique("defaults-b")).await;
    let (_, _) = bob
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Defaults B {tag}") })),
        )
        .await;
    let (status, _) = bob
        .call(
            Method::PUT,
            "/v1/projects/defaults",
            Some(json!({ "deployTarget": "vercel" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let existing = format!("dreg-b-{tag}");
    let fake = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_vcs_api::VcsProviders>()
        .unwrap()
        .get("fake")
        .unwrap();
    fake.create_repo("", "fake-user", &existing, true)
        .await
        .unwrap();
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/vcs-fake/push")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "owner": "fake-user", "repo": existing,
                            "files": { "ever.yml": "team: someone
" } })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/projects/registry",
            Some(json!({ "provider": "fake", "owner": "fake-user", "repo": existing })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, d) = bob.call(Method::GET, "/v1/projects/defaults", None).await;
    assert_eq!(d["defaults"]["deployTarget"], "vercel", "kept: {d}");
    let file = fake_file(&app, &existing, "ever.yml")
        .await
        .unwrap_or_default();
    assert!(
        file.contains("deployTarget: vercel"),
        "written by the sync: {file}"
    );
}

/// R52: a late delivery of an older commit (already in the rendered commit's history) is ignored,
/// so the rendered commit never moves back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_older_push_never_moves_the_render_back() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("late")).await;
    let (_, _) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Late {tag}") })),
        )
        .await;
    let name = format!("late-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let repo = project["repo"].as_str().unwrap().to_owned();
    let post = |path: &'static str, body: Value| {
        app.assembled.router.clone().oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let head_of = |response: axum::response::Response| async move {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&bytes).unwrap()["head"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    // c1 is committed but its webhook is late; c2 arrives first.
    let c1 = head_of(
        post(
            "/v1/vcs-fake/push",
            json!({ "owner": "fake-user", "repo": repo, "deliver": false,
                    "files": { "content/a.md": "one" } }),
        )
        .await
        .unwrap(),
    )
    .await;
    let c2 = head_of(
        post(
            "/v1/vcs-fake/push",
            json!({ "owner": "fake-user", "repo": repo, "files": { "content/a.md": "two" } }),
        )
        .await
        .unwrap(),
    )
    .await;
    let rendered = || {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT last_rendered_sha FROM p_projects.watches WHERE project_id = $1",
        )
        .bind(project["id"].as_str().unwrap().to_owned())
        .fetch_one(pool)
    };
    let mut now = None;
    for _ in 0..looks(50) {
        app.drain_consumers().await;
        now = rendered().await.unwrap();
        if now.as_deref() == Some(c2.as_str()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(now.as_deref(), Some(c2.as_str()), "c2 rendered");
    // Now c1's webhook arrives.
    let response = post(
        "/v1/vcs-fake/redeliver",
        json!({ "owner": "fake-user", "repo": repo, "sha": c1 }),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut outcome = None;
    for _ in 0..looks(50) {
        app.drain_consumers().await;
        outcome = sqlx::query_scalar::<_, String>(
            "SELECT e.outcome FROM p_projects.rerender_events e
               JOIN p_projects.watches w ON w.id = e.watch_id
              WHERE w.project_id = $1 AND e.sha = $2",
        )
        .bind(project["id"].as_str().unwrap())
        .bind(&c1)
        .fetch_optional(pool)
        .await
        .unwrap();
        if outcome.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(outcome.as_deref(), Some("ignored"));
    assert_eq!(
        rendered().await.unwrap().as_deref(),
        Some(c2.as_str()),
        "the render never moved back"
    );
}

/// R133: a reversible change records the request that reverses it, and replaying that request
/// reverses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reversible_changes_record_their_undo() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("undo")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Undo {tag}") })),
        )
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();
    let name = format!("undo-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/projects/{slug}/disconnect"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "archived");
    let undo: Value = sqlx::query_scalar(
        "SELECT undo FROM one_audit
          WHERE workspace_id = $1 AND action = 'project.disconnected' ORDER BY at DESC LIMIT 1",
    )
    .bind(&team_id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(undo["method"], "POST", "{undo}");
    let (status, body) = alice
        .call(Method::POST, undo["path"].as_str().unwrap(), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "active", "the undo reversed it");
}

/// R53, R140: the GitHub App's webhook over HTTP at the platform path and its alias: a bad
/// signature is 400, a ping is answered, a verified push becomes `vcs.push` once per delivery, a
/// tag push is acknowledged and ignored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_webhook_paths_verify_and_dedupe() {
    use sqlx::Row as _;

    let scratch = std::env::temp_dir().join(format!("one-ghhook-{}", ulid::Ulid::new()));
    let secret = "whsec-e2e";
    let Some(app) = served_app(
        &scratch,
        json!({ "vcs-github": { "client_id": "cid", "client_secret": "cs", "webhook_secret": secret } }),
    )
    .await
    else {
        return;
    };
    let pool = app.inspect();
    let send =
        |path: &'static str, event: &'static str, body: Value, delivery: String, sign: bool| {
            let raw = body.to_string();
            let signature = if sign {
                format!(
                    "sha256={}",
                    ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), raw.as_bytes())
                )
            } else {
                "sha256=00".into()
            };
            let request = Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-github-event", event)
                .header("x-github-delivery", delivery)
                .header("x-hub-signature-256", signature)
                .body(Body::from(raw))
                .unwrap();
            app.assembled.router.clone().oneshot(request)
        };
    let id = || ulid::Ulid::new().to_string();
    let ping = json!({ "zen": "Keep it logically awesome." });
    assert_eq!(
        send("/v1/hooks/github", "ping", ping.clone(), id(), false)
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST,
        "unverifiable"
    );
    for path in ["/v1/hooks/github", "/api/webhooks/data-repo"] {
        assert_eq!(
            send(path, "ping", ping.clone(), id(), true)
                .await
                .unwrap()
                .status(),
            StatusCode::OK,
            "{path}"
        );
    }
    let delivery = id();
    let push = json!({
        "ref": "refs/heads/main", "before": "000", "after": "abc",
        "installation": { "id": 42 },
        "repository": { "name": "site", "owner": { "login": format!("o-{delivery}") } },
        "commits": [{ "added": ["content/a.md"], "modified": [], "removed": [] }],
    });
    for _ in 0..2 {
        assert_eq!(
            send(
                "/api/webhooks/data-repo",
                "push",
                push.clone(),
                delivery.clone(),
                true
            )
            .await
            .unwrap()
            .status(),
            StatusCode::OK
        );
    }
    let events: i64 = sqlx::query(
        "SELECT count(*) AS n FROM one_outbox
          WHERE event_type = 'vcs.push' AND data->>'host' = 'github' AND data->>'delivery' = $1",
    )
    .bind(&delivery)
    .fetch_one(pool)
    .await
    .unwrap()
    .get("n");
    assert_eq!(events, 1, "one event per delivery");
    let tag = json!({ "ref": "refs/tags/v1", "repository": { "name": "site", "owner": { "login": "o" } } });
    let tag_delivery = id();
    assert_eq!(
        send("/v1/hooks/github", "push", tag, tag_delivery.clone(), true)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let tagged: i64 = sqlx::query(
        "SELECT count(*) AS n FROM one_outbox WHERE event_type = 'vcs.push' AND data->>'delivery' = $1",
    )
    .bind(&tag_delivery)
    .fetch_one(pool)
    .await
    .unwrap()
    .get("n");
    assert_eq!(tagged, 0, "a tag push is acknowledged and ignored");
}

/// R4: no lapse path touches Git. Past due, a spend-cap pause, cancellation, an App uninstall and
/// deleting the team change platform rows only: the repository stays, at the same commit, and
/// (until the team is deleted) the project stays readable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lapse_paths_never_touch_the_repository() {
    use ever_one_billing_api::{BillingGates, GatedWork, Meter, Metering, UsageEvent};
    use ever_one_vcs_api::{INSTALLATION_EVENT, InstallationChange, RepoRef, VcsProviders};
    use sqlx::Row as _;

    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let pool = app.inspect();
    let resources = app.assembled.composition.host.resources();
    let (metering, gates) = (
        resources.get::<Metering>().unwrap(),
        resources.get::<BillingGates>().unwrap(),
    );
    let fake = resources
        .get::<VcsProviders>()
        .unwrap()
        .get("fake")
        .unwrap();
    let mut owner = app.sign_in(&unique("lapse")).await;
    let (_, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Lapse {tag}") })),
        )
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();
    let ws: ever_one_core::WorkspaceId = team_id.parse().unwrap();
    let name = format!("lapse-{tag}");
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let repo = RepoRef {
        host: "fake".into(),
        owner: project["owner"].as_str().unwrap().to_owned(),
        repo: project["repo"].as_str().unwrap().to_owned(),
    };
    let head = fake.watch_head(ws, &repo, "main").await.unwrap();
    assert!(head.is_some(), "the repo has a commit");
    let intact = |stage: &'static str| {
        let (fake, repo, head) = (fake.clone(), repo.clone(), head.clone());
        async move {
            assert!(
                fake.repo("", &repo).await.unwrap().is_some(),
                "{stage}: the repository is gone"
            );
            assert_eq!(
                fake.watch_head(ws, &repo, "main").await.unwrap(),
                head,
                "{stage}: the repository moved"
            );
        }
    };

    // Past due keeps full access (R35) and Git as it was.
    sqlx::query("UPDATE p_billing.accounts SET status = 'past_due' WHERE workspace_id = $1")
        .bind(&team_id)
        .execute(pool)
        .await
        .unwrap();
    assert!(gates.check(ws, GatedWork::TaskStart).await.is_ok(), "R35");
    intact("past due").await;
    sqlx::query("UPDATE p_billing.accounts SET status = 'none' WHERE workspace_id = $1")
        .bind(&team_id)
        .execute(pool)
        .await
        .unwrap();

    // A spend-cap pause stops new work, not reads or Git.
    metering
        .record(UsageEvent::now(
            ws,
            Meter::RunnerSeconds,
            100_000,
            "test",
            &format!("{tag}-cap"),
        ))
        .await
        .unwrap();
    billing_until(&app, &mut owner, |b| b["standing"] == "paused_by_cap").await;
    assert!(gates.check(ws, GatedWork::TaskStart).await.is_err());
    let (status, _) = owner
        .call(Method::GET, &format!("/v1/projects/{name}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "reads keep working while paused");
    intact("spend-cap pause").await;

    // Cancelling a subscription falls back to Hobby (R126).
    let (status, c) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    pay(&mut owner, c["url"].as_str().unwrap()).await;
    billing_until(&app, &mut owner, |b| b["plan"]["key"] == "pro").await;
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/billing/cancel",
            Some(json!({ "at_period_end": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    billing_until(&app, &mut owner, |b| b["status"] == "canceled").await;
    intact("cancellation").await;

    // The App is uninstalled: the watch says so honestly (R55); Git is untouched.
    let installation = format!("e2e-{tag}");
    sqlx::query("UPDATE p_projects.watches SET installation = $2 WHERE project_id = $1")
        .bind(project["id"].as_str().unwrap())
        .bind(&installation)
        .execute(pool)
        .await
        .unwrap();
    let change = InstallationChange {
        host: "fake".into(),
        installation: installation.clone(),
        action: "deleted".into(),
        repos: Vec::new(),
    };
    let mut tx = pool.begin().await.unwrap();
    ever_one_db::OutboxWriter::append(
        &mut tx,
        &ever_one_core::PendingEvent::new(
            "vcs:fake",
            INSTALLATION_EVENT,
            serde_json::to_value(&change).unwrap(),
        ),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let mut watch = String::new();
    for _ in 0..looks(50) {
        app.drain_consumers().await;
        watch = sqlx::query("SELECT status FROM p_projects.watches WHERE project_id = $1")
            .bind(project["id"].as_str().unwrap())
            .fetch_one(pool)
            .await
            .unwrap()
            .get("status");
        if watch == "uninstalled" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(watch, "uninstalled");
    intact("App uninstall").await;

    // Deleting the team removes platform rows; the repository is the team's and stays.
    let (status, body) = owner
        .call(Method::DELETE, &format!("/v1/teams/{team_id}"), None)
        .await;
    assert!(status.is_success(), "{status}: {body}");
    intact("team deletion").await;
}

async fn project_status(pool: &sqlx::PgPool, id: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM p_projects.projects WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Runs the pointer check on project `id` alone, here and now (never another app's job).
async fn check_pointer_now(app: &App, id: &str) {
    let outcome = app
        .jobs
        .handler("projects.pointers")
        .unwrap()
        .run(json!({ "project": id }))
        .await;
    assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
}

/// R42: a pointer whose repository was deleted is found by the pointer check, with nobody
/// pressing "check": after two misses in a row the project dangles and its watch stops, and both
/// come back with the repository. A project dangling for another reason is left as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dangling_pointer_is_found_without_anyone_asking() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("pointer")).await;
    let (_, _) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Pointer {tag}") })),
        )
        .await;
    let name = format!("pointer-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let id = project["id"].as_str().unwrap().to_owned();
    let (owner, repo) = (
        project["owner"].as_str().unwrap().to_owned(),
        project["repo"].as_str().unwrap().to_owned(),
    );
    let misses = || async {
        sqlx::query_scalar::<_, i32>("SELECT pointer_misses FROM p_projects.projects WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    let watch = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM p_projects.watches WHERE project_id = $1 LIMIT 1",
        )
        .bind(&id)
        .fetch_optional(pool)
        .await
        .unwrap()
    };
    check_pointer_now(&app, &id).await;
    assert_eq!(
        project_status(pool, &id).await,
        "active",
        "the repository is there"
    );
    assert_eq!(misses().await, 0);

    let (status, body) = app
        .client()
        .call(
            Method::POST,
            "/v1/vcs-fake/forget",
            Some(json!({ "owner": owner, "repo": repo })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["forgotten"], true, "{body}");
    check_pointer_now(&app, &id).await;
    assert_eq!(
        project_status(pool, &id).await,
        "active",
        "one miss is not enough"
    );
    assert_eq!(misses().await, 1);
    check_pointer_now(&app, &id).await;
    assert_eq!(
        project_status(pool, &id).await,
        "dangling",
        "deleted on the host"
    );
    let (_, shown) = alice
        .call(Method::GET, &format!("/v1/projects/{name}"), None)
        .await;
    assert_eq!(shown["status"], "dangling", "{shown}");
    if let Some(w) = watch().await {
        assert_eq!(w, "suspended", "its watch stops reading");
    }
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'project.dangling' AND target = $1",
    )
    .bind(format!("project:{id}"))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 1, "the change is audited");

    let fake = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_vcs_api::VcsProviders>()
        .unwrap()
        .get("fake")
        .unwrap();
    fake.create_repo("", &owner, &repo, true).await.unwrap();
    check_pointer_now(&app, &id).await;
    assert_eq!(
        project_status(pool, &id).await,
        "active",
        "the repository came back"
    );
    if let Some(w) = watch().await {
        assert_eq!(w, "active");
    }

    // Dangling for another reason (its registry entry removed in Git): left as it is.
    sqlx::query("UPDATE p_projects.projects SET status = 'dangling' WHERE id = $1")
        .bind(&id)
        .execute(pool)
        .await
        .unwrap();
    check_pointer_now(&app, &id).await;
    assert_eq!(
        project_status(pool, &id).await,
        "dangling",
        "not the check's to bring back"
    );
}

/// R1, R9: Git is canonical. A project that local `0 ui` writes into the team's registry appears
/// here, follows its entry when `dataRepo` changes, dangles (never deleted) when the entry goes,
/// and comes back with it.
///
/// A push's read-back is the work of one consumer, `projects.watch`. After each push the test drains
/// that consumer alone ([`App::drain_consumer`]), which returns once the push has been handled, and
/// then reads the outcome once. Draining this one consumer keeps the test from running the others'
/// backlog, which in a full run is every parallel test's events. A read-back that fails is only
/// logged (the reconciler retries it), so the checks show which read-backs ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registry_entries_written_in_git_are_mirrored() {
    use ever_one_vcs_api::VcsProviders;
    /// The consumer that reads a team's registry back from Git on a push to it.
    const MIRROR: &str = "projects.watch";

    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("mirror")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Mirror {tag}") })),
        )
        .await;
    let registry_repo = format!("reg-{tag}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/projects/registry",
            Some(json!({ "provider": "fake", "repo": registry_repo, "create": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let fake = app
        .assembled
        .composition
        .host
        .resources()
        .get::<VcsProviders>()
        .unwrap()
        .get("fake")
        .unwrap();
    let (first, second) = (format!("data-a-{tag}"), format!("data-b-{tag}"));
    for repo in [&first, &second] {
        fake.create_repo("", "fake-user", repo, true).await.unwrap();
    }
    let slug = format!("zero-{tag}");
    // Written by `0 ui` (Zero's format), not by the platform.
    let entry = |repo: &str| {
        format!(
            "name: {slug}
dataRepo:
  host: fake
  owner: fake-user
  repo: {repo}
setup:
  seededFrom: import
"
        )
    };
    let push = |content: Option<String>| {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1/vcs-fake/push")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "owner": "fake-user", "repo": registry_repo,
                        "files": { format!("projects/{slug}.yml"): content } })
                .to_string(),
            ))
            .unwrap();
        app.assembled.router.clone().oneshot(request)
    };
    assert_eq!(
        push(Some(entry(&first))).await.unwrap().status(),
        StatusCode::OK
    );
    app.drain_consumer(MIRROR).await;
    let (status, seen) = alice
        .call(Method::GET, &format!("/v1/projects/{slug}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "mirrored from Git: {seen}");
    assert_eq!(seen["repo"], first.as_str(), "mirrored from Git: {seen}");
    assert_eq!(seen["seeded_from"], "registry", "{seen}");
    assert_eq!(seen["registry_committed"], true, "{seen}");

    // An entry naming a repo no member can see is never mirrored (the watch credential could
    // read repos the team cannot).
    let ghost = format!("ghost-{tag}");
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/vcs-fake/push")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "owner": "fake-user", "repo": registry_repo,
                    "files": { format!("projects/{ghost}.yml"): format!(
                        "name: {ghost}
dataRepo:
  host: fake
  owner: someone-else
  repo: private-{tag}
"
                    ) } })
            .to_string(),
        ))
        .unwrap();
    assert_eq!(
        app.assembled
            .router
            .clone()
            .oneshot(request)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // The push has been handled. A 404 alone would also follow a read-back that failed before the
    // rule ran, so the audit shows that the rule judged the entry at this HEAD and refused it.
    app.drain_consumer(MIRROR).await;
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/projects/{ghost}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "not mirrored");
    let refusals: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit
          WHERE action = 'registry.entry_invalid' AND target = $1
            AND data->>'reason' = 'no member of this team can see that repository'",
    )
    .bind(format!("registry:projects/{ghost}.yml"))
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(
        refusals >= 1,
        "the read-back refused the entry: {refusals} rows"
    );

    // Re-pointed in Git: the project follows (Git wins).
    assert_eq!(
        push(Some(entry(&second))).await.unwrap().status(),
        StatusCode::OK
    );
    app.drain_consumer(MIRROR).await;
    let (_, body) = alice
        .call(Method::GET, &format!("/v1/projects/{slug}"), None)
        .await;
    assert_eq!(body["repo"], second.as_str(), "re-pointed from Git: {body}");
    // The re-point shows that this read-back ran, on a tree that still holds the ghost's entry (a
    // push changes only the files it lists), so the rule judged that entry again.
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/projects/{ghost}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "still not mirrored");

    // Removed in Git: dangling, never deleted; restored when the entry returns.
    for (content, want) in [(None, "dangling"), (Some(entry(&second)), "active")] {
        assert_eq!(push(content).await.unwrap().status(), StatusCode::OK);
        app.drain_consumer(MIRROR).await;
        let (_, body) = alice
            .call(Method::GET, &format!("/v1/projects/{slug}"), None)
            .await;
        assert_eq!(body["status"], want, "{body}");
    }
    assert!(
        fake.repo(
            "",
            &ever_one_vcs_api::RepoRef {
                host: "fake".into(),
                owner: "fake-user".into(),
                repo: second.clone(),
            }
        )
        .await
        .unwrap()
        .is_some(),
        "the data repo is untouched"
    );

    // A tombstone (a deleted project whose entry could not be removed then) hides its entry from
    // the read-back; the next registry sync removes the entry and forgets the tombstone.
    let pool = app.inspect();
    let workspace = team["id"].as_str().unwrap();
    let tombstones = |slug: String| {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM p_projects.tombstones WHERE workspace_id = $1 AND slug = $2",
        )
        .bind(workspace.to_owned())
        .bind(slug)
        .fetch_one(pool)
    };
    let buried = format!("buried-{tag}");
    sqlx::query("INSERT INTO p_projects.tombstones (workspace_id, slug) VALUES ($1, $2)")
        .bind(workspace)
        .bind(&buried)
        .execute(pool)
        .await
        .unwrap();
    // Both entries name fresh repos a member can see, in one commit: the control is mirrored,
    // so the read-back ran, and only the tombstone keeps the other out.
    let control = format!("control-{tag}");
    let (buried_repo, control_repo) = (format!("data-c-{tag}"), format!("data-d-{tag}"));
    for repo in [&buried_repo, &control_repo] {
        fake.create_repo("", "fake-user", repo, true).await.unwrap();
    }
    let named = |name: &str, repo: &str| {
        format!("name: {name}\ndataRepo:\n  host: fake\n  owner: fake-user\n  repo: {repo}\n")
    };
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/vcs-fake/push")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "owner": "fake-user", "repo": registry_repo, "files": {
                format!("projects/{buried}.yml"): named(&buried, &buried_repo),
                format!("projects/{control}.yml"): named(&control, &control_repo),
            } })
            .to_string(),
        ))
        .unwrap();
    assert_eq!(
        app.assembled
            .router
            .clone()
            .oneshot(request)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    app.drain_consumer(MIRROR).await;
    let (mirrored, body) = alice
        .call(Method::GET, &format!("/v1/projects/{control}"), None)
        .await;
    assert_eq!(mirrored, StatusCode::OK, "the read-back ran: {body}");
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/projects/{buried}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a tombstone hides its entry");
    let (status, body) = alice
        .call(Method::POST, "/v1/projects/registry/sync", Some(json!({})))
        .await;
    assert!(status.is_success(), "{status} {body}");
    let registry = ever_one_vcs_api::RepoRef {
        host: "fake".into(),
        owner: "fake-user".into(),
        repo: registry_repo.clone(),
    };
    assert!(
        fake.read_file("", &registry, &format!("projects/{buried}.yml"), "main")
            .await
            .unwrap()
            .is_none(),
        "the sync removed the entry"
    );
    assert_eq!(
        tombstones(buried).await.unwrap(),
        0,
        "and forgot the tombstone"
    );

    // A new project taking a tombstoned slug clears it (its own entry replaces the old one).
    let reused = format!("reused-{tag}");
    sqlx::query("INSERT INTO p_projects.tombstones (workspace_id, slug) VALUES ($1, $2)")
        .bind(workspace)
        .bind(&reused)
        .execute(pool)
        .await
        .unwrap();
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": reused, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    assert_eq!(project["slug"], reused.as_str());
    assert_eq!(tombstones(reused).await.unwrap(), 0);
}

/// R24, R120: requiring SSO is an Enterprise feature; turning it off never needs a plan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requiring_sso_needs_the_enterprise_plan() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("sso")).await;
    let (_, team) = alice
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Single" })))
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team_id}/sso"),
            Some(json!({ "provider": "rauthy" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("Enterprise"),
        "{body}"
    );
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team_id}/sso"),
            Some(json!({ "provider": null })),
        )
        .await;
    assert!(status.is_success(), "turning it off: {status} {body}");
    // On Enterprise the plan no longer refuses it: the next check (a configured provider) does.
    sqlx::query(
        "INSERT INTO p_billing.accounts (workspace_id, plan, status, period_start, period_end)
         VALUES ($1, 'enterprise', 'active', now(), now() + interval '30 days')
         ON CONFLICT (workspace_id) DO UPDATE SET plan = 'enterprise', status = 'active'",
    )
    .bind(&team_id)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team_id}/sso"),
            Some(json!({ "provider": "no-such-provider" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // A team's own identity provider is set on its single sign-on page, never here (spec 011).
    let (status, sso) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team_id}/sso"),
            Some(json!({ "provider": format!("sso:{}", ulid::Ulid::new()) })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{sso}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("not a configured sign-in provider"),
        "{body}"
    );
}

/// Spec 007 T10: step-up locks after five wrong codes in a row, counted atomically, so even a right
/// code is refused until the lock passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staff_step_up_locks_after_five_wrong_codes() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let mut sam = app.sign_in(&unique("lockout")).await;
    let (_, me) = sam.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    sqlx::query(
        "INSERT INTO p_admin.staff (account_id, scopes, created_by) VALUES ($1, $2, 'e2e')",
    )
    .bind(&account)
    .bind(vec!["admin:read"])
    .execute(pool)
    .await
    .unwrap();
    let (_, enrolled) = sam
        .call(Method::POST, "/v1/admin/totp/enroll", Some(json!({})))
        .await;
    let secret =
        ever_one_plugin_admin::totp::base32_decode(enrolled["secret"].as_str().unwrap()).unwrap();
    let code = || {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        ever_one_plugin_admin::totp::code_at(&secret, now / 30, 6)
    };
    let (status, body) = sam
        .call(
            Method::POST,
            "/v1/admin/totp/confirm",
            Some(json!({ "code": code() })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Parallel wrong guesses: at most five are checked; the rest are refused by the lock.
    let mut guesses = Vec::new();
    for _ in 0..8 {
        let mut client = Client {
            router: app.assembled.router.clone(),
            cookies: sam.cookies.clone(),
            bearer: None,
            csrf: true,
            ip: sam.ip.clone(),
        };
        guesses.push(tokio::spawn(async move {
            client
                .call(
                    Method::POST,
                    "/v1/admin/elevate",
                    Some(json!({ "code": "000000" })),
                )
                .await
                .0
        }));
    }
    let mut checked = 0;
    for g in guesses {
        let status = g.await.unwrap();
        assert!(
            status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS,
            "{status}"
        );
        if status == StatusCode::FORBIDDEN {
            checked += 1;
        }
    }
    assert!(checked <= 5, "{checked} codes were checked");
    let (status, _) = sam
        .call(
            Method::POST,
            "/v1/admin/elevate",
            Some(json!({ "code": code() })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "locked, even for a right code"
    );
}

/// Spec 007 T15 and T12: API answers are never cached, and a fake checkout completes only for
/// someone who may manage that team's billing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_answers_are_not_cached_and_checkouts_need_the_team() {
    let Some(app) = app().await else { return };
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/auth/me")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("checkout")).await;
    let (_, _) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Checkout {tag}") })),
        )
        .await;
    let (status, c) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    let url = c["url"].as_str().unwrap();
    let path = url
        .split_once("/v1/")
        .map(|(_, rest)| format!("/v1/{rest}/complete"))
        .unwrap();
    let mut stranger = app.sign_in(&unique("stranger")).await;
    let (status, _) = stranger.call(Method::POST, &path, None).await;
    assert!(
        status == StatusCode::NOT_FOUND || status == StatusCode::FORBIDDEN,
        "another team's checkout: {status}"
    );
    pay(&mut owner, url).await;
}

/// Spec 006 decision 9: a remote MCP client signs in with OAuth 2.1 — discovery, the 401
/// challenge, dynamic registration, consent for one named team, PKCE, a short-lived API key as
/// the access token, single-use codes (a replay revokes), rotating refresh tokens (any spent one
/// revokes), revocation in Settings and by the client (RFC 7009).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one flow, start to end")]
async fn mcp_clients_sign_in_with_oauth() {
    let Some(app) = app().await else { return };
    let send = |request: Request<Body>| app.assembled.router.clone().oneshot(request);
    let json_of = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap_or(Value::Null);
    let body_of = |response: axum::response::Response| async move {
        response.into_body().collect().await.unwrap().to_bytes()
    };
    let form = |pairs: &[(&str, &str)]| {
        let body: String = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish();
        Request::builder()
            .method(Method::POST)
            .uri("/oauth/mcp/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap()
    };
    let mcp = |bearer: Option<&str>| {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(t) = bearer {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        b.body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string(),
        ))
        .unwrap()
    };

    // Discovery and the challenge.
    let r = send(
        Request::builder()
            .uri("/.well-known/oauth-authorization-server")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let meta = json_of(&body_of(r).await);
    assert_eq!(meta["code_challenge_methods_supported"], json!(["S256"]));
    let r = send(mcp(None)).await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert!(
        r.headers()[header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap()
            .contains("resource_metadata="),
    );

    // Registration.
    let redirect = "http://127.0.0.1:9999/callback";
    let r = send(
        Request::builder()
            .method(Method::POST)
            .uri("/oauth/register")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "redirect_uris": [redirect], "client_name": "Test agent" }).to_string(),
            ))
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let client_id = json_of(&body_of(r).await)["client_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Authorize: a wrong redirect is refused without redirecting; a good one goes to consent.
    let verifier = "v".repeat(64);
    let challenge = ever_one_auth::tokens::pkce_challenge(&verifier);
    let authorize = |redirect_uri: &str| {
        Request::builder()
            .uri(format!(
                "/oauth/authorize?response_type=code&client_id={client_id}&redirect_uri={}\
                 &code_challenge={challenge}&code_challenge_method=S256&state=xyz",
                url::form_urlencoded::byte_serialize(redirect_uri.as_bytes()).collect::<String>()
            ))
            .body(Body::empty())
            .unwrap()
    };
    let r = send(authorize("https://evil.example/cb")).await.unwrap();
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "never redirected to an unregistered URI"
    );
    let r = send(authorize(redirect)).await.unwrap();
    assert_eq!(r.status(), StatusCode::FOUND);
    assert!(
        r.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .starts_with("/oauth/consent?")
    );

    // Errors after the redirect is known are shown here, never sent to the client's address.
    let r = send(
        Request::builder()
            .uri(format!(
                "/oauth/authorize?response_type=token&client_id={client_id}&redirect_uri={}\
                 &code_challenge={challenge}&code_challenge_method=S256",
                url::form_urlencoded::byte_serialize(redirect.as_bytes()).collect::<String>()
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "not an open redirector"
    );

    // Consent, as the signed-in person: the page names the destination and the team, and the
    // answer is for that team only.
    let mut alice = app.sign_in(&unique("oauth")).await;
    let (status, req) = alice
        .call(
            Method::GET,
            &format!(
                "/v1/mcp/oauth/request?client_id={client_id}&redirect_uri={}",
                url::form_urlencoded::byte_serialize(redirect.as_bytes()).collect::<String>()
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{req}");
    assert_eq!(req["client"]["name"], "Test agent");
    assert_eq!(req["client"]["destination"], "127.0.0.1");
    assert_eq!(req["client"]["verified"], false);
    let workspace = req["workspace"]["id"].as_str().unwrap().to_owned();
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/mcp/oauth/approve",
            Some(json!({ "client_id": client_id, "redirect_uri": redirect,
                         "code_challenge": challenge, "workspace": "01J00000000000000000000000",
                         "approve": true })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "only a team the person is in"
    );
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/mcp/oauth/approve",
            Some(json!({ "client_id": client_id, "redirect_uri": redirect,
                         "code_challenge": challenge, "workspace": workspace,
                         "resource": "https://elsewhere.example/mcp", "approve": true })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "tokens for another resource"
    );
    let code = mcp_consent(&mut alice, &client_id, redirect, &challenge, &workspace).await;

    // The token: PKCE checked; the code works once.
    let exchange = |code: &str, verifier: &str| {
        form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect),
            ("client_id", &client_id),
            ("code_verifier", verifier),
        ])
    };
    let r = send(exchange(&code, &"w".repeat(64))).await.unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "PKCE checked");
    let code = mcp_consent(&mut alice, &client_id, redirect, &challenge, &workspace).await;
    let r = send(exchange(&code, &verifier)).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    let tokens = json_of(&body_of(r).await);
    let access = tokens["access_token"].as_str().unwrap().to_owned();
    let refresh_1 = tokens["refresh_token"].as_str().unwrap().to_owned();
    assert_eq!(tokens["expires_in"], 3600);

    // The access token is an API key acting as the person.
    let r = send(mcp(Some(&access))).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(json_of(&body_of(r).await)["result"]["tools"].is_array());

    // Refresh rotates; any spent refresh token coming back ends the grant.
    let refresh = |t: &str| {
        form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", t),
            ("client_id", &client_id),
        ])
    };
    let r = send(refresh(&refresh_1)).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let rotated = json_of(&body_of(r).await);
    let refresh_2 = rotated["refresh_token"].as_str().unwrap().to_owned();
    assert_ne!(refresh_2, refresh_1);
    let r = send(refresh(&refresh_2)).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let access_3 = json_of(&body_of(r).await)["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let r = send(mcp(Some(&access))).await.unwrap();
    assert_eq!(
        r.status(),
        StatusCode::UNAUTHORIZED,
        "the old access key was revoked"
    );
    let r = send(refresh(&refresh_1)).await.unwrap();
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "reuse detected, two rotations back"
    );
    let r = send(mcp(Some(&access_3))).await.unwrap();
    assert_eq!(
        r.status(),
        StatusCode::UNAUTHORIZED,
        "and the whole grant ended"
    );

    // A used code coming back revokes what it issued.
    let code = mcp_consent(&mut alice, &client_id, redirect, &challenge, &workspace).await;
    let r = send(exchange(&code, &verifier)).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let access = json_of(&body_of(r).await)["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let r = send(exchange(&code, &verifier)).await.unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "a code works once");
    let r = send(mcp(Some(&access))).await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "its grant ended");

    // Revoking the key in Settings disconnects the client: its next refresh fails.
    let code = mcp_consent(&mut alice, &client_id, redirect, &challenge, &workspace).await;
    let r = send(exchange(&code, &verifier)).await.unwrap();
    let tokens = json_of(&body_of(r).await);
    let refresh_4 = tokens["refresh_token"].as_str().unwrap().to_owned();
    let (_, keys) = alice.call(Method::GET, "/v1/account/api-keys", None).await;
    let key = keys
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["name"] == "MCP: Test agent")
        .unwrap_or_else(|| panic!("the client's key shows in Settings: {keys}"));
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/account/api-keys/{}", key["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert!(status.is_success(), "{status}");
    let r = send(refresh(&refresh_4)).await.unwrap();
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "revoked in Settings stays revoked"
    );

    // RFC 7009: the client can end its own grant.
    let code = mcp_consent(&mut alice, &client_id, redirect, &challenge, &workspace).await;
    let r = send(exchange(&code, &verifier)).await.unwrap();
    let tokens = json_of(&body_of(r).await);
    let access = tokens["access_token"].as_str().unwrap().to_owned();
    let refresh_5 = tokens["refresh_token"].as_str().unwrap().to_owned();
    let r = send(
        Request::builder()
            .method(Method::POST)
            .uri("/oauth/mcp/revoke")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("token={refresh_5}")))
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(mcp(Some(&access))).await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "revoked at once");
    let r = send(refresh(&refresh_5)).await.unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
}

/// Consents for `client_id` in `workspace` and returns the code the redirect carries.
async fn mcp_consent(
    alice: &mut Client,
    client_id: &str,
    redirect: &str,
    challenge: &str,
    workspace: &str,
) -> String {
    let (status, approved) = alice
        .call(
            Method::POST,
            "/v1/mcp/oauth/approve",
            Some(json!({ "client_id": client_id, "redirect_uri": redirect,
                         "code_challenge": challenge, "state": "xyz", "workspace": workspace,
                         "approve": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let back = url::Url::parse(approved["redirect"].as_str().unwrap()).unwrap();
    let param = |k: &str| {
        back.query_pairs()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.into_owned())
    };
    assert_eq!(param("state").as_deref(), Some("xyz"));
    param("code").unwrap()
}

/// R110, R124: a console session's agent spans (OTLP/JSON, as `0` exports them) are metered as AI
/// at cost, each span once however often the exporter retries — and not at all when the team
/// brings its own model key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_ai_cost_is_metered_once_unless_the_team_brings_its_key() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("aicost")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("AI cost {tag}") })),
        )
        .await;
    let team_id = team["id"].as_str().unwrap().to_owned();
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("ai-{tag}"), "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    let session = |byok: bool, suffix: &str| {
        let token = format!("otlp-{tag}-{suffix}");
        let id = format!("s{tag}{suffix}");
        let q = sqlx::query(
            "INSERT INTO p_console.sessions
                 (id, workspace_id, project_id, project_slug, created_by, runner, state,
                  token_hash, otlp_hash, byok)
             VALUES ($1, $2, $3, $4, $5, 'local', 'running', 'x', $6, $7)",
        )
        .bind(id)
        .bind(team_id.clone())
        .bind(project["id"].as_str().unwrap().to_owned())
        .bind(project["slug"].as_str().unwrap().to_owned())
        .bind(me["account"]["id"].as_str().unwrap().to_owned())
        .bind(ever_one_auth::tokens::hash(&token))
        .bind(byok);
        async move {
            q.execute(pool).await.unwrap();
            token
        }
    };
    let export = |span: &str, usd: f64| {
        json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": [
            { "name": "agent.generate", "spanId": span,
              "attributes": [{ "key": "cost.usd", "value": { "doubleValue": usd } }] }
        ] }] }] })
    };
    let send = |token: String, body: Value| {
        app.assembled.router.clone().oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/v1/console/otlp/{token}/v1/traces"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let metered = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT coalesce(sum(quantity), 0)::bigint FROM p_billing.usage
              WHERE workspace_id = $1 AND meter = 'ai_cost_micro_usd'",
        )
        .bind(team_id.clone())
        .fetch_one(pool)
    };

    let paid = session(false, "a").await;
    for _ in 0..2 {
        // The exporter retries: the same span is counted once.
        let r = send(paid.clone(), export("span-1", 0.25)).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }
    let r = send(paid.clone(), export("span-2", 0.01)).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let mut total = 0;
    for _ in 0..looks(50) {
        app.drain_consumers().await;
        total = metered().await.unwrap();
        if total == 260_000 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(total, 260_000, "two spans, at cost, once each");

    // The team's own key ran this one: nothing is metered.
    let own = session(true, "b").await;
    let r = send(own, export("span-3", 1.0)).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    for _ in 0..10 {
        app.drain_consumers().await;
    }
    assert_eq!(
        metered().await.unwrap(),
        260_000,
        "BYOK is the team's own cost"
    );

    let r = send("not-a-session".into(), export("x", 1.0))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

/// R21, R109: a console session's `0` asks who it runs as, with its own per-session token: the
/// person, their role, the project — and nothing once the session has ended. This is the legacy,
/// console-only endpoint (`legacy_identity`); `ever-auth` answers every job (spec 009).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_sessions_tell_their_program_who_it_runs_as() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("identity")).await;
    let (_, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Identity {tag}") })),
        )
        .await;
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("id-{tag}"), "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    let token = format!("idt-{tag}");
    let session = format!("s{tag}");
    sqlx::query(
        "INSERT INTO p_console.sessions
             (id, workspace_id, project_id, project_slug, created_by, runner, state, token_hash,
              identity_hash)
         VALUES ($1, $2, $3, $4, $5, 'local', 'running', 'x', $6)",
    )
    .bind(&session)
    .bind(team["id"].as_str().unwrap())
    .bind(project["id"].as_str().unwrap())
    .bind(project["slug"].as_str().unwrap())
    .bind(me["account"]["id"].as_str().unwrap())
    .bind(ever_one_auth::tokens::hash(&token))
    .execute(pool)
    .await
    .unwrap();
    let ask = |bearer: &str| {
        Request::builder()
            .uri("/v1/console/identity")
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap()
    };
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(ask(&token))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // Kept for what reads it, and says what replaces it (spec 009).
    assert_eq!(response.headers()["deprecation"], "true");
    let who: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(who["user"]["id"], me["account"]["id"], "{who}");
    assert_eq!(who["role"], "owner");
    assert_eq!(who["project"]["slug"], project["slug"]);
    // `ever-auth` is in this build: the Git token goes only through its audited route, and the
    // email nowhere (spec 009).
    assert!(who["git"].is_null(), "{who}");
    assert!(who["user"]["email"].is_null(), "{who}");
    let wrong = app
        .assembled
        .router
        .clone()
        .oneshot(ask("nope"))
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    // Past `max_minutes` it answers nothing, before the reaper ends the session.
    sqlx::query(
        "UPDATE p_console.sessions SET created_at = now() - interval '5 hours' WHERE id = $1",
    )
    .bind(&session)
    .execute(pool)
    .await
    .unwrap();
    let stale = app
        .assembled
        .router
        .clone()
        .oneshot(ask(&token))
        .await
        .unwrap();
    assert_eq!(
        stale.status(),
        StatusCode::UNAUTHORIZED,
        "past the hard stop"
    );
    sqlx::query("UPDATE p_console.sessions SET created_at = now() WHERE id = $1")
        .bind(&session)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE p_console.sessions SET state = 'ended' WHERE id = $1")
        .bind(&session)
        .execute(pool)
        .await
        .unwrap();
    let ended = app
        .assembled
        .router
        .clone()
        .oneshot(ask(&token))
        .await
        .unwrap();
    assert_eq!(
        ended.status(),
        StatusCode::UNAUTHORIZED,
        "only while the session lives"
    );
}

/// Spec 008 (R65, R66): the console v2 channel end to end. A profile is refused for a program
/// other than `0`. A writable browser sends typed ops, the runner applies them in the checkout
/// and answers with governed control messages, a refused op is answered with why, and a
/// redelivered op takes effect once. What the relay keeps (R66) is one handle per checkpoint and
/// the workers in the order they first reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_v2_ops_reach_the_runner_and_answer() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let Some((database_url, db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping");
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let config = Config {
        database_url,
        db_roles,
        bind: "127.0.0.1:0".parse().unwrap(),
        web_dir: PathBuf::from("does-not-exist"),
        public_url: base.clone(),
        db_max_connections: 5,
        seal_keys: Some(E2E_SEAL_KEYS.into()),
        client_address: ever_one_http_api::ClientAddressRule::default(),
        login_providers: None,
        plugins: json!({
            "mail": { "capture": true, "transport": "log" },
            "model-fake": { "enabled": true },
            // The notifications router is shared by every test app: each must declare the fake
            // channel's `fake.*` events, or its pass moves past another test's and routes nothing.
            "notify-fake": { "enabled": true },
            "vcs-fake": { "enabled": true },
            // A program that waits for input, so the session stays open while ops arrive.
            "console": { "command": "git hash-object --stdin", "default_runner": "local" },
            "renderer-zero": { "enabled": false },
            "integrations": { "enabled": false },
            "storage-fs": { "root": std::env::temp_dir().join("ever-one-e2e-storage").to_string_lossy() },
        }),
    };
    let slot = slot().await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let router = assembled.router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let app = App::new(&config, assembled, jobs, slot);

    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let (_, _) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("V2 {tag}") })),
        )
        .await;
    let name = format!("v2-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name, "profile": "Staging!" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    // `--profile` is `0`'s flag: this program would take it as its own argument.
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name, "profile": "staging" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, session) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let id = session["id"].as_str().unwrap().to_owned();

    let cookie = alice
        .cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let mut request = format!("{}/rt/console/{id}", base.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    let mut socket = tokio_tungstenite::connect_async(request).await.unwrap().0;
    let send = |frame: Value| Message::Text(frame.to_string().into());

    // Wait for the runner, answering a terminal's cursor query as a browser would.
    let deadline = tokio::time::Instant::now() + GIVE_UP;
    let mut controls: Vec<Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut running = false;
    let mut ops_out = false;
    while controls.iter().all(|c| c["kind"] != "validate") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the runner answers: {controls:?}"
        );
        let next = tokio::time::timeout_at(deadline, socket.next())
            .await
            .expect("the runner answers");
        let text = match next {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(_)) => continue,
            other => panic!("the socket closed: {other:?} after {controls:?}"),
        };
        let frame: Value = serde_json::from_str(&text).unwrap();
        match frame["kind"].as_str() {
            Some("state") if frame["state"] == "running" => running = true,
            Some("stdout") => {
                use base64::Engine as _;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(frame["data"].as_str().unwrap())
                    .unwrap();
                if bytes.windows(4).any(|w| w == b"[6n") {
                    let answer = base64::engine::general_purpose::STANDARD.encode(b"[1;1R");
                    let _ = socket
                        .send(send(json!({ "kind": "stdin", "data": answer })))
                        .await;
                }
            }
            Some("control") => controls.push(frame["message"].clone()),
            Some("refused") => {
                errors.push(frame["message"].as_str().unwrap_or_default().to_owned());
            }
            _ => {}
        }
        if running && !ops_out {
            ops_out = true;
            for (op, op_id) in [
                (json!({ "kind": "teach", "verb": "init" }), "op-1"),
                // Refused at the relay: content never crosses.
                (
                    json!({ "kind": "teach", "verb": "memory", "edit": "x", "content": "<p>" }),
                    "op-2",
                ),
                (json!({ "kind": "teach", "verb": "validate" }), "op-3"),
                // A redelivery of the same op: dropped by its idempotency key.
                (json!({ "kind": "teach", "verb": "validate" }), "op-3"),
            ] {
                socket
                    .send(send(json!({ "kind": "op", "op": op, "id": op_id })))
                    .await
                    .unwrap();
            }
        }
    }
    // Read a little longer: nothing more should come from the refused and redelivered ops.
    while let Ok(Some(Ok(Message::Text(text)))) =
        tokio::time::timeout(std::time::Duration::from_millis(700), socket.next()).await
    {
        let frame: Value = serde_json::from_str(&text).unwrap();
        if frame["kind"] == "control" {
            controls.push(frame["message"].clone());
        }
        if frame["kind"] == "refused" {
            errors.push(frame["message"].as_str().unwrap_or_default().to_owned());
        }
    }
    assert_eq!(
        errors,
        ["Not done: that console action is not valid."],
        "only the refused op is answered, and without what it said"
    );

    // R66: what the relay keeps, as it keeps it.
    let pool = app.inspect();
    let project_id = project["id"].as_str().unwrap();
    for (checkpoint, git) in [
        ("c1", "refs/ever/c1"),
        ("c2", "refs/ever/c2"),
        ("c1", "refs/ever/c1b"),
    ] {
        let control = ever_one_plugin_console::v2::Control::parse(&json!({
            "kind": "checkpoint",
            "payload": { "checkpointId": checkpoint, "sessionId": id, "dataRepoRef": git,
                "conversationRef": checkpoint } }))
        .unwrap();
        ever_one_plugin_console::remember(pool, &id, project_id, &control).await;
    }
    for (worker, status) in [("w1", "running"), ("w2", "running"), ("w1", "done")] {
        let control = ever_one_plugin_console::v2::Control::parse(&json!({
            "kind": "worker",
            "payload": { "workerId": worker, "sessionId": id, "agentName": "researcher",
                "status": status } }))
        .unwrap();
        ever_one_plugin_console::remember(pool, &id, project_id, &control).await;
    }
    let (_, state) = alice
        .call(
            Method::GET,
            &format!("/v1/console/sessions/{id}/state"),
            None,
        )
        .await;
    let handles: Vec<(String, String)> = state["checkpointRefs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["checkpointId"].as_str().unwrap().to_owned(),
                c["dataRepoRef"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        handles,
        [
            ("c2".to_owned(), "refs/ever/c2".to_owned()),
            ("c1".to_owned(), "refs/ever/c1b".to_owned())
        ],
        "one handle per checkpoint, the newest last: {state}"
    );
    assert_eq!(state["backgroundWorkerIds"], json!(["w1", "w2"]), "{state}");
    let kinds: Vec<&str> = controls.iter().filter_map(|c| c["kind"].as_str()).collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == "validate").count(),
        1,
        "{controls:?}"
    );
    let report = controls.iter().find(|c| c["kind"] == "validate").unwrap();
    assert_eq!(report["payload"]["mutated"], false);
    assert!(
        controls.iter().any(|c| c["kind"] == "notice"
            && c["payload"]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("instructions.md")),
        "init answered: {controls:?}"
    );

    // R102: its program still waits on stdin, so the session is running, and ready.
    let (_, now) = alice
        .call(Method::GET, &format!("/v1/console/sessions/{id}"), None)
        .await;
    assert_eq!(
        (now["state"].as_str(), now["ready"].as_bool()),
        (Some("running"), Some(true)),
        "{now}"
    );
    // R60: a member ends it; the browsers attached hear why before the exit, and it is kept.
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/console/sessions/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let mut events: Vec<Value> = Vec::new();
    let exit = loop {
        let next = tokio::time::timeout(GIVE_UP, socket.next())
            .await
            .expect("the exit");
        let text = match next {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(_)) => continue,
            other => panic!("the socket closed before the exit: {other:?} after {events:?}"),
        };
        let frame: Value = serde_json::from_str(&text).unwrap();
        match frame["kind"].as_str() {
            Some("log") => events.push(
                serde_json::from_str(frame["data"].as_str().expect("the R60 carrier")).unwrap(),
            ),
            Some("exit") => break frame,
            _ => {}
        }
    };
    assert_eq!(exit["reason"], "closed", "{exit}");
    assert!(
        events.contains(&json!({ "name": "ended", "data": { "why": "ended-by-member" } })),
        "{events:?}"
    );
    let _ = socket.close(None).await;
    let (_, after) = alice
        .call(Method::GET, &format!("/v1/console/sessions/{id}"), None)
        .await;
    assert_eq!(after["state"], "ended", "{after}");
    assert_eq!(after["ended_reason"], "closed", "{after}");
    assert_eq!(after["ended_detail"], "ended-by-member", "{after}");
    assert_eq!(after["ready"], false, "{after}");
}

/// R102: the reaper ends a session still starting whose job has already ended (`never-ready`),
/// keeps why, and stops the job. A runner that cannot say (an upstream error, as a rate-limited
/// API answers) or whose job is still on its way is asked again later, and a session younger than
/// 45 s is not asked at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reaper_ends_only_sessions_that_will_never_be_ready() {
    use std::sync::{Arc, Mutex};

    use ever_one_core::OneError;
    use ever_one_runner_api::{EndedReason, JobHandle, JobSpec, JobState, Runner, Runners};
    use sqlx::Row as _;

    /// A runner whose jobs all answer the same: a state, or an error (`None`).
    struct Probe {
        id: &'static str,
        answer: Option<JobState>,
        stopped: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl Runner for Probe {
        fn id(&self) -> &str {
            self.id
        }

        async fn start(&self, _spec: &JobSpec) -> Result<JobHandle, OneError> {
            Err(OneError::invalid("this runner only answers"))
        }

        async fn status(&self, job: &str) -> Result<JobHandle, OneError> {
            let state = self.answer.ok_or_else(|| OneError::Upstream {
                service: "probe".into(),
                message: "429 Too Many Requests".into(),
            })?;
            let reason = (state == JobState::Ended).then_some(EndedReason::Crashed);
            Ok(JobHandle::new(job, self.id, state, reason))
        }

        async fn end(&self, job: &str, _reason: EndedReason) -> Result<(), OneError> {
            self.stopped.lock().unwrap().push(job.to_owned());
            Ok(())
        }
    }

    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let runners = app
        .assembled
        .composition
        .host
        .resources()
        .get::<Runners>()
        .unwrap();
    let stopped = Arc::new(Mutex::new(Vec::new()));
    for (id, answer) in [
        ("e2e-ended", Some(JobState::Ended)),
        ("e2e-unsure", None),
        ("e2e-on-its-way", Some(JobState::Running)),
    ] {
        runners.register(Arc::new(Probe {
            id,
            answer,
            stopped: stopped.clone(),
        }));
    }
    let mut alice = app.sign_in(&unique("reaper")).await;
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    let workspace = me["workspace"]["id"].as_str().unwrap().to_owned();
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    // (session, its runner, its age in seconds, what the reaper leaves of it)
    let cases = [
        (
            "ended",
            "e2e-ended",
            60.0,
            ("ended", Some("crashed"), Some("never-ready")),
        ),
        ("unsure", "e2e-unsure", 60.0, ("starting", None, None)),
        (
            "on-its-way",
            "e2e-on-its-way",
            60.0,
            ("starting", None, None),
        ),
        ("young", "e2e-ended", 5.0, ("starting", None, None)),
    ];
    for (name, runner, age, _) in cases {
        sqlx::query(
            "INSERT INTO p_console.sessions
                 (id, workspace_id, project_id, project_slug, runner, job_id, state, token_hash,
                  created_at)
             VALUES ($1, $2, 'p', 'p', $3, $4, 'starting', 'x', now() - make_interval(secs => $5))",
        )
        .bind(format!("{name}-{tag}"))
        .bind(&workspace)
        .bind(runner)
        .bind(format!("job-{name}-{tag}"))
        .bind(age)
        .execute(pool)
        .await
        .unwrap();
    }
    let outcome = app
        .jobs
        .handler("console.reap")
        .unwrap()
        .run(json!({}))
        .await;
    assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
    for (name, _, _, (state, reason, detail)) in cases {
        let row = sqlx::query(
            "SELECT state, ended_reason, ended_detail FROM p_console.sessions WHERE id = $1",
        )
        .bind(format!("{name}-{tag}"))
        .fetch_one(pool)
        .await
        .unwrap();
        let got: (String, Option<String>, Option<String>) = (
            row.get("state"),
            row.get("ended_reason"),
            row.get("ended_detail"),
        );
        assert_eq!(
            (got.0.as_str(), got.1.as_deref(), got.2.as_deref()),
            (state, reason, detail),
            "{name}"
        );
    }
    let stopped: Vec<String> = stopped
        .lock()
        .unwrap()
        .iter()
        .filter(|job| job.ends_with(&tag))
        .cloned()
        .collect();
    assert_eq!(
        stopped,
        [format!("job-ended-{tag}")],
        "only the ended job is stopped"
    );
    let ids: Vec<String> = cases.iter().map(|c| format!("{}-{tag}", c.0)).collect();
    sqlx::query("DELETE FROM p_console.sessions WHERE id = ANY($1)")
        .bind(&ids)
        .execute(pool)
        .await
        .unwrap();
}

/// Spec 012 §1.3: a session the platform ends whose runner does not stop its job keeps the stop
/// owed, and the reaper asks again each pass until the runner answers, then never again. The
/// member's end is kept either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_the_runner_refuses_is_asked_again_until_it_answers() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use ever_one_core::OneError;
    use ever_one_runner_api::{EndedReason, JobHandle, JobSpec, JobState, Runner, Runners};
    use sqlx::Row as _;

    const STUBBORN: &str = "e2e-stubborn";

    /// A runner that refuses to stop jobs while `refuse` is set, and keeps every ask.
    struct Stubborn {
        refuse: Arc<AtomicBool>,
        asked: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl Runner for Stubborn {
        fn id(&self) -> &str {
            STUBBORN
        }

        async fn start(&self, _spec: &JobSpec) -> Result<JobHandle, OneError> {
            Err(OneError::invalid("this runner only stops"))
        }

        async fn status(&self, job: &str) -> Result<JobHandle, OneError> {
            Ok(JobHandle::new(job, STUBBORN, JobState::Running, None))
        }

        async fn end(&self, job: &str, _reason: EndedReason) -> Result<(), OneError> {
            self.asked.lock().unwrap().push(job.to_owned());
            if self.refuse.load(Ordering::SeqCst) {
                return Err(OneError::Upstream {
                    service: "stubborn".into(),
                    message: "503 Service Unavailable".into(),
                });
            }
            Ok(())
        }
    }

    /// The session's state, and whether a stop is owed.
    async fn owed(pool: &sqlx::PgPool, id: &str) -> (String, bool) {
        let row = sqlx::query(
            "SELECT state, stop_asked_at IS NOT NULL AS owed FROM p_console.sessions WHERE id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
        (row.get("state"), row.get("owed"))
    }

    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let runners = app
        .assembled
        .composition
        .host
        .resources()
        .get::<Runners>()
        .unwrap();
    let refuse = Arc::new(AtomicBool::new(true));
    let asked = Arc::new(Mutex::new(Vec::new()));
    runners.register(Arc::new(Stubborn {
        refuse: refuse.clone(),
        asked: asked.clone(),
    }));
    let mut alice = app.sign_in(&unique("stubborn")).await;
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    let workspace = me["workspace"]["id"].as_str().unwrap().to_owned();
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let id = format!("stubborn-{tag}");
    let job = format!("job-stubborn-{tag}");
    // Running and fresh, so no reaper ends it (another test's included): its member does.
    sqlx::query(
        "INSERT INTO p_console.sessions
             (id, workspace_id, project_id, project_slug, runner, job_id, state, token_hash,
              started_at, runner_seen_at, last_activity_at)
         VALUES ($1, $2, 'p', 'p', $3, $4, 'running', 'x', now(), now(), now())",
    )
    .bind(&id)
    .bind(&workspace)
    .bind(STUBBORN)
    .bind(&job)
    .execute(pool)
    .await
    .unwrap();
    let asks = || asked.lock().unwrap().iter().filter(|j| **j == job).count();
    let reap = app.jobs.handler("console.reap").unwrap();

    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/console/sessions/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(asks(), 1, "the member's end asks for the stop");
    assert_eq!(
        owed(pool, &id).await,
        ("ended".to_owned(), true),
        "the end is kept, and the refused stop is owed"
    );

    let outcome = reap.run(json!({})).await;
    assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
    assert_eq!(asks(), 2, "the reaper asks again");
    assert_eq!(
        owed(pool, &id).await,
        ("ended".to_owned(), true),
        "still owed"
    );

    refuse.store(false, Ordering::SeqCst);
    let outcome = reap.run(json!({})).await;
    assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
    assert_eq!(asks(), 3, "and again, now answered");
    assert_eq!(
        owed(pool, &id).await,
        ("ended".to_owned(), false),
        "nothing is owed once the runner answered"
    );

    let outcome = reap.run(json!({})).await;
    assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
    assert_eq!(asks(), 3, "an answered stop is not asked again");

    sqlx::query("DELETE FROM p_console.sessions WHERE id = $1")
        .bind(&id)
        .execute(pool)
        .await
        .unwrap();
}

/// Spec 008 (R66): a console started with a profile runs `0 --profile <name> …` and records the
/// profile's name in the session's primitive state, where a re-attaching page reads it. (`0`
/// need not exist here: the record is made before the runner starts.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_console_profile_is_recorded() {
    let Some((database_url, db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping");
        return;
    };
    let config = Config {
        database_url,
        db_roles,
        bind: "127.0.0.1:0".parse().unwrap(),
        web_dir: PathBuf::from("does-not-exist"),
        public_url: "http://127.0.0.1:9".into(),
        db_max_connections: 5,
        seal_keys: Some(E2E_SEAL_KEYS.into()),
        client_address: ever_one_http_api::ClientAddressRule::default(),
        login_providers: None,
        plugins: json!({
            "mail": { "capture": true, "transport": "log" },
            "model-fake": { "enabled": true },
            // The notifications router is shared by every test app: each must declare the fake
            // channel's `fake.*` events, or its pass moves past another test's and routes nothing.
            "notify-fake": { "enabled": true },
            "vcs-fake": { "enabled": true },
            "console": { "command": "0 console", "default_runner": "local" },
            "renderer-zero": { "enabled": false },
            "integrations": { "enabled": false },
            "storage-fs": { "root": std::env::temp_dir().join("ever-one-e2e-storage").to_string_lossy() },
        }),
    };
    let slot = slot().await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let app = App::new(&config, assembled, jobs, slot);
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("alice")).await;
    let _ = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Profile {tag}") })),
        )
        .await;
    let name = format!("profile-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, session) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name, "profile": "staging" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let id = session["id"].as_str().unwrap().to_owned();
    let (_, state) = alice
        .call(
            Method::GET,
            &format!("/v1/console/sessions/{id}/state"),
            None,
        )
        .await;
    assert_eq!(state["activeProfileName"], "staging", "{state}");
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/console/sessions/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// Security §6 item 20: `ever-one reseal` moves every value sealed under an old key to the
/// current one, so the old key can be dropped. A dry run changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reseal_moves_values_to_the_current_key() {
    use ever_one_crypto::{Sealer, generate_key_spec};
    use sqlx::Row as _;
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let mut alice = app.sign_in(&unique("reseal")).await;
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    let (old, new) = (
        generate_key_spec("old").unwrap(),
        generate_key_spec("new").unwrap(),
    );
    let before = Sealer::from_spec(&old).unwrap();
    let access = before
        .seal_str("glpat-reseal", &format!("vcs-gitlab:access:{account}"))
        .unwrap();
    let refresh = before
        .seal_str("glrt-reseal", &format!("vcs-gitlab:refresh:{account}"))
        .unwrap();
    sqlx::query(
        "INSERT INTO p_vcs_gitlab.connections
            (account_id, gitlab_user_id, login, access_token, refresh_token)
         VALUES ($1, '77', 'gl-reseal', $2, $3)",
    )
    .bind(&account)
    .bind(&access)
    .bind(&refresh)
    .execute(pool)
    .await
    .unwrap();
    let stored = || async {
        let row = sqlx::query(
            "SELECT access_token, refresh_token FROM p_vcs_gitlab.connections WHERE account_id = $1",
        )
        .bind(&account)
        .fetch_one(pool)
        .await
        .unwrap();
        (
            row.get::<String, _>("access_token"),
            row.get::<String, _>("refresh_token"),
        )
    };
    let ring = Sealer::from_spec(&format!("{new},{old}")).unwrap();
    let columns = crate::composition::sealed_columns();
    assert!(
        columns
            .iter()
            .any(|(p, c)| p == "vcs-gitlab" && c.column == "refresh_token"),
        "the plugin declares its sealed columns"
    );
    assert!(
        columns
            .iter()
            .any(|(p, c)| p == "sso-oidc" && c.column == "client_secret_sealed"),
        "a team's SSO client secret is resealed too"
    );

    // A dry run over every declared column: each table exists, and nothing is written.
    let dry = crate::reseal::run(
        |plugin| app.assembled.pools.of_plugin(plugin),
        &ring,
        &columns,
        true,
    )
    .await;
    assert!(
        dry.iter().all(|r| r.error.is_none()),
        "every declared table exists: {dry:?}"
    );
    let gitlab = dry
        .iter()
        .find(|r| r.table == "p_vcs_gitlab.connections" && r.column == "access_token")
        .unwrap();
    assert!(gitlab.resealed >= 1, "{gitlab:?}");
    assert!(
        gitlab.found.get("old").copied().unwrap_or(0) >= 1,
        "{gitlab:?}"
    );
    assert!(gitlab.left(true), "a dry run with work left is not done");
    assert_eq!(
        stored().await,
        (access.clone(), refresh.clone()),
        "a dry run writes nothing"
    );

    // The real run over this test's own columns only: the database is shared with a developer's
    // stack, whose other columns are not this test's to re-seal under a throwaway key.
    let gitlab_columns: Vec<_> = columns
        .iter()
        .filter(|(p, _)| p == "vcs-gitlab")
        .cloned()
        .collect();
    let reports = crate::reseal::run(
        |plugin| app.assembled.pools.of_plugin(plugin),
        &ring,
        &gitlab_columns,
        false,
    )
    .await;
    assert!(reports.iter().all(|r| r.error.is_none()), "{reports:?}");
    let (moved_access, moved_refresh) = stored().await;
    let only_new = Sealer::from_spec(&new).unwrap();
    assert_eq!(Sealer::kid_of(&moved_access), Some("new"));
    assert_eq!(
        only_new
            .open_str(&moved_access, &format!("vcs-gitlab:access:{account}"))
            .unwrap(),
        "glpat-reseal",
        "the old key is no longer needed"
    );
    assert_eq!(
        only_new
            .open_str(&moved_refresh, &format!("vcs-gitlab:refresh:{account}"))
            .unwrap(),
        "glrt-reseal"
    );
    // A second real run leaves the row alone: it is already current.
    let _ = crate::reseal::run(
        |plugin| app.assembled.pools.of_plugin(plugin),
        &ring,
        &gitlab_columns,
        false,
    )
    .await;
    assert_eq!(stored().await, (moved_access, moved_refresh));

    // No sealed value lives in a column no plugin declared: such a column would never be
    // re-sealed, and retiring a key would lose it.
    let declared: std::collections::BTreeSet<String> = columns
        .iter()
        .map(|(_, c)| format!("{}.{}", c.table, c.column))
        .collect();
    let text_columns = sqlx::query(
        "SELECT table_schema || '.' || table_name AS t, column_name AS c
           FROM information_schema.columns c
          WHERE table_schema LIKE 'p\\_%' AND data_type IN ('text', 'character varying')
            AND EXISTS (SELECT 1 FROM information_schema.tables t
                         WHERE t.table_schema = c.table_schema AND t.table_name = c.table_name
                           AND t.table_type = 'BASE TABLE')",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    // `information_schema` shows only the columns the connecting role may touch: a role that
    // sees no plugin table would pass this sweep without checking anything (spec 010).
    assert!(
        text_columns.len() >= declared.len(),
        "the sweep sees plugin tables ({} text columns)",
        text_columns.len()
    );
    for row in text_columns {
        let (table, column): (String, String) = (row.get("t"), row.get("c"));
        // secrets-ever seals each value with its own data key; that data key is the declared
        // `sealed_key`, under the ring. The same holds for each kept version (spec 030).
        if declared.contains(&format!("{table}.{column}"))
            || matches!(
                format!("{table}.{column}").as_str(),
                "p_secrets_ever.secret_values.sealed_value"
                    | "p_secrets_ever.secret_versions.sealed_value"
            )
        {
            continue;
        }
        let quoted = table
            .split('.')
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(".");
        let sealed: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM {quoted}
                             WHERE \"{column}\" ~ '^v1\\.[A-Za-z0-9_-]+\\.[A-Za-z0-9_-]{{28,}}$')"
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(
            !sealed,
            "{table}.{column} holds sealed values but is not declared"
        );
    }
}

// ── spec 009: the ever-auth adapter every `0` uses (R21, R109) ───────────────

/// A runner that starts nothing and keeps every job it is given, environment included.
#[derive(Clone, Default)]
struct Capture(std::sync::Arc<std::sync::Mutex<Vec<ever_one_runner_api::JobSpec>>>);

#[async_trait::async_trait]
impl ever_one_runner_api::Runner for Capture {
    fn id(&self) -> &'static str {
        "capture"
    }

    async fn start(
        &self,
        spec: &ever_one_runner_api::JobSpec,
    ) -> Result<ever_one_runner_api::JobHandle, ever_one_core::OneError> {
        self.0.lock().unwrap().push(spec.clone());
        self.status(&spec.job_ref).await
    }

    async fn status(
        &self,
        id: &str,
    ) -> Result<ever_one_runner_api::JobHandle, ever_one_core::OneError> {
        Ok(ever_one_runner_api::JobHandle {
            id: id.to_owned(),
            runner: "capture".into(),
            ready: false,
            state: ever_one_runner_api::JobState::Running,
            ended_reason: None,
        })
    }

    async fn end(
        &self,
        _id: &str,
        _reason: ever_one_runner_api::EndedReason,
    ) -> Result<(), ever_one_core::OneError> {
        Ok(())
    }
}

impl Capture {
    /// Registered last, so every console session and task of `app` runs on it.
    fn install(app: &App) -> Self {
        let capture = Self::default();
        app.assembled
            .composition
            .host
            .resources()
            .get::<ever_one_runner_api::Runners>()
            .unwrap()
            .register(std::sync::Arc::new(capture.clone()));
        capture
    }

    /// The environment of the job started for `job_ref`.
    fn env_of(&self, job_ref: &str) -> BTreeMap<String, String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|j| j.job_ref == job_ref)
            .map_or_else(|| panic!("no job {job_ref}"), |j| j.env.clone())
    }
}

/// A request carrying only `Authorization: Bearer …`: status, headers and JSON body.
async fn bearer_call(
    app: &App,
    method: Method,
    path: &str,
    bearer: &str,
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = app.assembled.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// `0 login` end to end: the CLI asks for `scope`, `approver` approves in the browser (keeping
/// only `keep` when given) and the CLI gets its key.
async fn device_key(app: &App, approver: &mut Client, scope: &str, keep: Option<Value>) -> String {
    let (status, code) = form_post(
        app,
        "/oauth/device/code",
        &format!(
            "client_id=ever-cli&scope={}",
            scope.replace(':', "%3A").replace(' ', "+")
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{code}");
    let device = code["device_code"].as_str().unwrap().to_owned();
    let mut decision = json!({ "code": code["user_code"], "approve": true });
    if let Some(keep) = keep {
        decision["scopes"] = keep;
    }
    let (status, body) = approver
        .call(Method::POST, "/v1/cli/device", Some(decision))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, token) = form_post(
        app,
        "/oauth/token",
        &format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&client_id=ever-cli&device_code={device}"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{token}");
    token["access_token"].as_str().unwrap().to_owned()
}

/// A personal API key in the client's active team.
async fn personal_key(client: &mut Client, scopes: Value) -> String {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "ci", "scopes": scopes })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["key"].as_str().unwrap().to_owned()
}

/// Whether a JSON array holds `item`.
fn lists(array: &Value, item: &str) -> bool {
    array
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == item))
}

/// A signed-in member with a fresh team: (client, team id, account id).
async fn team_owner(app: &App, who: &str) -> (Client, String, String) {
    let mut client = app.sign_in(&unique(who)).await;
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("{who} {}", ulid::Ulid::new()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (_, me) = client.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    (client, team["id"].as_str().unwrap().to_owned(), account)
}

/// Spec 009: a `0 login` key with `github:token` learns who it is (`CurrentUser`, `AuthedUser`,
/// the team, the role and the key-narrowed permissions) and gets the person's own GitHub token,
/// with its expiry, once audited. Neither answer may be cached; the trail never holds the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ever_auth_adapter_answers_whoami_token_and_role() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, team_id, account) = team_owner(&app, "adapter").await;
    let name = format!("ad-{}", &ulid::Ulid::new().to_string().to_lowercase()[20..]);
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let key = device_key(&app, &mut alice, "project:read github:token", None).await;

    let (status, headers, who) =
        bearer_call(&app, Method::GET, "/v1/ever-auth/whoami", &key, None).await;
    assert_eq!(status, StatusCode::OK, "{who}");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(who["user"]["id"], account.as_str());
    assert_eq!(who["user"]["handle"], "fake-user", "{who}");
    assert_eq!(who["authed"]["userId"], account.as_str());
    assert_eq!(who["authed"]["organizationId"], team_id.as_str());
    assert_eq!(who["authed"]["role"], "owner");
    assert_eq!(who["authed"]["githubLogin"], "fake-user");
    assert_eq!(who["workspace"]["id"], team_id.as_str());
    assert_eq!(who["role"], "owner");
    assert!(lists(&who["permissions"], "ever-auth:use"), "{who}");
    assert!(lists(&who["permissions"], "projects:read"));
    assert!(
        !lists(&who["permissions"], "deployments:create"),
        "narrowed to the key's scopes"
    );
    assert_eq!(who["credential"]["kind"], "api_key");
    assert!(lists(&who["credential"]["scopes"], "ever-auth:use"));
    assert!(who["credential"]["expires_at"].is_string());
    assert_eq!(who["github"]["connected"], true);
    assert!(who["project"].is_null());
    assert!(
        !who.to_string().contains('@'),
        "no email in the answer: {who}"
    );
    // `/v1/auth/me` agrees: a scoped key reports what its scopes allow, not all its owner may.
    let (status, _, me) = bearer_call(&app, Method::GET, "/v1/auth/me", &key, None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["via_api_key"], true);
    assert!(
        lists(&me["workspace"]["permissions"], "projects:read"),
        "{me}"
    );
    assert!(
        lists(&me["workspace"]["permissions"], "ever-auth:use"),
        "{me}"
    );
    assert!(
        !lists(&me["workspace"]["permissions"], "deployments:create"),
        "narrowed to the key's scopes: {me}"
    );
    let (status, _, named) = bearer_call(
        &app,
        Method::GET,
        &format!("/v1/ever-auth/whoami?project={name}"),
        &key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{named}");
    assert_eq!(named["project"]["slug"], name.as_str());
    let (status, _, missing) = bearer_call(
        &app,
        Method::GET,
        "/v1/ever-auth/whoami?project=no-such-project",
        &key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");

    let (status, headers, token) = bearer_call(
        &app,
        Method::POST,
        "/v1/ever-auth/github-token",
        &key,
        Some(json!({ "purpose": "ui" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{token}");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    // The person's own user token, never an installation token.
    assert_eq!(token["token"], format!("fake:{account}"));
    assert_eq!(token["token_type"], "bearer");
    assert_eq!(token["host"], "github");
    assert_eq!(token["login"], "fake-user");
    let expires = time::OffsetDateTime::parse(
        token["expires_at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let left = expires - time::OffsetDateTime::now_utc();
    assert!(
        left > time::Duration::minutes(470) && left <= time::Duration::hours(8),
        "about eight hours ahead: {left}"
    );

    let trail: Vec<(Value, Value)> = sqlx::query_as(
        "SELECT data, actor FROM one_audit
          WHERE workspace_id = $1 AND action = 'ever-auth.github_token_issued'",
    )
    .bind(&team_id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(trail.len(), 1, "{trail:?}");
    let (data, actor) = &trail[0];
    assert_eq!(data["via"], "api_key");
    assert_eq!(data["purpose"], "ui");
    assert_eq!(data["host"], "github");
    assert_eq!(
        actor["kind"], "api_key",
        "the key itself is the actor: {actor}"
    );
    assert!(
        !data.to_string().contains(&format!("fake:{account}")),
        "the trail never holds the token: {data}"
    );
}

/// Spec 009 decision 7: the token needs `ever-auth:use` in the key's own scopes and in the role.
/// A `project:read` device key, an unscoped personal key and a viewer's key are refused; a key
/// scoped `ever-auth:use` is not. A browser session learns who it is, never the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_github_token_needs_an_explicit_scope_and_never_reaches_a_browser() {
    let Some(app) = app().await else { return };
    let (mut alice, _team, _) = team_owner(&app, "scope").await;
    let read_only = device_key(&app, &mut alice, "project:read", None).await;
    let unscoped = personal_key(&mut alice, json!([])).await;
    let scoped = personal_key(&mut alice, json!(["ever-auth:use"])).await;
    // Every key the MCP OAuth flow issues is named like this; it acts for a third party.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "MCP: Some Client", "scopes": ["ever-auth:use"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mcp = body["key"].as_str().unwrap().to_owned();
    let mut vera = join(&app, &mut alice, &unique("vera"), "viewer").await;
    let viewer = device_key(&app, &mut vera, "project:read github:token", None).await;

    for (key, says) in [
        (&read_only, "0 login"),
        (&unscoped, "0 login"),
        // The viewer's approval could not grant GitHub access at all: what helps is an admin.
        (&viewer, "ever-auth:use"),
        (&mcp, "MCP client"),
    ] {
        let (status, headers, problem) =
            bearer_call(&app, Method::POST, "/v1/ever-auth/github-token", key, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        assert_eq!(headers[header::CONTENT_TYPE], "application/problem+json");
        assert_eq!(problem["reason"], "forbidden", "{problem}");
        assert!(
            problem["detail"].as_str().unwrap().contains(says),
            "{problem}"
        );
    }
    let (status, _, who) =
        bearer_call(&app, Method::GET, "/v1/ever-auth/whoami", &viewer, None).await;
    assert_eq!(status, StatusCode::OK, "{who}");
    assert_eq!(who["role"], "viewer");
    assert!(!lists(&who["permissions"], "ever-auth:use"), "{who}");
    let (status, _, token) = bearer_call(
        &app,
        Method::POST,
        "/v1/ever-auth/github-token",
        &scoped,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{token}");

    let (status, who) = alice.call(Method::GET, "/v1/ever-auth/whoami", None).await;
    assert_eq!(status, StatusCode::OK, "{who}");
    assert_eq!(who["credential"]["kind"], "session");
    let (status, problem) = alice
        .call(Method::POST, "/v1/ever-auth/github-token", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(problem["reason"], "forbidden");

    // No credential, a made-up key, a made-up job token: nobody.
    for bearer in ["nope", "one_abc_def", "onej_made-up"] {
        let (status, _, problem) =
            bearer_call(&app, Method::GET, "/v1/ever-auth/whoami", bearer, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{bearer}: {problem}");
        assert_eq!(problem["reason"], "unauthenticated");
    }
}

/// Spec 009 decisions 9 and 24: every console session, and every task a person started, carries
/// `EVER_AUTH_URL` (the host's origin) and `EVER_AUTH_TOKEN`; the token answers as the job's
/// person and project only while the job lives, only on `/v1/ever-auth/*`, and only while the
/// person is a member. A system task, and platform work that only runs as someone, get no
/// identity. Only the console session's token fetches the GitHub token, audited as that job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_identities_answer_only_while_the_job_lives() {
    use ever_one_runner_api::{TaskSpec, Tasks};

    let Some(app) = app().await else { return };
    let capture = Capture::install(&app);
    let (mut alice, team_id, account) = team_owner(&app, "jobs").await;
    let workspace: ever_one_core::WorkspaceId = team_id.parse().unwrap();
    let name = format!(
        "job-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let project_id = project["id"].as_str().unwrap().to_owned();
    let whoami = |token: String| {
        let app = &app;
        async move { bearer_call(app, Method::GET, "/v1/ever-auth/whoami", &token, None).await }
    };

    // A console session.
    let (status, session) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    assert_eq!(session["runner"], "capture");
    let session_id = session["id"].as_str().unwrap().to_owned();
    let env = capture.env_of(&session_id);
    assert_eq!(env["EVER_AUTH_URL"], "http://localhost:8970", "the origin");
    let console = env["EVER_AUTH_TOKEN"].clone();
    assert!(console.starts_with("onej_"));
    let (status, _, who) = whoami(console.clone()).await;
    assert_eq!(status, StatusCode::OK, "{who}");
    assert_eq!(who["credential"]["kind"], "job");
    assert_eq!(who["credential"]["job_kind"], "console");
    assert_eq!(who["credential"]["id"], session_id.as_str());
    assert!(who["credential"]["expires_at"].is_string());
    assert_eq!(who["user"]["id"], account.as_str());
    assert_eq!(who["project"]["slug"], name.as_str());
    // A job token opens nothing else: elsewhere it is no credential at all, and the request is
    // refused exactly as a signed-out one is.
    let (status, _, _) = bearer_call(&app, Method::GET, "/v1/projects", &console, None).await;
    let (signed_out, _, _) = bearer_call(&app, Method::GET, "/v1/projects", "nobody", None).await;
    assert_eq!(status, signed_out);
    assert!(status.is_client_error(), "{status}");

    // Tasks that run as someone; a render is a re-bake.
    let tasks = app
        .assembled
        .composition
        .host
        .resources()
        .get::<Tasks>()
        .unwrap();
    let spec = |purpose: &str, actor| TaskSpec {
        purpose: purpose.into(),
        workspace,
        project_id: Some(project_id.clone()),
        actor,
        started_by_actor: true,
        command: "0 plugin list".into(),
        ..TaskSpec::default()
    };
    let task = tasks
        .start(spec("plugins", Some(account.parse().unwrap())))
        .await
        .unwrap();
    let task_token = capture.env_of(&task.id)["EVER_AUTH_TOKEN"].clone();
    let (status, _, who) = whoami(task_token.clone()).await;
    assert_eq!(status, StatusCode::OK, "{who}");
    assert_eq!(who["credential"]["job_kind"], "task");
    assert_eq!(who["project"]["slug"], name.as_str());
    let render = tasks
        .start(spec("render", Some(account.parse().unwrap())))
        .await
        .unwrap();
    let render_token = capture.env_of(&render.id)["EVER_AUTH_TOKEN"].clone();
    let (_, _, who) = whoami(render_token.clone()).await;
    assert_eq!(who["credential"]["job_kind"], "rebake", "{who}");
    let system = tasks.start(spec("plugins", None)).await.unwrap();
    let env = capture.env_of(&system.id);
    assert!(
        !env.contains_key("EVER_AUTH_TOKEN") && !env.contains_key("EVER_AUTH_URL"),
        "a system task has no identity: {env:?}"
    );
    // Platform work that only runs as someone (a watch re-bake as the creator, the census after
    // a member's change) was not started by them: its program gets no identity either.
    let rebake = tasks
        .start(TaskSpec {
            started_by_actor: false,
            ..spec("render", Some(account.parse().unwrap()))
        })
        .await
        .unwrap();
    let env = capture.env_of(&rebake.id);
    assert!(
        !env.keys().any(|k| k.starts_with("EVER_AUTH_")),
        "a platform re-bake has no identity: {env:?}"
    );

    // The console session's `0 ui` gets the person's own GitHub token, audited as that job.
    let token = |bearer: &str| {
        let app = &app;
        let bearer = bearer.to_owned();
        async move {
            bearer_call(
                app,
                Method::POST,
                "/v1/ever-auth/github-token",
                &bearer,
                Some(json!({ "purpose": "ui" })),
            )
            .await
        }
    };
    let (status, _, got) = token(console.as_str()).await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["token"], format!("fake:{account}"));
    let trail: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_audit
          WHERE workspace_id = $1 AND action = 'ever-auth.github_token_issued'",
    )
    .bind(&team_id)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(trail.len(), 1, "{trail:?}");
    assert_eq!(trail[0]["via"], "console");
    assert_eq!(trail[0]["credential"], session_id.as_str());
    assert_eq!(trail[0]["purpose"], "ui");
    // A task's or a render's does not: it runs repository code nobody watches.
    for job in [&task_token, &render_token] {
        let (status, _, problem) = token(job.as_str()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        assert_eq!(problem["reason"], "forbidden");
    }

    // Ended, finished: nobody.
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/console/sessions/{session_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, problem) = whoami(console.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{problem}");
    assert_eq!(problem["reason"], "unauthenticated");
    let (status, _, _) = token(console.as_str()).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "no token once the session ended"
    );
    tasks.cancel(&task.id).await.unwrap();
    let (status, _, _) = whoami(task_token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a finished task");

    // A person removed from the team has no identity in it, even inside a live job.
    let mut bob = join(&app, &mut alice, &unique("bob"), "member").await;
    let (_, me) = bob.call(Method::GET, "/v1/auth/me", None).await;
    let bob_id = me["account"]["id"].as_str().unwrap().to_owned();
    let bobs = tasks
        .start(spec("plugins", Some(bob_id.parse().unwrap())))
        .await
        .unwrap();
    let bobs = capture.env_of(&bobs.id)["EVER_AUTH_TOKEN"].clone();
    let (status, _, who) = whoami(bobs.clone()).await;
    assert_eq!(status, StatusCode::OK, "{who}");
    assert_eq!(who["role"], "member");
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/teams/{team_id}/members/{bob_id}"),
            None,
        )
        .await;
    assert!(status.is_success(), "{status}");
    let (status, _, _) = whoami(bobs).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "removed from the team");
}

/// Spec 009 decision 9: a project cannot point its programs' identity elsewhere. No secret takes
/// a reserved name (so a `ever.yml` that maps one never reaches the console's env: that half is
/// `valid_secret_name`'s); a task spec that carries one ends with the platform's values. What an
/// operator's `pass_env` could put there is `the_platform_writes_the_programs_identity_last`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_cannot_redirect_its_programs_identity() {
    use ever_one_runner_api::{TaskSpec, Tasks};

    let Some(app) = app().await else { return };
    let capture = Capture::install(&app);
    let (mut alice, team_id, account) = team_owner(&app, "redirect").await;
    let name = format!("rd-{}", &ulid::Ulid::new().to_string().to_lowercase()[20..]);
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(json!({ "project": name, "environment": "development",
                         "name": "EVER_AUTH_URL", "value": "https://evil.example" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(json!({ "project": name, "environment": "development",
                         "name": "EVIL", "value": "https://evil.example" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/push",
            Some(json!({ "owner": "fake-user", "repo": name, "files": {
                "ever.yml": "env:\n  EVER_AUTH_URL: secret:EVIL\n  EVER_AUTH_TOKEN: secret:EVIL\n"
            } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, session) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let env = capture.env_of(session["id"].as_str().unwrap());
    assert_eq!(env["EVER_AUTH_URL"], "http://localhost:8970");
    assert!(env["EVER_AUTH_TOKEN"].starts_with("onej_"));

    let tasks = app
        .assembled
        .composition
        .host
        .resources()
        .get::<Tasks>()
        .unwrap();
    let forged: BTreeMap<String, String> = [
        ("EVER_AUTH_URL", "https://evil.example"),
        ("EVER_AUTH_TOKEN", "onej_forged"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let task = tasks
        .start(TaskSpec {
            purpose: "plugins".into(),
            workspace: team_id.parse().unwrap(),
            actor: Some(account.parse().unwrap()),
            started_by_actor: true,
            command: "0 plugin list".into(),
            env: forged.clone(),
            ..TaskSpec::default()
        })
        .await
        .unwrap();
    let env = capture.env_of(&task.id);
    assert_eq!(env["EVER_AUTH_URL"], "http://localhost:8970");
    assert_ne!(env["EVER_AUTH_TOKEN"], "onej_forged");
    let system = tasks
        .start(TaskSpec {
            purpose: "plugins".into(),
            workspace: team_id.parse().unwrap(),
            command: "0 plugin list".into(),
            env: forged,
            ..TaskSpec::default()
        })
        .await
        .unwrap();
    let env = capture.env_of(&system.id);
    assert!(!env.keys().any(|k| k.starts_with("EVER_AUTH_")), "{env:?}");
}

/// Spec 009 decision 6: each way the token can be missing carries the framework's reason, in
/// problem+json: not connected, refused by the host, never-expiring (until the operator allows
/// it), no GitHub provider at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_token_failures_carry_the_framework_reason() {
    let Some(app) = app().await else { return };
    let (mut alice, _team, account) = team_owner(&app, "reasons").await;
    let key = personal_key(&mut alice, json!(["ever-auth:use", "projects:read"])).await;
    let set = |state: &'static str| {
        let account = account.clone();
        let mut client = app.client();
        async move {
            let (status, body) = client
                .call(
                    Method::POST,
                    "/v1/vcs-fake/grant",
                    Some(json!({ "account": account, "state": state })),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    };
    let ask = |app: &App, key: String| {
        let router = app.assembled.router.clone();
        async move {
            let response = router
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/v1/ever-auth/github-token")
                        .header(header::AUTHORIZATION, format!("Bearer {key}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let kind = response.headers()[header::CONTENT_TYPE].clone();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                kind,
                serde_json::from_slice::<Value>(&bytes).unwrap(),
            )
        }
    };

    for (state, status, reason) in [
        ("absent", StatusCode::CONFLICT, "token-unavailable"),
        ("revoked", StatusCode::CONFLICT, "token-revoked"),
        ("non-expiring", StatusCode::CONFLICT, "token-unavailable"),
    ] {
        set(state).await;
        let (got, kind, problem) = ask(&app, key.clone()).await;
        assert_eq!(got, status, "{state}: {problem}");
        assert_eq!(kind, "application/problem+json");
        assert_eq!(problem["reason"], reason, "{state}: {problem}");
        assert_eq!(problem["type"], "urn:ever-one:conflict");
    }
    set("absent").await;
    let (_, _, who) = bearer_call(&app, Method::GET, "/v1/ever-auth/whoami", &key, None).await;
    assert_eq!(who["github"]["connected"], false, "{who}");
    assert!(who["authed"]["githubLogin"].is_null());
    // Connected with a token the operator does not hand out: whoami says so up front.
    set("non-expiring").await;
    let (_, _, who) = bearer_call(&app, Method::GET, "/v1/ever-auth/whoami", &key, None).await;
    assert_eq!(who["github"]["connected"], false, "{who}");
    assert_eq!(who["github"]["login"], "fake-user", "{who}");

    // The operator allows tokens that never expire: they come back without an expiry.
    set("non-expiring").await;
    let scratch = std::env::temp_dir().join(format!("one-everauth-{}", ulid::Ulid::new()));
    let Some(lenient) = served_app(
        &scratch,
        json!({ "ever-auth": { "github_provider": "fake", "allow_non_expiring_tokens": true } }),
    )
    .await
    else {
        return;
    };
    let (status, _, token) = ask(&lenient, key.clone()).await;
    assert_eq!(status, StatusCode::OK, "{token}");
    assert!(token["expires_at"].is_null());
    let (_, _, who) = bearer_call(&lenient, Method::GET, "/v1/ever-auth/whoami", &key, None).await;
    assert_eq!(who["github"]["connected"], true, "allowed: {who}");
    drop(lenient);

    // No Git host behind the operation.
    let Some(bare) = served_app(
        &scratch,
        json!({ "ever-auth": { "github_provider": "nope" } }),
    )
    .await
    else {
        return;
    };
    set("connected").await;
    let (status, kind, problem) = ask(&bare, key.clone()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{problem}");
    assert_eq!(kind, "application/problem+json");
    assert_eq!(problem["type"], "urn:ever-one:not-configured");
    assert_eq!(problem["reason"], "token-unavailable");
    let (status, _, _) = ask(&app, key).await;
    assert_eq!(status, StatusCode::OK, "connected again");
    let _ = std::fs::remove_dir_all(scratch);
}

/// Spec 009 decision 10: limits count per credential, never per address. The 31st token request
/// in a minute is refused with `Retry-After`; another credential of the same person still works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ever_auth_requests_are_rate_limited_per_credential() {
    let Some(app) = app().await else { return };
    let (mut alice, _team, _) = team_owner(&app, "limits").await;
    let first = personal_key(&mut alice, json!(["ever-auth:use"])).await;
    let second = personal_key(&mut alice, json!(["ever-auth:use"])).await;
    // All thirty-one inside one fixed window.
    let into_minute = time::OffsetDateTime::now_utc().second();
    if into_minute > 40 {
        tokio::time::sleep(std::time::Duration::from_secs(u64::from(61 - into_minute))).await;
    }
    for n in 0..30 {
        let (status, _, body) = bearer_call(
            &app,
            Method::POST,
            "/v1/ever-auth/github-token",
            &first,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "request {n}: {body}");
    }
    let (status, headers, problem) = bearer_call(
        &app,
        Method::POST,
        "/v1/ever-auth/github-token",
        &first,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{problem}");
    assert_eq!(headers[header::CONTENT_TYPE], "application/problem+json");
    let retry: u64 = headers[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&retry), "{retry}");
    let (status, _, body) = bearer_call(
        &app,
        Method::POST,
        "/v1/ever-auth/github-token",
        &second,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "another credential: {body}");
}

/// Spec 009 decision 7: the approver can untick a requested scope (the key then lacks it), and
/// can neither add one nobody asked for nor approve none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_login_approver_can_drop_scopes() {
    let Some(app) = app().await else { return };
    let (mut alice, _team, _) = team_owner(&app, "narrow").await;
    let key = device_key(
        &app,
        &mut alice,
        "project:read github:token",
        Some(json!(["project:read"])),
    )
    .await;
    let (status, _, who) = bearer_call(&app, Method::GET, "/v1/ever-auth/whoami", &key, None).await;
    assert_eq!(status, StatusCode::OK, "{who}");
    assert!(!lists(&who["permissions"], "ever-auth:use"), "{who}");
    assert!(lists(&who["permissions"], "projects:read"));
    let (status, _, _) =
        bearer_call(&app, Method::POST, "/v1/ever-auth/github-token", &key, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (_, code) = form_post(
        &app,
        "/oauth/device/code",
        "client_id=ever-cli&scope=project%3Aread+github%3Atoken",
    )
    .await;
    let user = code["user_code"].as_str().unwrap().to_owned();
    let (status, pending) = alice
        .call(Method::GET, &format!("/v1/cli/device?code={user}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{pending}");
    assert_eq!(
        pending["scope_permissions"]["github:token"],
        json!(["ever-auth:use"])
    );
    for scopes in [json!(["project:read", "project:deploy"]), json!([])] {
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/cli/device",
                Some(json!({ "code": user, "approve": true, "scopes": scopes })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{scopes}: {body}");
    }
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/cli/device",
            Some(json!({ "code": user, "approve": true, "scopes": ["github:token"] })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "still pending after a refusal"
    );

    // A role without `ever-auth:use` cannot grant GitHub access, ticked or not (spec 009
    // decision 16): an explicit choice is refused, no choice keeps the rest.
    let mut vera = join(&app, &mut alice, &unique("vera"), "viewer").await;
    let (_, code) = form_post(
        &app,
        "/oauth/device/code",
        "client_id=ever-cli&scope=project%3Aread+github%3Atoken",
    )
    .await;
    let (status, body) = vera
        .call(
            Method::POST,
            "/v1/cli/device",
            Some(json!({ "code": code["user_code"], "approve": true,
                         "scopes": ["project:read", "github:token"] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let key = device_key(&app, &mut vera, "project:read github:token", None).await;
    let (status, _, who) = bearer_call(&app, Method::GET, "/v1/ever-auth/whoami", &key, None).await;
    assert_eq!(status, StatusCode::OK, "{who}");
    assert!(
        lists(&who["credential"]["scopes"], "projects:read"),
        "{who}"
    );
    assert!(
        !lists(&who["credential"]["scopes"], "ever-auth:use"),
        "a stale page's approval kept only what the role can grant: {who}"
    );
}

/// A stand-in GitHub that rotates refresh tokens as the real one does: each refresh token works
/// once. Answers slowly, so concurrent refreshes overlap. Counts the refreshes it granted.
async fn rotating_github() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::routing::{get, post};

    type Shared = (Arc<AtomicUsize>, Arc<Mutex<String>>);
    async fn token(
        State((granted, current)): State<Shared>,
        axum::Form(form): axum::Form<BTreeMap<String, String>>,
    ) -> axum::Json<Value> {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let mut current = current.lock().unwrap();
        if form.get("refresh_token") != Some(&*current) {
            return axum::Json(json!({ "error": "bad_refresh_token",
                                       "error_description": "already used" }));
        }
        let n = granted.fetch_add(1, Ordering::SeqCst) + 2;
        *current = format!("ghr_{n}");
        axum::Json(
            json!({ "access_token": format!("ghu_{n}"), "refresh_token": *current,
                           "expires_in": 28_800, "refresh_token_expires_in": 15_897_600,
                           "token_type": "bearer" }),
        )
    }
    let granted = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new()
        .route("/login/oauth/access_token", post(token))
        .route(
            "/user",
            get(|| async { axum::Json(json!({ "id": 1, "login": "octo", "avatar_url": null })) }),
        )
        .with_state((granted.clone(), Arc::new(Mutex::new("ghr_1".to_owned()))));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, granted)
}

/// Spec 009 decision 8: two `0` processes asking at once for a stale token refresh it once. The
/// second waits on the account's lock and finds the first one's token; with rotating refresh
/// tokens, a second refresh would have been refused and forced the person to reconnect.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refreshes_are_serialized_per_account() {
    let (base, granted) = rotating_github().await;
    let scratch = std::env::temp_dir().join(format!("one-refresh-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "vcs-github": { "client_id": "cid", "client_secret": "cs",
                                "api_base": base, "web_base": base } }),
    )
    .await
    else {
        return;
    };
    let (_, _, account) = team_owner(&app, "refresh").await;
    let resources = app.assembled.composition.host.resources();
    let sealer = resources
        .get::<std::sync::Arc<ever_one_crypto::Sealer>>()
        .unwrap();
    sqlx::query(
        "INSERT INTO p_vcs_github.connections
             (account_id, github_user_id, login, access_token, refresh_token, expires_at)
         VALUES ($1, '1', 'octo', $2, $3, now() - interval '1 hour')",
    )
    .bind(&account)
    .bind(
        sealer
            .seal_str("ghu_1", &format!("vcs-github:access:{account}"))
            .unwrap(),
    )
    .bind(
        sealer
            .seal_str("ghr_1", &format!("vcs-github:refresh:{account}"))
            .unwrap(),
    )
    .execute(app.inspect())
    .await
    .unwrap();
    let github = resources
        .get::<ever_one_vcs_api::VcsProviders>()
        .unwrap()
        .get("github")
        .unwrap();
    let person: ever_one_core::AccountId = account.parse().unwrap();
    let (a, b) = tokio::join!(
        github.user_grant(person, time::Duration::minutes(15)),
        github.user_grant(person, time::Duration::minutes(15)),
    );
    let (a, b) = (a.unwrap().unwrap(), b.unwrap().unwrap());
    assert_eq!(
        granted.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "one refresh"
    );
    assert_eq!(a.token, "ghu_2");
    assert_eq!(b.token, "ghu_2", "the second found the first one's token");
    assert_eq!(a.login.as_deref(), Some("octo"));
    assert!(
        a.expires_at
            .is_some_and(|e| e > time::OffsetDateTime::now_utc() + time::Duration::hours(7))
    );
    let _ = std::fs::remove_dir_all(scratch);
}

/// Mail waiting in the queue is sealed too, but it is not a declared column. `reseal` moves it to
/// the current key, parked mail included, and leaves a job a worker holds for the next run. Parked
/// mail a held key cannot open is reported and holds no key back; parked mail under a key the ring
/// lacks does, since that key may still open it. The database is shared, so the test reads its own
/// rows rather than counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reseal_moves_waiting_mail_to_the_current_key() {
    use ever_one_crypto::{Sealer, generate_key_spec};
    let Some(app) = app().await else { return };
    let pool = &app.assembled.state.pool;
    let (old, new) = (
        generate_key_spec("old").unwrap(),
        generate_key_spec("new").unwrap(),
    );
    let ring = Sealer::from_spec(&format!("{new},{old}")).unwrap();
    let message = ever_one_mail_api::Message {
        to: unique("queued"),
        subject: "Sign in".into(),
        html: String::new(),
        text: "https://x/auth/verify?token=queued".into(),
        tag: Some("sign-in".into()),
        ..ever_one_mail_api::Message::default()
    };
    let under_old = message
        .sealed_job(&Sealer::from_spec(&old).unwrap())
        .unwrap()
        .payload;
    let under_nobody = message
        .sealed_job(&Sealer::ephemeral().unwrap())
        .unwrap()
        .payload;
    let nobody = Sealer::kid_of(under_nobody["sealed"].as_str().unwrap())
        .unwrap()
        .to_owned();
    // Under a key the ring holds, but sealed for something else: no key will ever open it.
    let damaged = json!({
        "sealed": Sealer::from_spec(&old).unwrap().seal_str("{}", "not-mail").unwrap(),
        "tag": "sign-in",
    });
    // Not due for a day: no worker sends any of them while the test looks.
    let later = time::OffsetDateTime::now_utc() + time::Duration::days(1);
    let insert = |payload: &Value, claimed: bool, parked: bool| {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO one_job (kind, payload, run_at, claimed_at, parked_at)
             VALUES ('mail.send', $1, $2, CASE WHEN $3 THEN now() END,
                     CASE WHEN $4 THEN now() END)
             RETURNING id",
        )
        .bind(payload.clone())
        .bind(later)
        .bind(claimed)
        .bind(parked)
        .fetch_one(pool)
    };
    let waiting = insert(&under_old, false, false).await.unwrap();
    let held = insert(&under_old, true, false).await.unwrap();
    let parked = insert(&under_old, false, true).await.unwrap();
    let lost = insert(&under_nobody, false, true).await.unwrap();
    let broken = insert(&damaged, false, true).await.unwrap();
    let kid = |id: i64| async move {
        let payload = sqlx::query_scalar::<_, Value>("SELECT payload FROM one_job WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        let sealed = payload["sealed"].as_str().unwrap().to_owned();
        (Sealer::kid_of(&sealed).unwrap().to_owned(), sealed)
    };

    let dry = crate::reseal::reseal_queued_mail(pool, &ring, true).await;
    assert!(dry.error.is_none(), "{dry:?}");
    assert!(dry.found.get("old").copied().unwrap_or(0) >= 3, "{dry:?}");
    assert!(dry.parked >= 1 && dry.left(true), "{dry:?}");
    assert_eq!(dry.parked_unheld.get(&nobody), Some(&1), "{dry:?}");
    assert_eq!(kid(waiting).await.0, "old", "a dry run writes nothing");

    let real = crate::reseal::reseal_queued_mail(pool, &ring, false).await;
    assert!(real.error.is_none(), "{real:?}");
    for (id, what) in [(waiting, "waiting"), (parked, "parked")] {
        let (kid, sealed) = kid(id).await;
        assert_eq!(kid, "new", "{what} mail is re-sealed");
        let opened = Sealer::from_spec(&new)
            .unwrap()
            .open_str(&sealed, ever_one_mail_api::SEAL_AAD)
            .unwrap();
        assert!(
            opened.contains("token=queued"),
            "and opens without the old key"
        );
    }
    assert_eq!(kid(held).await.0, "old", "a worker holds it: left alone");
    assert!(
        real.changed_meanwhile >= 1 && real.left(false),
        "so the run is not done: {real:?}"
    );
    assert!(
        real.parked >= 1,
        "parked mail a held key cannot open is reported: {real:?}"
    );
    assert_eq!(
        real.parked_unheld.get(&nobody),
        Some(&1),
        "parked mail under a key the ring lacks is named by that key: {real:?}"
    );
    assert_ne!(kid(lost).await.0, "new");

    // A shell whose ring is only the new key: parked mail under the old one keeps it needed.
    let parked_old = insert(&under_old, false, true).await.unwrap();
    let new_only = Sealer::from_spec(&new).unwrap();
    let report = crate::reseal::reseal_queued_mail(pool, &new_only, true).await;
    assert!(
        report.parked_unheld.get("old").copied().unwrap_or(0) >= 1 && report.left(true),
        "never reported as safe to drop: {report:?}"
    );
    let report = crate::reseal::reseal_queued_mail(pool, &new_only, false).await;
    assert!(report.left(false), "{report:?}");
    assert_eq!(kid(parked_old).await.0, "old", "and left as it is");

    sqlx::query("DELETE FROM one_job WHERE id = ANY($1)")
        .bind(vec![waiting, held, parked, lost, broken, parked_old])
        .execute(pool)
        .await
        .unwrap();
}

/// Durable consumers with more than one worker: passes of one consumer run one at a time under
/// its lock, so two workers draining the same events hand each to the consumer exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workers_hand_a_consumer_each_event_once() {
    use std::sync::{Arc, Mutex};

    /// Counts the events of one topic it is handed; slow enough that passes would overlap.
    struct Counting {
        name: &'static str,
        topic: String,
        seen: Mutex<BTreeMap<String, u32>>,
    }

    #[async_trait::async_trait]
    impl ever_one_plugin_api::EventConsumer for Counting {
        fn name(&self) -> &'static str {
            self.name
        }

        fn wants(&self, event_type: &str) -> bool {
            event_type == "test.counted"
        }

        async fn handle(
            &self,
            event: &ever_one_core::Event,
        ) -> Result<(), ever_one_core::OneError> {
            if event.topic == self.topic {
                *self
                    .seen
                    .lock()
                    .unwrap()
                    .entry(event.id.to_string())
                    .or_default() += 1;
                tokio::time::sleep(std::time::Duration::from_millis(3)).await;
            }
            Ok(())
        }
    }

    const EVENTS: usize = 40;
    let Some(app) = app().await else { return };
    let pool = app.assembled.state.pool.clone();
    let run = ulid::Ulid::new().to_string().to_lowercase();
    let consumer = Arc::new(Counting {
        name: Box::leak(format!("test.count.{run}").into_boxed_str()),
        topic: format!("test:{run}"),
        seen: Mutex::new(BTreeMap::new()),
    });
    // The first pass pins the new consumer's cursor at "now".
    consume_once(&pool, consumer.as_ref(), WhenBusy::Wait)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    for n in 0..EVENTS {
        ever_one_db::OutboxWriter::append(
            &mut tx,
            &ever_one_core::PendingEvent::new(
                consumer.topic.clone(),
                "test.counted",
                json!({ "n": n }),
            ),
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();

    // Each worker is a process of its own, with its own pool on the shared database, connecting as
    // the app does (in a role mode, the core login with its derived password). Two connections
    // each: a pass holds one for its lock and borrows a second. They take no slot of the suite's
    // budget: waiting for a second slot while holding this app's could wait forever behind a test
    // that asks for two at once (`ONE_E2E_APPS_AT_ONCE=2`).
    let options = (*app.assembled.state.pool.connect_options()).clone();
    let deadline = tokio::time::Instant::now() + GIVE_UP;
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .connect_lazy_with(options.clone());
            let consumer = consumer.clone();
            tokio::spawn(async move {
                while consumer.seen.lock().unwrap().len() < EVENTS
                    && tokio::time::Instant::now() < deadline
                {
                    consume_once(&pool, consumer.as_ref(), WhenBusy::Skip)
                        .await
                        .unwrap();
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    let mut failed = None;
    for worker in workers {
        if let Err(error) = worker.await {
            failed = Some(error);
        }
    }
    sqlx::query("DELETE FROM one_consumer_offsets WHERE consumer = $1")
        .bind(consumer.name)
        .execute(app.inspect())
        .await
        .unwrap();
    if let Some(error) = failed {
        std::panic::resume_unwind(error.into_panic());
    }
    let seen = consumer.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), EVENTS, "every event is handled");
    let twice: Vec<_> = seen.iter().filter(|(_, n)| **n != 1).collect();
    assert!(twice.is_empty(), "and none more than once: {twice:?}");
}

/// A durable consumer never moves past an event whose transaction is still open. An event written
/// first but committed after a later one is handed over once it commits, in writing order; with a
/// cursor on ids alone, the later event would have moved the cursor past it for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_committed_late_is_never_skipped() {
    use std::sync::Mutex;

    /// Records the ids of the events under one topic prefix it is handed, in order.
    struct Recording {
        name: &'static str,
        topic: String,
        seen: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl ever_one_plugin_api::EventConsumer for Recording {
        fn name(&self) -> &'static str {
            self.name
        }

        fn wants(&self, event_type: &str) -> bool {
            event_type == "test.recorded"
        }

        async fn handle(
            &self,
            event: &ever_one_core::Event,
        ) -> Result<(), ever_one_core::OneError> {
            if event.topic.starts_with(&self.topic) {
                self.seen.lock().unwrap().push(event.id.to_string());
            }
            Ok(())
        }
    }

    let Some(app) = app().await else { return };
    let pool = app.assembled.state.pool.clone();
    let run = ulid::Ulid::new().to_string().to_lowercase();
    let consumer = Recording {
        name: Box::leak(format!("test.late.{run}").into_boxed_str()),
        topic: format!("test:{run}"),
        seen: Mutex::new(Vec::new()),
    };
    let seen = || consumer.seen.lock().unwrap().clone();
    // Two topics: appends to one topic serialize on its sequence row, so only events of different
    // topics can commit out of writing order.
    let event = |n: u32| {
        ever_one_core::PendingEvent::new(
            format!("{}:{n}", consumer.topic),
            "test.recorded",
            json!({ "n": n }),
        )
    };
    // The first pass pins the new consumer's cursor at "now".
    consume_once(&pool, &consumer, WhenBusy::Wait)
        .await
        .unwrap();

    // The first event's transaction stays open while a second one, written after it, commits.
    let mut early = pool.begin().await.unwrap();
    let first = ever_one_db::OutboxWriter::append(&mut early, &event(1))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let mut late = pool.begin().await.unwrap();
    let second = ever_one_db::OutboxWriter::append(&mut late, &event(2))
        .await
        .unwrap();
    late.commit().await.unwrap();
    assert!(first.id < second.id, "ids follow writing order here");
    consume_once(&pool, &consumer, WhenBusy::Wait)
        .await
        .unwrap();
    assert_eq!(
        seen(),
        Vec::<String>::new(),
        "nothing is handed over while an earlier writer is open"
    );

    early.commit().await.unwrap();
    let deadline = tokio::time::Instant::now() + GIVE_UP;
    while seen().len() < 2 && tokio::time::Instant::now() < deadline {
        consume_once(&pool, &consumer, WhenBusy::Wait)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    sqlx::query("DELETE FROM one_consumer_offsets WHERE consumer = $1")
        .bind(consumer.name)
        .execute(app.inspect())
        .await
        .unwrap();
    assert_eq!(
        seen(),
        [first.id.to_string(), second.id.to_string()],
        "both, in writing order"
    );
}

/// A pass is handed to its consumer at once (`handle_batch`). When it stops at an event, the events
/// before it stay handled, the failure is recorded on that event, and the next pass starts at it
/// and goes on past it: each event is handled once, in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_that_stops_at_an_event_resumes_at_it() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Records the `n` of each event of its topic it is handed; fails `n == 2` the first time.
    struct Failing {
        name: &'static str,
        topic: String,
        seen: Mutex<Vec<u64>>,
        failed: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ever_one_plugin_api::EventConsumer for Failing {
        fn name(&self) -> &'static str {
            self.name
        }

        fn wants(&self, event_type: &str) -> bool {
            event_type == "test.batched"
        }

        async fn handle(
            &self,
            event: &ever_one_core::Event,
        ) -> Result<(), ever_one_core::OneError> {
            if event.topic != self.topic {
                return Ok(());
            }
            let n = event.data["n"].as_u64().unwrap_or_default();
            if n == 2 && !self.failed.swap(true, Ordering::SeqCst) {
                return Err(ever_one_core::OneError::internal(
                    "the third event fails once",
                ));
            }
            self.seen.lock().unwrap().push(n);
            Ok(())
        }
    }

    let Some(app) = app().await else { return };
    let pool = app.assembled.state.pool.clone();
    let run = ulid::Ulid::new().to_string().to_lowercase();
    let consumer = Failing {
        name: Box::leak(format!("test.batch.{run}").into_boxed_str()),
        topic: format!("test:{run}"),
        seen: Mutex::new(Vec::new()),
        failed: AtomicBool::new(false),
    };
    let seen = || consumer.seen.lock().unwrap().clone();
    // The first pass pins the new consumer's cursor at "now".
    consume_once(&pool, &consumer, WhenBusy::Wait)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    for n in 0..5 {
        ever_one_db::OutboxWriter::append(
            &mut tx,
            &ever_one_core::PendingEvent::new(
                consumer.topic.clone(),
                "test.batched",
                json!({ "n": n }),
            ),
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();

    // Passes until one stops (other tests' events may come first).
    let deadline = tokio::time::Instant::now() + GIVE_UP;
    let mut stopped = false;
    while !stopped && tokio::time::Instant::now() < deadline {
        stopped = consume_once(&pool, &consumer, WhenBusy::Wait)
            .await
            .is_err();
    }
    assert!(stopped, "the pass reports the failure");
    assert_eq!(seen(), [0, 1], "the events before it stay handled");
    let attempts: i32 =
        sqlx::query_scalar("SELECT attempts FROM one_consumer_failures WHERE consumer = $1")
            .bind(consumer.name)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(attempts, 1, "the failure is recorded on that event");
    while seen().len() < 5 && tokio::time::Instant::now() < deadline {
        consume_once(&pool, &consumer, WhenBusy::Wait)
            .await
            .unwrap();
    }
    for table in ["one_consumer_offsets", "one_consumer_failures"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE consumer = $1"
        )))
        .bind(consumer.name)
        .execute(app.inspect())
        .await
        .unwrap();
    }
    assert_eq!(
        seen(),
        [0, 1, 2, 3, 4],
        "the next pass starts at it, and each is handled once, in order"
    );
}

/// Durable consumers read transactions in numeric order. Their ids are 64-bit numbers, and as text
/// `10` sorts before `9`: a batch that sorted them so would move the cursor past `9` for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn durable_consumers_read_transactions_in_numeric_order() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let topic = format!("test:{}", ulid::Ulid::new().to_string().to_lowercase());
    // Two events written by transactions 9 and 10, long finished (every cursor is past them).
    let ids: Vec<String> = (0..2).map(|_| ulid::Ulid::new().to_string()).collect();
    for (n, (id, xid)) in ids.iter().zip(["10", "9"]).enumerate() {
        sqlx::query(
            "INSERT INTO one_outbox (id, topic, seq, event_type, data, xid, dispatched_at)
             VALUES ($1, $2, $3, 'test.ordered', '{}', $4::xid8, now())",
        )
        .bind(id)
        .bind(&topic)
        .bind(i64::try_from(n).unwrap() + 1)
        .bind(xid)
        .execute(pool)
        .await
        .unwrap();
    }
    let mut conn = app.assembled.state.pool.acquire().await.unwrap();
    let after = ever_one_db::ConsumerCursor {
        xid: "8".into(),
        id: String::new(),
    };
    let batch = ever_one_db::read_after(&mut conn, &after, 1).await;
    drop(conn);
    sqlx::query("DELETE FROM one_outbox WHERE topic = $1")
        .bind(&topic)
        .execute(pool)
        .await
        .unwrap();
    let batch = batch.unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].0.xid, "9", "transaction 9 comes before 10");
    assert_eq!(batch[0].1.id.to_string(), ids[1]);
}
