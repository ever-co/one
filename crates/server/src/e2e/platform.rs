//! Spec 014: the Ever One platform plugins (provisioner, its backends, agent runtime, inference
//! gateway) in the assembled application, against real Postgres.

use axum::http::{Method, StatusCode};
use ever_one_plugin_api::{PluginId, PluginState};
use ever_one_provisioner_api::ProvisionerBackends;
use serde_json::json;

use super::{app, app_with};

/// The six plugins of spec 014, in the order the composition adds them.
const PLATFORM_PLUGINS: [&str; 6] = [
    "provisioner-k8s",
    "provisioner-hetzner",
    "provisioner-proxmox",
    "provisioner",
    "agent-runtime",
    "inference-gateway",
];

fn backends(app: &super::App) -> ProvisionerBackends {
    app.assembled
        .composition
        .host
        .resources_for(PluginId::new("provisioner"))
        .get::<ProvisionerBackends>()
        .expect("the composition root provides the backend slot")
}

/// A0-1, A0-4: with no configuration the six plugins load and become active, the backends register
/// nothing, and the boot stays green.
#[tokio::test(flavor = "multi_thread")]
async fn ever_platform_plugins_load_inert_without_configuration() {
    let Some(app) = app().await else { return };
    let (status, listing) = app.client().call(Method::GET, "/v1/plugins", None).await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    for id in PLATFORM_PLUGINS {
        assert!(
            listing
                .as_array()
                .expect("a list")
                .iter()
                .any(|p| p["id"] == id),
            "{id} is not in the build: {listing}"
        );
        assert_eq!(
            app.assembled.composition.host.state(PluginId::new(id)),
            Some(PluginState::Active),
            "{id}"
        );
    }
    assert!(
        backends(&app).list().is_empty(),
        "a backend registers only when enabled"
    );
}

/// A0-1, A0-2 (spec 015 A4-1): enabled, each backend registers with its isolation modes and what it
/// implements; Kubernetes offers the `gVisor` sandbox by default.
#[tokio::test(flavor = "multi_thread")]
async fn enabled_backends_register_with_what_they_implement() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({
            "provisioner-k8s": { "enabled": true },
            "provisioner-hetzner": { "enabled": true },
            "provisioner-proxmox": { "enabled": true }
        }),
    )
    .await
    else {
        return;
    };
    let list = backends(&app).list();
    let names: Vec<&str> = list.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, vec!["hetzner", "k8s", "proxmox"]);
    // Spec 015: Hetzner and Proxmox implement their PS §3.5 / §3.6 calls; Kubernetes implements
    // none.
    let implemented = |name: &str| {
        list.iter()
            .find(|b| b.name == name)
            .map(|b| b.implemented.clone())
            .unwrap_or_default()
    };
    assert!(implemented("hetzner").contains(&"create"));
    assert!(!implemented("hetzner").contains(&"deliver_enrollment"));
    assert!(implemented("proxmox").contains(&"deliver_enrollment"));
    assert!(
        implemented("k8s").is_empty(),
        "k8s claims operations it does not have"
    );
    let k8s = list.iter().find(|b| b.name == "k8s").expect("k8s");
    assert_eq!(
        k8s.isolation_modes,
        vec![ever_one_provisioner_api::Isolation::Sandbox]
    );
}

// ── The real service through the platform listener ────────────────────────────────────────

use ever_one_platform_client::{ClientConfig, ClientError, PlatformClient};
use ever_one_platform_conformance::{Subjects, fixture};
use ever_one_provisioner_mocks::{HcloudConfig, HcloudMock, PveConfig, PveMock, S3Config, S3Mock};
use tokio_util::sync::CancellationToken;

use crate::platform::{DevCa, Issued};

/// The lifecycle cases the real service may skip, and why each stays (spec 014 decision 20). A new
/// skip fails; a removed one should shrink this list. Spec 015 (machines v0 on the Hetzner and
/// Proxmox doubles) makes `create_is_idempotent`, `quota_counts_machines`, `batch_fan_out` and
/// `hibernate_needs_an_export` run; spec 017 (the gateway v0) `inference_registration_and_kill`
/// (capture is its own case); spec 018 (provisioner v1) `machine_create_run_destroy` (its exports
/// are their own case) and `cost_report_and_statement`; spec 019 (export before destroy)
/// `export_then_destroy`.
const ALLOWED_SKIPS: [&str; 2] = [
    "lifecycle.tenant_owned_target", // tenant-owned targets: later work (spec 015 decision 26)
    "lifecycle.inference_capture",   // spec 017 decision 24: v0 stores no body
];

/// A served app with its platform listener on `127.0.0.1:<port>`, a dev CA and its certificates,
/// the Hetzner and Proxmox API doubles its platform targets point at (spec 015 decision 26), and the
/// S3 double its archive store points at (spec 019).
struct Platform {
    app: super::App,
    base: String,
    ca: DevCa,
    cancel: CancellationToken,
    hcloud: HcloudMock,
    pve: PveMock,
    s3: S3Mock,
}

/// The S3 double's bucket.
const BUCKET: &str = "ever-one-archive-test";

/// The S3 double's credentials: the values of two variables every `cargo test` process has, so the
/// archive client signs with real SigV4 that the double checks (no secret anywhere).
fn s3_config() -> S3Config {
    S3Config {
        access_key: env!("CARGO_PKG_NAME").to_owned(),
        secret_key: env!("CARGO_PKG_VERSION").to_owned(),
        buckets: vec![BUCKET.to_owned()],
        ..S3Config::default()
    }
}

/// The fixture's plugin configuration with the targets on the doubles and fast timings: tokens
/// come from a variable every process has (`PATH`), which the doubles accept as any token.
fn on_the_doubles(
    mut config: serde_json::Value,
    hcloud: &HcloudMock,
    pve: &PveMock,
    s3: (&S3Mock, &str),
) -> serde_json::Value {
    if let Some(targets) = config["provisioner"]["platform_targets"].as_array_mut() {
        for target in targets {
            let backend = target["backend"].as_str().unwrap_or_default().to_owned();
            match backend.as_str() {
                "hetzner" => {
                    target["config"] =
                        json!({ "api_url": hcloud.base_url, "token_env": "PATH", "env": "dev" });
                }
                "proxmox" => {
                    target["config"] = json!({
                        "api_url": pve.base_url, "token_id_env": "PATH", "token_secret_env": "PATH",
                        "tls_fingerprint": pve.fingerprint, "env": "dev", "agent_timeout_s": 120
                    });
                }
                _ => {}
            }
        }
    }
    config["provisioner"]["driver"] = json!({ "poll_ms": 50, "running_timeout_s": 120 });
    // Spec 018: identity on an e2e Instance CA with the memory OpenBao and tailnet; cost in USD.
    let (cert_file, key_file) = instance_ca_files();
    config["provisioner"]["instance_ca"] = json!({ "cert_file": cert_file, "key_file": key_file });
    config["provisioner"]["bao"] = json!({ "kind": "memory" });
    config["provisioner"]["tailnet"] = json!({ "kind": "memory" });
    config["provisioner"]["allow_memory_identity"] = json!(true);
    config["provisioner"]["fx_eur_usd"] = json!("1.08");
    config["provisioner"]["endpoints"] = json!({ "bao_edge": "https://bao-edge.e2e.invalid", "inference": "https://inference.e2e.invalid", "loki": "https://loki.e2e.invalid" });
    config["provisioner-hetzner"] = json!({ "enabled": true, "action_poll_ms": 20 });
    config["provisioner-proxmox"] = json!({ "enabled": true, "task_poll_ms": 20 });
    // Spec 019: the archive on the S3 double, small parts; the retention test checks every second.
    let (s3, store) = s3;
    let (_, _, region) = s3.credentials();
    config["provisioner"]["archive"] = json!({
        "stores": [{ "name": store, "residency_codes": ["*"], "endpoint": s3.base_url, "region": region,
                     "bucket": BUCKET, "access_key_env": "CARGO_PKG_NAME", "secret_key_env": "CARGO_PKG_VERSION" }],
        "part_size_mb": 5, "max_parts": 8, "retention_interval_s": 3600
    });
    config
}

/// Leaves a service one Hetzner target, with a name of its own.
///
/// The services of a test run share one database, and each takes over a wipe on its targets that
/// nobody runs yet. With a shared target name another test's service can be quicker than this one:
/// it looks at its own empty doubles, and a wipe that has to fail passes.
fn own_target(provisioner: &mut serde_json::Value) {
    let name = format!("own-{}", run_id());
    if let Some(targets) = provisioner["platform_targets"].as_array_mut() {
        targets.retain(|t| t["target_id"] == "conf-hetzner-eu");
        for t in targets.iter_mut() {
            t["target_id"] = json!(name);
        }
    }
}

/// A fresh Instance CA for one app, written to the temp directory (PEM files the provisioner reads).
fn instance_ca_files() -> (String, String) {
    let ca = DevCa::new("e2e Instance CA").expect("instance CA");
    let dir = std::env::temp_dir().join(format!("ever-one-e2e-ca-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).expect("ca dir");
    let cert = dir.join("ca.pem");
    let key = dir.join("ca.key");
    std::fs::write(&cert, ca.pem()).expect("ca cert");
    std::fs::write(&key, ca.key_pem()).expect("ca key");
    (
        cert.to_string_lossy().into_owned(),
        key.to_string_lossy().into_owned(),
    )
}

impl Drop for Platform {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Platform {
    async fn start() -> Option<Self> {
        Self::start_with(|_| {}).await
    }

    /// [`Self::start`] with the provisioner's configuration changed by `edit`.
    async fn start_with(edit: impl FnOnce(&mut serde_json::Value)) -> Option<Self> {
        let hcloud = HcloudMock::spawn(HcloudConfig {
            accept_any_token: true,
            ..HcloudConfig::default()
        })
        .await
        .expect("the Hetzner double");
        let pve = PveMock::spawn(PveConfig {
            accept_any_token: true,
            ..PveConfig::default()
        })
        .await
        .expect("the Proxmox double");
        let s3 = S3Mock::spawn(s3_config()).await.expect("the S3 double");
        let store = format!("e2e-{}", ulid::Ulid::new().to_string().to_ascii_lowercase());
        let mut config = on_the_doubles(
            fixture::service_plugin_config(),
            &hcloud,
            &pve,
            (&s3, &store),
        );
        edit(&mut config["provisioner"]);
        let app = app_with("http://localhost:8970", config).await?;
        let ca = DevCa::new("e2e platform CA").expect("ca");
        let server = ca
            .server(&["127.0.0.1".to_owned(), "localhost".to_owned()])
            .expect("server certificate");
        let tls = crate::platform::tls_config(
            server.cert_pem.as_bytes(),
            server.key_pem.as_bytes(),
            ca.pem().as_bytes(),
        )
        .expect("tls");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!(
            "https://127.0.0.1:{}",
            listener.local_addr().expect("addr").port()
        );
        let cancel = CancellationToken::new();
        tokio::spawn(crate::platform::serve_on(
            listener,
            tls,
            crate::platform::router(&app.assembled.composition),
            "one.ever.co".to_owned(),
            "dev".to_owned(),
            cancel.clone(),
        ));
        Some(Self {
            app,
            base,
            ca,
            cancel,
            hcloud,
            pve,
            s3,
        })
    }

    fn client(&self, identity: Option<&Issued>) -> PlatformClient {
        let mut config = ClientConfig::new(&self.base).with_ca(self.ca.pem().as_bytes());
        if let Some(issued) = identity {
            config = config.with_identity(issued.cert_pem.as_bytes(), issued.key_pem.as_bytes());
        }
        PlatformClient::new(config).expect("client")
    }

    fn caller(&self, name: &str, env: &str) -> PlatformClient {
        let issued = self
            .ca
            .caller("one.ever.co", name, env)
            .expect("caller certificate");
        self.client(Some(&issued))
    }
}

/// Spec 014 A5-3, A5-4, A5-5: the same conformance suite `platform-fake` passes, against the real
/// service on real Postgres through the real mTLS listener: every core case passes (a second
/// consumer isolated by tenant and quota among them), and only the named lifecycle cases skip.
#[tokio::test(flavor = "multi_thread")]
async fn the_real_service_passes_the_conformance_suite() {
    let Some(platform) = Platform::start().await else {
        return;
    };
    let subjects = Subjects {
        a: platform.caller(fixture::CALLER_A, "dev"),
        b: platform.caller(fixture::CALLER_B, "dev"),
        stranger: platform.caller(fixture::STRANGER, "dev"),
        anonymous: platform.client(None),
    };
    let run_id = ulid::Ulid::new().to_string()[18..].to_owned();
    let report = ever_one_platform_conformance::run(&subjects, &run_id).await;
    eprintln!("{}", report.summary());
    assert!(
        report.core_passed_and_skips_within(&ALLOWED_SKIPS),
        "the real service must pass the core tier and skip only {ALLOWED_SKIPS:?}:\n{}",
        report.summary()
    );
    assert!(
        report.cases.len() >= 30,
        "the suite ran: {}",
        report.cases.len()
    );
}

/// Spec 014 A5-2: the listener's refusals — no certificate → 401; a certificate for another
/// environment → 401; a caller registered with neither API → 403; a certificate from another CA
/// → the handshake fails.
#[tokio::test(flavor = "multi_thread")]
async fn the_listener_refuses_by_certificate() {
    let Some(platform) = Platform::start().await else {
        return;
    };
    let anonymous = platform
        .client(None)
        .raw("GET", "/v1/tenants/t/quota", None, None)
        .await
        .expect("answer");
    assert_eq!(anonymous.status, 401, "{:?}", anonymous.body);
    assert_eq!(anonymous.body["code"], "unauthorized");

    let prod = platform
        .caller(fixture::CALLER_A, "prod")
        .raw("GET", "/v1/tenants/t/quota", None, None)
        .await
        .expect("answer");
    assert_eq!(
        prod.status, 401,
        "a prod certificate on a dev listener: {:?}",
        prod.body
    );
    assert!(
        prod.body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("environment"),
        "{:?}",
        prod.body
    );

    let stranger = platform
        .caller(fixture::STRANGER, "dev")
        .raw("GET", "/v1/tenants/t/quota", None, None)
        .await
        .expect("answer");
    assert_eq!(stranger.status, 403, "{:?}", stranger.body);

    let other_ca = DevCa::new("someone else's CA").expect("ca");
    let forged = other_ca
        .caller("one.ever.co", fixture::CALLER_A, "dev")
        .expect("forged");
    let refused = platform
        .client(Some(&forged))
        .raw("GET", "/v1/tenants/t/quota", None, None)
        .await;
    assert!(
        matches!(refused, Err(ClientError::Transport(_))),
        "a certificate from another CA never gets an answer: {refused:?}"
    );

    // The public listener serves none of it.
    let (status, _) = platform
        .app
        .client()
        .call(Method::GET, "/v1/tenants/t/quota", None)
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the platform API is not on the public listener"
    );
}

/// Spec 014 A5-9: tenants are rows per caller, and every write is audited with the caller and
/// the human subject.
#[tokio::test(flavor = "multi_thread")]
async fn rows_are_caller_scoped_and_audited() {
    let Some(platform) = Platform::start().await else {
        return;
    };
    let tenant = format!("rows-{}", &ulid::Ulid::new().to_string()[18..]).to_lowercase();
    let issued = platform
        .ca
        .caller("one.ever.co", fixture::CALLER_A, "dev")
        .expect("caller");
    let a = PlatformClient::new(
        ClientConfig::new(&platform.base)
            .with_ca(platform.ca.pem().as_bytes())
            .with_identity(issued.cert_pem.as_bytes(), issued.key_pem.as_bytes())
            .subject("staff:ana@example.test"),
    )
    .expect("client");
    let b = platform.caller(fixture::CALLER_B, "dev");
    let quota = |n| ever_one_platform_api::provisioner::TenantQuota {
        max_machines: Some(n),
        ..Default::default()
    };
    a.put_tenant_quota(&tenant, &quota(4), None)
        .await
        .expect("A");
    b.put_tenant_quota(&tenant, &quota(1), None)
        .await
        .expect("B");
    let rows: Vec<(String, i32)> = sqlx::query_as(
        "SELECT t.caller, q.max_machines FROM p_provisioner.tenants t
           JOIN p_provisioner.tenant_quotas q USING (caller, tenant_id)
          WHERE t.tenant_id = $1 ORDER BY t.caller",
    )
    .bind(&tenant)
    .fetch_all(platform.app.inspect())
    .await
    .expect("rows");
    assert_eq!(
        rows,
        vec![
            (fixture::CALLER_A.to_owned(), 4),
            (fixture::CALLER_B.to_owned(), 1)
        ]
    );
    let audit: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT data FROM one_audit WHERE action = 'provisioner.quota_set' AND target = $1",
    )
    .bind(format!("{}/{tenant}", fixture::CALLER_A))
    .fetch_all(platform.app.inspect())
    .await
    .expect("audit");
    assert_eq!(audit.len(), 1, "one write, one audit row");
    assert_eq!(audit[0]["caller"], fixture::CALLER_A);
    assert_eq!(audit[0]["subject"], "staff:ana@example.test");
}

// ── spec 015: machines v0 on the Hetzner and Proxmox doubles ──────────────────────────────

use std::time::Duration;

use ever_one_platform_api::provisioner::{
    DestroyRequest, HibernateRequest, JobView, MachineSpec, MachineState, MachineView, StopRequest,
    TenantQuota,
};

fn run_id() -> String {
    ulid::Ulid::new().to_string()[16..].to_lowercase()
}

fn quota(machines: u32) -> TenantQuota {
    TenantQuota {
        max_machines: Some(machines),
        ..TenantQuota::default()
    }
}

fn machine_spec(
    tenant: &str,
    instance: &str,
    token: &str,
    residency: &str,
    backend: &str,
) -> MachineSpec {
    serde_json::from_value(json!({
        "instance_id": instance, "tenant_id": tenant, "client_id": "client-1",
        "labels": { "engagement": "eng-1", "agent": "test-echo", "tier": "senior" },
        "managed": true, "mode": "production", "residency": residency, "backend": backend,
        "machine": { "disk_gb": 80 },
        "enrollment": { "token": token, "expires_at": "2030-01-01T00:00:00Z" }
    }))
    .expect("a machine spec")
}

fn destroy_request(reason: &str, mode: &str) -> DestroyRequest {
    DestroyRequest {
        reason: reason.into(),
        approval_refs: vec!["apr-1".into()],
        export_id: None,
        mode: mode.into(),
    }
}

/// Polls the machine until it is in `state`; a failure on the way fails the test.
async fn until_state(client: &PlatformClient, id: &str, state: MachineState) -> MachineView {
    for _ in 0..super::looks(100) {
        let view = client.machine(id).await.expect("GET machine");
        if view.state == state {
            return view;
        }
        assert!(
            view.state != MachineState::Failed,
            "{id} failed on its way to {state:?}: {view:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{id} never reached {state:?}");
}

/// [`until_state`], and a failure names its job's steps and the machine's events (the step and
/// code of `machine.failed`), read from the database: a red CI run then says why.
async fn until_state_explained(
    platform: &Platform,
    client: &PlatformClient,
    id: &str,
    state: MachineState,
) -> MachineView {
    for _ in 0..super::looks(100) {
        let view = client.machine(id).await.expect("GET machine");
        if view.state == state {
            return view;
        }
        if view.state == MachineState::Failed {
            // The state, the `machine.failed` event and the job's end are separate writes: wait for
            // the job to end, so the message carries its step and error.
            for _ in 0..super::looks(100) {
                let running: Result<i64, _> = sqlx::query_scalar(
                    "SELECT count(*) FROM p_provisioner.machine_jobs WHERE machine_id = $1 AND state = 'running'",
                )
                .bind(id)
                .fetch_one(platform.app.inspect())
                .await;
                if !matches!(running, Ok(n) if n > 0) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let jobs: Result<Vec<(String, serde_json::Value, Option<String>)>, _> = sqlx::query_as(
                "SELECT kind, steps, last_error FROM p_provisioner.machine_jobs WHERE machine_id = $1 ORDER BY created_at",
            )
            .bind(id)
            .fetch_all(platform.app.inspect())
            .await;
            let events: Result<Vec<(String, serde_json::Value)>, _> = sqlx::query_as(
                "SELECT kind, data FROM p_provisioner.machine_events WHERE machine_id = $1 ORDER BY seq",
            )
            .bind(id)
            .fetch_all(platform.app.inspect())
            .await;
            panic!(
                "{id} failed on its way to {state:?}: {view:?}\njobs: {jobs:?}\nevents: {events:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{id} never reached {state:?}");
}

/// Polls a job until it ends.
async fn until_done(client: &PlatformClient, pjob: &str) -> JobView {
    for _ in 0..super::looks(100) {
        let job = client.job(pjob).await.expect("GET job");
        if job.state != "running" {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{pjob} never ended");
}

fn problem<T: std::fmt::Debug>(result: Result<T, ClientError>) -> ever_one_platform_api::Problem {
    match result {
        Err(ClientError::Problem(p)) => p,
        other => panic!("expected a problem, got {other:?}"),
    }
}

/// Spec 015 decision 18, PS §2A.3: the token reached the machine and no Ever One row holds it.
async fn assert_token_nowhere(platform: &Platform, token: &str) {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 'p_provisioner'",
    )
    .fetch_all(platform.app.inspect())
    .await
    .expect("tables");
    assert!(tables.len() >= 7, "{tables:?}");
    let like = format!("%{token}%");
    for table in tables
        .iter()
        .map(|t| format!("p_provisioner.{t}"))
        .chain(["one_audit".to_owned()])
    {
        let sql = format!("SELECT count(*) FROM {table} t WHERE row_to_json(t)::text LIKE $1");
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(&like)
            .fetch_one(platform.app.inspect())
            .await
            .expect("scan");
        assert_eq!(n, 0, "{table} holds the enrollment token");
    }
}

/// The events of one machine, in order.
async fn kinds(platform: &Platform, machine: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT kind FROM p_provisioner.machine_events WHERE machine_id = $1 ORDER BY seq",
    )
    .bind(machine)
    .fetch_all(platform.app.inspect())
    .await
    .expect("events")
}

/// The caller's newest cursor: every page read until one comes back empty.
async fn newest_cursor(client: &PlatformClient) -> String {
    let mut cursor: Option<String> = None;
    loop {
        let page = client.events(cursor.as_deref(), 0).await.expect("events");
        if page.events.is_empty() {
            return page.cursor;
        }
        cursor = Some(page.cursor);
    }
}

/// Spec 015 A4-5..A4-8 (decisions 18–22) on the Hetzner double: create → running with the token
/// rendered into user-data and stored nowhere; reads are caller-scoped; `:hibernate` and archive
/// destroys meet the export gate; a machine that ran is never `destroy_now`'d; one machine per
/// instance; `:stop` and `:start` drive the backend; an eval runner's `destroy_now` deletes its
/// server and volume (and nothing of the tenant's other machine) and leaves its audit row.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines, reason = "one machine's whole v0 life")]
async fn machines_v0_run_on_the_hetzner_double_and_only_never_enrolled_ones_are_destroyed() {
    let Some(platform) = Platform::start().await else {
        return;
    };
    let run = run_id();
    let a = platform.caller(fixture::CALLER_A, "dev");
    let b = platform.caller(fixture::CALLER_B, "dev");
    let tenant = format!("m0-{run}");
    a.put_tenant_quota(&tenant, &quota(3), None)
        .await
        .expect("tenant");
    let since = newest_cursor(&a).await;
    let token = format!("etie_m0-never-stored-{run}");
    let accepted = a
        .create_machine(
            &machine_spec(&tenant, &format!("ins-m0-{run}"), &token, "eu", "auto"),
            None,
        )
        .await
        .expect("create");
    assert!(accepted.machine_id.starts_with("mch_") && accepted.pjob_id.starts_with("pjob_"));
    let id = accepted.machine_id.clone();
    let view = until_state(&a, &id, MachineState::Running).await;
    assert_eq!(
        (
            view.target_id.as_str(),
            view.backend.as_str(),
            view.isolation
        ),
        (
            "conf-hetzner-eu",
            "hetzner",
            ever_one_platform_api::provisioner::Isolation::Vm
        )
    );
    assert_eq!(
        view.image_version.as_deref(),
        Some("2026.10"),
        "the stable image"
    );
    let server_id = view.provider_server_id.clone().expect("a server");
    let server = platform
        .hcloud
        .servers()
        .into_iter()
        .find(|s| s["id"].as_u64().map(|v| v.to_string()).as_ref() == Some(&server_id))
        .expect("the server on the double");
    assert!(
        server["user_data"]
            .as_str()
            .unwrap_or_default()
            .contains(&token),
        "PS §5.1: the token travels in user-data"
    );
    assert_token_nowhere(&platform, &token).await;
    let job = until_done(&a, &accepted.pjob_id).await;
    assert_eq!(job.state, "succeeded", "{job:?}");
    for step in ["resolve_image", "create_machine", "await_running"] {
        assert!(
            job.steps
                .iter()
                .any(|s| s.step == step && s.state == "succeeded"),
            "{step}: {job:?}"
        );
    }
    assert_eq!(problem(b.machine(&id).await).code.as_str(), "not_found");
    assert_eq!(
        a.tenant_quota(&tenant).await.expect("quota").used.machines,
        1
    );

    // Export before destroy: hibernation and archive destroys meet the gate; nothing moves.
    let p = problem(
        a.hibernate_machine(&id, &HibernateRequest::default(), None)
            .await,
    );
    assert_eq!(
        (p.code.as_str(), p.reason.as_deref()),
        ("protected", Some("export_not_verified"))
    );
    let p = problem(
        a.destroy_machine(&id, &destroy_request("offboarding", "archive"), None)
            .await,
    );
    assert_eq!(
        (p.code.as_str(), p.reason.as_deref()),
        ("protected", Some("export_not_verified"))
    );
    let p = problem(
        a.destroy_machine(&id, &destroy_request("offboarding", "destroy_now"), None)
            .await,
    );
    assert_eq!(
        p.code.as_str(),
        "invalid_request",
        "destroy_now is never for a workspace: {p:?}"
    );
    let answer = a
        .raw(
            "POST",
            &format!("/v1/machines/{id}:issue-identity"),
            Some(&json!({})),
            Some(&format!("{run}-issue")),
        )
        .await
        .expect("answer");
    // Spec 018: identity issuance exists; a request without its CSR and bindings is refused.
    assert_eq!(answer.body["code"], "invalid_request", "{:?}", answer.body);

    // A machine that ran may hold a workspace: `destroy_now` is refused for it.
    let p = problem(
        a.destroy_machine(
            &id,
            &destroy_request("provision_failed", "destroy_now"),
            None,
        )
        .await,
    );
    assert_eq!(
        (p.code.as_str(), p.reason.as_deref()),
        ("protected", Some("export_not_verified")),
        "a machine that ran: {p:?}"
    );
    let p = problem(
        a.destroy_machine(&id, &destroy_request("eval_runner", "destroy_now"), None)
            .await,
    );
    assert_eq!(
        p.code.as_str(),
        "invalid_request",
        "not an eval machine: {p:?}"
    );
    // One machine per instance.
    let p = problem(
        a.create_machine(
            &machine_spec(&tenant, &format!("ins-m0-{run}"), &token, "eu", "auto"),
            None,
        )
        .await,
    );
    assert_eq!(
        (p.code.as_str(), p.reason.as_deref()),
        ("conflict", Some("instance_has_machine"))
    );

    // :stop and :start.
    let stop_request = StopRequest {
        mode: "graceful".into(),
        timeout_s: 5,
    };
    let stop = a
        .stop_machine(&id, &stop_request, None)
        .await
        .expect(":stop");
    assert_eq!(until_done(&a, &stop.pjob_id).await.state, "succeeded");
    until_state(&a, &id, MachineState::Stopped).await;
    let p = problem(a.stop_machine(&id, &stop_request, None).await);
    assert_eq!(
        (p.code.as_str(), p.reason.as_deref()),
        ("conflict", Some("state"))
    );
    let start = a.start_machine(&id, None).await.expect(":start");
    assert_eq!(until_done(&a, &start.pjob_id).await.state, "succeeded");
    until_state(&a, &id, MachineState::Running).await;

    // An eval runner: `destroy_now` deletes its server and its volume and leaves the audit row.
    let mut eval = machine_spec(
        &tenant,
        &format!("ins-{run}-eval"),
        &format!("{token}-eval"),
        "eu",
        "auto",
    );
    eval.mode = ever_one_platform_api::provisioner::Mode::Eval;
    let runner = a
        .create_machine(&eval, None)
        .await
        .expect("an eval machine");
    let runner_view = until_state(&a, &runner.machine_id, MachineState::Running).await;
    let runner_server = runner_view.provider_server_id.clone().expect("a server");
    let gone = a
        .destroy_machine(
            &runner.machine_id,
            &destroy_request("eval_runner", "destroy_now"),
            None,
        )
        .await
        .expect("destroy_now");
    assert_eq!(until_done(&a, &gone.pjob_id).await.state, "succeeded");
    until_state(&a, &runner.machine_id, MachineState::Deleted).await;
    assert!(
        platform
            .hcloud
            .servers()
            .iter()
            .all(|s| s["id"].as_u64().map(|v| v.to_string()).as_ref() != Some(&runner_server)),
        "the server is gone"
    );
    let short = runner
        .machine_id
        .split_once('_')
        .map_or(runner.machine_id.as_str(), |(_, r)| r)
        .to_owned();
    assert!(
        platform
            .hcloud
            .volumes()
            .iter()
            .all(|v| v["labels"]["one.ever.co/machine"] != short.as_str()),
        "the volume is gone"
    );
    assert!(
        platform
            .hcloud
            .servers()
            .iter()
            .any(|s| s["id"].as_u64().map(|v| v.to_string()).as_ref() == Some(&server_id)),
        "the other machine of the tenant is untouched"
    );
    let audit: (String, String, bool, Vec<String>, String) = sqlx::query_as(
        "SELECT reason, mode, provider_confirmed_absent, approval_refs, caller
           FROM p_provisioner.machine_destroy_audit WHERE $1 = ANY(machine_ids)",
    )
    .bind(&runner.machine_id)
    .fetch_one(platform.app.inspect())
    .await
    .expect("the destroy audit row");
    assert_eq!(
        audit,
        (
            "eval_runner".to_owned(),
            "destroy_now".to_owned(),
            true,
            vec!["apr-1".to_owned()],
            fixture::CALLER_A.to_owned()
        )
    );
    assert_eq!(
        kinds(&platform, &id).await,
        vec![
            "machine.creating",
            "machine.running",
            "machine.stopped",
            "machine.started"
        ]
    );
    assert_eq!(
        kinds(&platform, &runner.machine_id).await,
        vec!["machine.creating", "machine.running", "machine.destroyed"]
    );
    // The event stream: the caller's, by cursor, once every writing transaction has finished.
    super::wait_for_the_horizon(platform.app.inspect()).await;
    let page = a.events(Some(&since), 0).await.expect("events");
    assert!(page.events.iter().any(|e| e.kind == "machine.destroyed"
        && e.machine_id.as_deref() == Some(runner.machine_id.as_str())));
    let theirs = b.events(Some(&since), 0).await.expect("B's events");
    assert!(theirs.events.iter().all(|e| {
        e.machine_id.as_deref() != Some(id.as_str())
            && e.machine_id.as_deref() != Some(runner.machine_id.as_str())
    }));
    assert_eq!(
        a.tenant_quota(&tenant).await.expect("quota").used.machines,
        1
    );
}

/// Spec 015 decision 10 / PS §3.6, §5.3 on the Proxmox double: the clone gets the SMBIOS serial,
/// the VM firewall, and `enroll.toml` through the guest agent; the token is stored nowhere.
#[tokio::test(flavor = "multi_thread")]
async fn proxmox_machines_get_their_enrollment_through_the_guest_agent() {
    let run = run_id();
    let tenant = format!("pve-{run}");
    let admitted = format!("{}/{tenant}", fixture::CALLER_A);
    let Some(platform) = Platform::start_with(|p| {
        if let Some(t) = p["platform_targets"]
            .as_array_mut()
            .and_then(|ts| ts.iter_mut().find(|t| t["target_id"] == "conf-pve"))
        {
            t["admits"] = json!([
                format!("{}/{}", fixture::CALLER_A, fixture::ADMITTED_TENANT),
                admitted
            ]);
        }
    })
    .await
    else {
        return;
    };
    let a = platform.caller(fixture::CALLER_A, "dev");
    a.put_tenant_quota(&tenant, &quota(2), None)
        .await
        .expect("tenant");
    let token = format!("etie_pve-never-stored-{run}");
    let instance = format!("ins-pve-{run}");
    let mut spec = machine_spec(&tenant, &instance, &token, "homelab", "proxmox");
    spec.mode = ever_one_platform_api::provisioner::Mode::Eval;
    let accepted = a.create_machine(&spec, None).await.expect("create");
    let view = until_state(&a, &accepted.machine_id, MachineState::Running).await;
    assert_eq!(view.target_id, "conf-pve");
    let vmid: u32 = view
        .provider_server_id
        .clone()
        .expect("a VMID")
        .parse()
        .expect("numeric");
    assert!((7000..8000).contains(&vmid), "{vmid}");
    let files = platform.pve.agent_files(vmid);
    let enroll = files
        .get("/etc/ever-instance-agent/enroll/enroll.toml")
        .expect("enroll.toml");
    assert!(
        enroll.contains(&token) && enroll.contains(&instance),
        "{files:?}"
    );
    let config = platform.pve.config_of(vmid).expect("the VM");
    assert!(config["smbios1"].contains("serial="), "{config:?}");
    assert_eq!(config["protection"], "1");
    assert_eq!(
        platform.pve.firewall_of(vmid).expect("firewall").0["enable"],
        json!(1)
    );
    assert_token_nowhere(&platform, &token).await;
    let gone = a
        .destroy_machine(
            &accepted.machine_id,
            &destroy_request("eval_runner", "destroy_now"),
            None,
        )
        .await
        .expect("destroy_now");
    assert_eq!(until_done(&a, &gone.pjob_id).await.state, "succeeded");
    assert!(!platform.pve.vmids().contains(&vmid), "the VM is gone");
}

/// Spec 015 decision 18: a provisioning job whose process died before `create` returned cannot
/// finish (the token was only in memory): the next boot fails it `enrollment_token_lost`.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_fails_provisioning_that_lost_its_token() {
    const CALLER: &str = "recovery-e2e";
    let register = |p: &mut serde_json::Value| {
        p["callers"][CALLER] = json!({});
        p["recover_interval_s"] = json!(1);
    };
    let Some(first) = Platform::start_with(register).await else {
        return;
    };
    let run = run_id();
    let tenant = format!("rec-{run}");
    first
        .caller(CALLER, "dev")
        .put_tenant_quota(&tenant, &quota(2), None)
        .await
        .expect("tenant");
    // Its lease runs for an hour, so the first app's own recovery passes leave it.
    let (machine, pjob) = (format!("mch_rec{run}"), format!("pjob_rec{run}"));
    sqlx::query(
        "INSERT INTO p_provisioner.machines (machine_id, caller, tenant_id, client_id, instance_id, managed,
             mode, target_id, backend, isolation, size_class, vcpu, disk_gb, state)
         VALUES ($1, $2, $3, 'client-1', $4, true, 'production', 'conf-hetzner-eu', 'hetzner', 'vm',
                 'standard', 4, 80, 'creating')",
    )
    .bind(&machine)
    .bind(CALLER)
    .bind(&tenant)
    .bind(format!("ins-rec-{run}"))
    .execute(first.app.inspect())
    .await
    .expect("machine");
    sqlx::query(
        "INSERT INTO p_provisioner.machine_jobs (pjob_id, caller, tenant_id, kind, machine_id, state, steps,
             lease_until)
         VALUES ($1, $2, $3, 'machine.provision', $4, 'running',
                 jsonb_build_array(jsonb_build_object('step', 'resolve_image', 'state', 'done')),
                 now() + interval '1 hour')",
    )
    .bind(&pjob)
    .bind(CALLER)
    .bind(&tenant)
    .bind(&machine)
    .execute(first.app.inspect())
    .await
    .expect("job");
    // The restart: the first process is gone (one app at a time: two test slots held by one
    // test could starve the suite's semaphore).
    drop(first);
    let Some(second) = Platform::start_with(register).await else {
        return;
    };
    // The dead process's lease ends.
    sqlx::query(
        "UPDATE p_provisioner.machine_jobs SET lease_until = now() - interval '1 minute'
          WHERE pjob_id = $1 AND state = 'running'",
    )
    .bind(&pjob)
    .execute(second.app.inspect())
    .await
    .expect("the lease's end");
    let mut outcome = None;
    for _ in 0..super::looks(100) {
        let row: (String, Option<String>) = sqlx::query_as(
            "SELECT state, last_error FROM p_provisioner.machine_jobs WHERE pjob_id = $1",
        )
        .bind(&pjob)
        .fetch_one(second.app.inspect())
        .await
        .expect("job");
        if row.0 != "running" {
            outcome = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (state, error) = outcome.expect("the orphan was recovered");
    assert_eq!(state, "failed");
    assert!(error.unwrap_or_default().contains("never stored"));
    let failed: serde_json::Value = sqlx::query_scalar(
        "SELECT data FROM p_provisioner.machine_events WHERE machine_id = $1 AND kind = 'machine.failed'",
    )
    .bind(&machine)
    .fetch_one(second.app.inspect())
    .await
    .expect("machine.failed");
    assert_eq!(failed["code"], "enrollment_token_lost");
    let view = second
        .caller(CALLER, "dev")
        .machine(&machine)
        .await
        .expect("GET");
    assert_eq!(view.state, MachineState::Failed);
}

/// Spec 015 decision 23: the static policy file's layers are config-managed (`409`), the rest stays
/// API-writable, and a second boot with the same file changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_static_policy_file_owns_the_layers_it_names() {
    const CALLER: &str = "static-e2e";
    let run = run_id();
    let tenant = format!("st-{run}");
    let file = std::env::temp_dir().join(format!("ever-one-static-policy-{run}.json"));
    std::fs::write(
        &file,
        serde_json::to_vec(&json!([{
            "caller": CALLER, "tenant_id": tenant, "quota": { "max_machines": 7 },
            "policy": { "allowed_backends": ["hetzner"], "default_backend": "hetzner" },
            "clients": { "c-1": { "residency": ["eu"] } }
        }]))
        .expect("json"),
    )
    .expect("write the file");
    let path = file.to_string_lossy().into_owned();
    let with_file = |p: &mut serde_json::Value| {
        p["callers"][CALLER] = json!({});
        p["static_policy_file"] = json!(path);
    };
    let Some(platform) = Platform::start_with(with_file).await else {
        return;
    };
    let c = platform.caller(CALLER, "dev");
    let view = c.tenant_quota(&tenant).await.expect("the file's quota");
    assert_eq!(view.max_machines, 7);
    let p = problem(c.put_tenant_quota(&tenant, &quota(9), None).await);
    assert_eq!(
        (p.code.as_str(), p.reason.as_deref()),
        ("conflict", Some("config_managed"))
    );
    let open: ever_one_platform_api::provisioner::TargetPolicy =
        serde_json::from_value(json!({ "residency": ["eu"] })).expect("policy");
    let p = problem(c.put_target_policy(&tenant, &open, None).await);
    assert_eq!(p.reason.as_deref(), Some("config_managed"));
    let p = problem(
        c.put_client_target_policy(&tenant, "c-1", &open, None)
            .await,
    );
    assert_eq!(p.reason.as_deref(), Some("config_managed"));
    c.put_client_target_policy(&tenant, "c-2", &open, None)
        .await
        .expect("a layer the file does not name stays API-writable");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE target = $1 AND data->>'subject' = 'static-policy-file'",
    )
    .bind(format!("{CALLER}/{tenant}"))
    .fetch_one(platform.app.inspect())
    .await
    .expect("audit");
    assert!(audited >= 2, "the file's writes are audited: {audited}");
    drop(c);
    drop(platform);
    let again = Platform::start_with(with_file)
        .await
        .expect("a second boot");
    let after = again
        .caller(CALLER, "dev")
        .tenant_quota(&tenant)
        .await
        .expect("quota");
    assert_eq!(
        after.version, view.version,
        "an unchanged file bumps no version"
    );
    let _ = std::fs::remove_file(&file);
}

/// Spec 015 decision 24: `ever-one provision` drives the same API as an operator caller — a dry run,
/// a create that waits for `running` (the minted token's digest printed, never the token), a replay,
/// reads, the export gate's refusal (exit 2) and a `destroy_now` with its audit subject.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines, reason = "the operator's whole session")]
async fn ever_one_provision_drives_the_api_as_an_operator() {
    use crate::provision::{Action, Connection, Create, EXIT_REFUSED, run};
    const OPS: &str = "ever-one-ops";
    let Some(platform) = Platform::start_with(|p| {
        p["callers"][OPS] = json!({});
    })
    .await
    else {
        return;
    };
    let id = run_id();
    let dir = std::env::temp_dir().join(format!("ever-one-provision-{id}"));
    std::fs::create_dir_all(&dir).expect("dir");
    let issued = platform
        .ca
        .caller("one.ever.co", OPS, "dev")
        .expect("ops certificate");
    std::fs::write(dir.join("ca.pem"), platform.ca.pem()).expect("ca");
    std::fs::write(dir.join("ops.pem"), &issued.cert_pem).expect("cert");
    std::fs::write(dir.join("ops.key"), &issued.key_pem).expect("key");
    let connection = Connection {
        url: Some(platform.base.clone()),
        cert: Some(dir.join("ops.pem")),
        key: Some(dir.join("ops.key")),
        ca: Some(dir.join("ca.pem")),
        subject: Some("staff:ops@example.test".into()),
    };
    let tenant = format!("ops-{id}");
    let ops = platform.caller(OPS, "dev");
    ops.put_tenant_quota(&tenant, &quota(2), None)
        .await
        .expect("tenant");
    let mut create = Create {
        tenant: tenant.clone(),
        client: Some("client-1".into()),
        agent: "test-echo".into(),
        tier: "senior".into(),
        backend: "auto".into(),
        target: None,
        size: None,
        residency: "eu".into(),
        mode: "eval".into(),
        automated: false,
        engagement: Some("eng-1".into()),
        team_engagement: None,
        instance: Some(format!("ins_ops{id}")),
        image_version: None,
        disk_gb: 80,
        token_file: None,
        mint_token: Some(dir.join("token")),
        wait: Duration::from_mins(2),
        dry_run: true,
        ledger: Some(dir.join("ledger.csv")),
    };
    let dry = run(&connection, Action::Create(Box::new(create.clone())))
        .await
        .expect("dry run");
    assert_eq!(dry.code, 0, "{dry:?}");
    let capacity: serde_json::Value = serde_json::from_str(&dry.stdout).expect("json");
    assert_eq!(capacity["chosen_target_id"], "conf-hetzner-eu");
    assert!(!dir.join("token").exists(), "a dry run mints nothing");

    create.dry_run = false;
    let made = run(&connection, Action::Create(Box::new(create.clone())))
        .await
        .expect("create");
    assert_eq!(made.code, 0, "{made:?}");
    let token = std::fs::read_to_string(dir.join("token")).expect("the minted token");
    assert!(token.starts_with("etie_"));
    assert!(
        !made.stdout.contains(&token) && !made.stderr.contains(&token),
        "the token is never printed"
    );
    assert!(
        made.stderr.contains(&ever_one_auth::tokens::hash(&token)),
        "{}",
        made.stderr
    );
    let view: MachineView = serde_json::from_str(&made.stdout).expect("a MachineView");
    assert_eq!(view.state, MachineState::Running);
    // The same instance and token file again: the same request, so the same machine.
    create.mint_token = None;
    create.token_file = Some(dir.join("token"));
    let again = run(&connection, Action::Create(Box::new(create.clone())))
        .await
        .expect("again");
    assert_eq!(again.code, 0, "{again:?}");
    let same: MachineView = serde_json::from_str(&again.stdout).expect("view");
    assert_eq!(same.machine_id, view.machine_id);
    // A fresh token for the same instance is a new request, and the instance has its machine.
    create.token_file = None;
    create.mint_token = Some(dir.join("token-2"));
    let twice = run(&connection, Action::Create(Box::new(create.clone())))
        .await
        .expect("a second machine");
    assert_eq!(twice.code, EXIT_REFUSED, "{twice:?}");
    assert!(
        twice.stderr.contains("instance_has_machine")
            || twice.stderr.contains("already has machine"),
        "{}",
        twice.stderr
    );
    let ledger = std::fs::read_to_string(dir.join("ledger.csv")).expect("ledger");
    assert_eq!(ledger.lines().count(), 3, "{ledger}");
    assert!(ledger.contains(&view.machine_id));

    let status = run(
        &connection,
        Action::Status {
            machine: view.machine_id.clone(),
        },
    )
    .await
    .expect("status");
    assert_eq!(status.code, 0);
    let listed = run(
        &connection,
        Action::List {
            tenant: Some(tenant.clone()),
            instance: None,
            group: None,
            state: Some("running".into()),
        },
    )
    .await
    .expect("list");
    assert!(listed.stdout.contains(&view.machine_id));
    let unknown = run(
        &connection,
        Action::Status {
            machine: "mch_none".into(),
        },
    )
    .await
    .expect("status");
    assert_eq!(unknown.code, EXIT_REFUSED);

    let archive = run(
        &connection,
        Action::Destroy {
            machine: view.machine_id.clone(),
            mode: "archive".into(),
            reason: "offboarding".into(),
            approvals: vec!["apr-1".into()],
            export: None,
            yes: true,
        },
    )
    .await
    .expect("archive");
    assert_eq!(archive.code, EXIT_REFUSED, "{archive:?}");
    assert!(archive.stderr.contains("protected"), "{}", archive.stderr);
    let now = run(
        &connection,
        Action::Destroy {
            machine: view.machine_id.clone(),
            mode: "destroy-now".into(),
            reason: "eval_runner".into(),
            approvals: vec!["apr-1".into()],
            export: None,
            yes: true,
        },
    )
    .await
    .expect("destroy-now");
    assert_eq!(now.code, 0, "{now:?}");
    until_state(&ops, &view.machine_id, MachineState::Deleted).await;
    let subject: Option<String> = sqlx::query_scalar(
        "SELECT caller_subject FROM p_provisioner.machine_destroy_audit WHERE $1 = ANY(machine_ids)",
    )
    .bind(&view.machine_id)
    .fetch_one(platform.app.inspect())
    .await
    .expect("audit");
    assert_eq!(subject.as_deref(), Some("staff:ops@example.test"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// PS §7.10 `all_or_nothing` (spec 015 §2.10 #13): one member's failure takes the batch down; its
/// eval members are compensated and nothing of the batch is left on the target.
#[tokio::test(flavor = "multi_thread")]
async fn an_all_or_nothing_batch_fails_as_a_whole() {
    use ever_one_platform_api::provisioner::{BatchRequest, Mode};
    use ever_one_provisioner_mocks::Fault;
    let Some(platform) = Platform::start().await else {
        return;
    };
    let run = run_id();
    let a = platform.caller(fixture::CALLER_A, "dev");
    let tenant = format!("aon-{run}");
    a.put_tenant_quota(&tenant, &quota(3), None)
        .await
        .expect("tenant");
    // The first server create of the batch is refused for good.
    let mut fault = Fault::on("/servers", 422, "invalid_input", 1);
    fault.method = Some("POST".into());
    platform.hcloud.inject(fault);
    let items = (0..2)
        .map(|i| {
            let mut spec = machine_spec(
                &tenant,
                &format!("ins-{run}-aon{i}"),
                &format!("etie_aon-{run}-{i}"),
                "eu",
                "auto",
            );
            spec.mode = Mode::Eval;
            spec
        })
        .collect();
    let accepted = a
        .create_batch(
            &BatchRequest {
                group_id: format!("aon-{run}"),
                mode: "all_or_nothing".into(),
                same_target: true,
                items,
            },
            None,
        )
        .await
        .expect("batch");
    let mut failed = None;
    let mut last = None;
    for _ in 0..super::looks(100) {
        let view = a.batch(&accepted.batch_id).await.expect("GET batch");
        if view.state == "failed" {
            failed = Some(view);
            break;
        }
        last = Some(view);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let view = failed.unwrap_or_else(|| panic!("the batch failed as a whole; last seen: {last:?}"));
    assert_eq!(view.members.len(), 2);
    for member in &view.members {
        assert_eq!(member.state, MachineState::Failed, "{view:?}");
        let short = member
            .machine_id
            .split_once('_')
            .map_or(member.machine_id.as_str(), |(_, r)| r)
            .to_owned();
        assert!(
            platform
                .hcloud
                .servers()
                .iter()
                .all(|s| s["labels"]["one.ever.co/machine"] != short.as_str()),
            "nothing of {} is left",
            member.machine_id
        );
    }
}

// ── Provisioner v1 (spec 018) ───────────────────────────────────────────────────────────────

mod provisioner_v1 {
    #![allow(
        clippy::too_many_lines,
        clippy::similar_names,
        reason = "each test walks one machine's whole life through the API"
    )]

    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use ever_one_platform_api::provisioner::{
        CostReportRow, DestroyRequest, HibernateRequest, IssueIdentityRequest, MachineState,
        MachineView, ReasonRequest, RenewIdentityRequest, ResumeRequest, StopRequest,
    };
    use ever_one_platform_client::PlatformClient;
    use ever_one_platform_conformance::fixture;
    use ever_one_plugin_api::PluginId;
    use ever_one_provisioner_api::{
        ExportGate, ExportGates, ExportQuery, ExportVerdict, VerifiedExport,
    };
    use serde_json::json;

    use super::{
        Platform, machine_spec, problem, quota, run_id, until_done, until_state,
        until_state_explained,
    };

    /// Stands in for spec 019's gate: verifies the named fixture exports (and, with `latest`, the
    /// newest export when none is named).
    struct FixtureGate {
        ids: Vec<String>,
        latest: bool,
    }

    #[async_trait]
    impl ExportGate for FixtureGate {
        async fn verified_export(&self, q: &ExportQuery) -> ExportVerdict {
            let id = match &q.export_id {
                Some(id) if self.ids.contains(id) => id.clone(),
                None if self.latest => "exp-fixture-latest".to_owned(),
                _ => return ExportVerdict::Refused("fixture gate: not a fixture export".into()),
            };
            let now = time::OffsetDateTime::now_utc();
            ExportVerdict::Verified(VerifiedExport {
                export_id: id,
                verified_at: now,
                retention_until: now + time::Duration::days(30),
                verified_sha256_ciphertext: "fixture".into(),
            })
        }
    }

    fn gates(platform: &Platform) -> ExportGates {
        platform
            .app
            .assembled
            .composition
            .host
            .resources_for(PluginId::new("provisioner"))
            .get::<ExportGates>()
            .expect("the export gate slot")
    }

    /// A double resource's numeric id as text.
    fn idv(v: &serde_json::Value) -> String {
        v["id"].as_u64().map_or_else(String::new, |i| i.to_string())
    }

    fn csr(instance: &str) -> String {
        let key = rcgen::KeyPair::generate().expect("key");
        let mut p = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
        let mut dn = rcgen::DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, format!("ins_{instance}"));
        p.distinguished_name = dn;
        p.serialize_request(&key)
            .and_then(|r| r.pem())
            .expect("csr")
    }

    fn issue(
        view: &MachineView,
        image: &str,
        source_ip: Option<&str>,
        reenroll: bool,
    ) -> IssueIdentityRequest {
        IssueIdentityRequest {
            csr: csr(&view.instance_id),
            provider_server_id: view.provider_server_id.clone().unwrap_or_default(),
            source_ip: source_ip.map(str::to_owned),
            image_version: image.to_owned(),
            boot_id: "boot-1".to_owned(),
            host_facts: json!({}),
            reenroll,
        }
    }

    fn sans(pem: &str) -> Vec<String> {
        use base64::Engine as _;
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(body)
            .expect("der");
        let (_, cert) = x509_parser::parse_x509_certificate(&der).expect("cert");
        let life = cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp();
        assert!(life <= 7 * 86_400 + 600, "≤ 7 days: {life}");
        cert.subject_alternative_name()
            .expect("ext")
            .expect("san")
            .value
            .general_names
            .iter()
            .filter_map(|n| match n {
                x509_parser::extensions::GeneralName::URI(u) => Some((*u).to_owned()),
                _ => None,
            })
            .collect()
    }

    async fn kinds_of(platform: &Platform, instance: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT kind FROM p_provisioner.machine_events WHERE instance_id = $1 ORDER BY seq",
        )
        .bind(instance)
        .fetch_all(platform.app.inspect())
        .await
        .expect("events")
    }

    async fn wait_kind(platform: &Platform, instance: &str, kind: &str) {
        for _ in 0..crate::e2e::looks(100) {
            if kinds_of(platform, instance).await.iter().any(|k| k == kind) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "no {kind} for {instance}: {:?}",
            kinds_of(platform, instance).await
        );
    }

    async fn stop(a: &PlatformClient, id: &str) {
        a.stop_machine(
            id,
            &StopRequest {
                mode: "graceful".into(),
                timeout_s: 5,
            },
            None,
        )
        .await
        .expect(":stop");
        until_state(a, id, MachineState::Stopped).await;
    }

    fn archive(export: Option<&str>) -> DestroyRequest {
        DestroyRequest {
            reason: "offboarding".into(),
            approval_refs: vec!["apr-1".into(), "apr-2".into()],
            export_id: export.map(str::to_owned),
            mode: "archive".into(),
        }
    }

    /// A1-1, A1-2, A1-3 on the Hetzner double: Ever Ops creates, enrolls, pauses, hibernates,
    /// resumes and destroys a machine **only through the Provisioner API**; every identity binding
    /// has a known-bad control; hibernation keeps the volume and the resume re-attaches it.
    #[tokio::test(flavor = "multi_thread")]
    async fn ever_ops_runs_a_hetzner_machine_through_the_api_only() {
        let Some(platform) = Platform::start().await else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let run = run_id();
        let tenant = format!("{run}-v1");
        a.put_tenant_quota(&tenant, &quota(4), None)
            .await
            .expect("tenant");
        let instance = format!("{run}-ins-h");
        let accepted = a
            .create_machine(
                &machine_spec(
                    &tenant,
                    &instance,
                    "etie_e2e-token-not-a-secret",
                    "eu",
                    "hetzner",
                ),
                None,
            )
            .await
            .expect("POST /v1/machines");
        let id = accepted.machine_id;
        let view = until_state(&a, &id, MachineState::Running).await;
        let ipv4 = platform
            .hcloud
            .servers()
            .iter()
            .find(|s| idv(s) == view.provider_server_id.clone().unwrap_or_default())
            .and_then(|s| s["public_net"]["ipv4"]["ip"].as_str().map(str::to_owned));
        // Known-bad controls: each binding check (PS §5.4 step 3).
        let mut wrong_server = issue(&view, "2026.10", None, false);
        wrong_server.provider_server_id = "999999".into();
        let p = problem(
            a.issue_identity(&id, &wrong_server, Some(&format!("{run}-i0")))
                .await,
        );
        assert_eq!(
            (p.code.as_str(), p.reason.as_deref()),
            ("conflict", Some("binding_mismatch"))
        );
        let p = problem(
            a.issue_identity(
                &id,
                &issue(&view, "2025.01", None, false),
                Some(&format!("{run}-i1")),
            )
            .await,
        );
        assert_eq!(p.reason.as_deref(), Some("image_mismatch"));
        if ipv4.is_some() {
            let p = problem(
                a.issue_identity(
                    &id,
                    &issue(&view, "2026.10", Some("203.0.113.9"), false),
                    Some(&format!("{run}-i2")),
                )
                .await,
            );
            assert_eq!(
                p.reason.as_deref(),
                Some("binding_mismatch"),
                "another source address"
            );
        }
        let mut bad_csr = issue(&view, "2026.10", None, false);
        bad_csr.csr =
            "-----BEGIN CERTIFICATE REQUEST-----\nAAAA\n-----END CERTIFICATE REQUEST-----\n".into();
        assert_eq!(
            problem(
                a.issue_identity(&id, &bad_csr, Some(&format!("{run}-i3")))
                    .await
            )
            .code
            .as_str(),
            "invalid_request"
        );
        // The real issuance.
        let key = format!("{run}-issue");
        let material = a
            .issue_identity(
                &id,
                &issue(&view, "2026.10", ipv4.as_deref(), false),
                Some(&key),
            )
            .await
            .expect(":issue-identity");
        assert_eq!(
            sans(&material.client_cert),
            vec![format!("spiffe://one.ever.co/instance/{instance}")]
        );
        assert_eq!(material.bao_role, format!("instance-{instance}"));
        assert!(material.tailscale_auth_key.starts_with("tskey-auth-"));
        assert_eq!(material.volume.encryption, "luks");
        let bao = ever_one_plugin_provisioner::bao::memory_instance(&instance);
        assert!(
            bao.role && bao.volume_key,
            "the role and the volume key exist: {bao:?}"
        );
        // Another key while issued: refused; the same key before the device joined: re-issued.
        let p = problem(
            a.issue_identity(
                &id,
                &issue(&view, "2026.10", None, false),
                Some(&format!("{run}-other")),
            )
            .await,
        );
        assert_eq!(p.reason.as_deref(), Some("already_issued"));
        let again = a
            .issue_identity(
                &id,
                &issue(&view, "2026.10", ipv4.as_deref(), false),
                Some(&key),
            )
            .await
            .expect("same key: re-issued");
        assert_ne!(again.tailscale_auth_key, material.tailscale_auth_key);
        // The machine joins with the (latest) key: machine.ready, the device and the bound role.
        let host = ever_one_provisioner_api::labels::hostname(&instance);
        assert!(ever_one_plugin_provisioner::tailscale::memory_join(
            &host,
            &again.tailscale_auth_key
        ));
        assert!(
            !ever_one_plugin_provisioner::tailscale::memory_join(&host, &again.tailscale_auth_key),
            "a key is single-use"
        );
        wait_kind(&platform, &instance, "machine.ready").await;
        let ready = a.machine(&id).await.expect("GET");
        assert!(
            ready.tailnet.device_id.is_some() && ready.identity.serial.is_some(),
            "{ready:?}"
        );
        assert_eq!(ready.tailnet.tags.len(), 2);
        assert!(
            ever_one_plugin_provisioner::bao::memory_instance(&instance)
                .cidr
                .is_some()
        );
        // Renew with the live serial; a stale serial is refused; a forced rotation needs its nonce.
        let serial = ready.identity.serial.clone().expect("serial");
        let renewed = a
            .renew_identity(
                &id,
                &RenewIdentityRequest {
                    csr: csr(&instance),
                    current_serial: serial.clone(),
                    rotate_nonce: None,
                },
                None,
            )
            .await
            .expect(":renew-identity");
        assert!(renewed.client_cert.contains("BEGIN CERTIFICATE"));
        let p = problem(
            a.renew_identity(
                &id,
                &RenewIdentityRequest {
                    csr: csr(&instance),
                    current_serial: "00".into(),
                    rotate_nonce: None,
                },
                None,
            )
            .await,
        );
        assert_eq!(p.reason.as_deref(), Some("serial"));
        let nonce = a
            .rotate_identity(
                &id,
                &ReasonRequest {
                    reason: "e2e".into(),
                    incident_id: None,
                },
                None,
            )
            .await
            .expect(":rotate-identity")
            .rotate_nonce;
        let serial = a
            .machine(&id)
            .await
            .expect("GET")
            .identity
            .serial
            .expect("serial");
        let p = problem(
            a.renew_identity(
                &id,
                &RenewIdentityRequest {
                    csr: csr(&instance),
                    current_serial: serial.clone(),
                    rotate_nonce: None,
                },
                None,
            )
            .await,
        );
        assert_eq!(p.reason.as_deref(), Some("rotate_nonce"));
        a.renew_identity(
            &id,
            &RenewIdentityRequest {
                csr: csr(&instance),
                current_serial: serial,
                rotate_nonce: Some(nonce),
            },
            None,
        )
        .await
        .expect("with the nonce");
        // Pause = stop, resume = start.
        stop(&a, &id).await;
        let resumed = a
            .resume_machine(&id, &ResumeRequest::default(), None)
            .await
            .expect(":resume (stopped)");
        assert!(resumed.new_machine_id.is_none());
        until_state(&a, &id, MachineState::Running).await;
        // Hibernate: refused without a verified export (spec 019's gate); with one, the server goes
        // and the volume stays.
        let p = problem(
            a.hibernate_machine(
                &id,
                &HibernateRequest {
                    export_id: Some("exp-fixture-1".into()),
                },
                None,
            )
            .await,
        );
        assert_eq!(
            (p.code.as_str(), p.reason.as_deref()),
            ("protected", Some("export_not_verified"))
        );
        gates(&platform)
            .set(Arc::new(FixtureGate {
                ids: vec!["exp-fixture-1".into()],
                latest: false,
            }))
            .unwrap();
        let job = a
            .hibernate_machine(
                &id,
                &HibernateRequest {
                    export_id: Some("exp-fixture-1".into()),
                },
                None,
            )
            .await
            .expect(":hibernate");
        assert_eq!(until_done(&a, &job.pjob_id).await.state, "succeeded");
        let hibernated = until_state(&a, &id, MachineState::Hibernated).await;
        let volume = hibernated.volume.id.clone().expect("the kept volume");
        let server = hibernated.provider_server_id.clone().unwrap_or_default();
        assert!(
            !platform.hcloud.servers().iter().any(|s| idv(s) == server),
            "the server is gone"
        );
        let v = platform
            .hcloud
            .volumes()
            .into_iter()
            .find(|v| idv(v) == volume)
            .expect("the volume stays");
        assert!(v["server"].is_null(), "detached: {v}");
        assert!(
            ever_one_plugin_provisioner::tailscale::memory_device(&host).is_none(),
            "the device is deleted"
        );
        let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM p_provisioner.machine_destroy_audit WHERE instance_id = $1 AND reason = 'hibernate' AND export_id = 'exp-fixture-1'")
            .bind(&instance)
            .fetch_one(platform.app.inspect())
            .await
            .expect("audit");
        assert_eq!(audits, 1);
        let live: i64 = sqlx::query_scalar("SELECT count(*) FROM p_provisioner.identity_certs WHERE machine_id = $1 AND revoked_at IS NULL")
            .bind(&id)
            .fetch_one(platform.app.inspect())
            .await
            .expect("certs");
        assert_eq!(live, 0, "every certificate revoked");
        let key_before = ever_one_plugin_provisioner::bao::memory_volume_key_fingerprint(&instance);
        // Resume: a new machine on the same target with the kept volume.
        let p = problem(a.resume_machine(&id, &ResumeRequest::default(), None).await);
        assert_eq!(
            p.code.as_str(),
            "invalid_request",
            "a recreate needs a fresh token"
        );
        let resumed = a
            .resume_machine(
                &id,
                &serde_json::from_value(json!({ "enrollment": { "token": "etie_e2e-resume-not-a-secret", "expires_at": "2030-01-01T00:00:00Z" } })).expect("resume"),
                None,
            )
            .await
            .expect(":resume (hibernated)");
        let new_id = resumed.new_machine_id.expect("a new machine");
        let fresh = until_state(&a, &new_id, MachineState::Running).await;
        assert_eq!(
            (fresh.instance_id.as_str(), fresh.target_id.as_str()),
            (instance.as_str(), hibernated.target_id.as_str())
        );
        assert_eq!(
            fresh.volume.id.as_deref(),
            Some(volume.as_str()),
            "the kept volume"
        );
        let v = platform
            .hcloud
            .volumes()
            .into_iter()
            .find(|v| idv(v) == volume)
            .expect("volume");
        assert_eq!(
            v["server"].to_string(),
            fresh.provider_server_id.clone().unwrap_or_default(),
            "re-attached to the new server"
        );
        assert_eq!(
            a.machine(&id).await.expect("GET old").state,
            MachineState::Deleted
        );
        wait_kind(&platform, &instance, "machine.resumed").await;
        assert_eq!(
            ever_one_plugin_provisioner::bao::memory_volume_key_fingerprint(&instance),
            key_before,
            "the volume key is kept"
        );
        // Re-enroll the new machine (reenroll = true).
        a.issue_identity(
            &new_id,
            &issue(&fresh, "2026.10", None, true),
            Some(&format!("{run}-reissue")),
        )
        .await
        .expect("re-enrollment");
        // Destroy: refused without an export; with one (and two approvals), everything goes.
        gates(&platform)
            .set(Arc::new(ever_one_provisioner_api::RefuseUnverified))
            .unwrap();
        let p = problem(
            a.destroy_machine(&new_id, &archive(Some("exp-fixture-2")), None)
                .await,
        );
        assert_eq!(p.reason.as_deref(), Some("export_not_verified"));
        gates(&platform)
            .set(Arc::new(FixtureGate {
                ids: vec!["exp-fixture-2".into()],
                latest: false,
            }))
            .unwrap();
        let job = a
            .destroy_machine(&new_id, &archive(Some("exp-fixture-2")), None)
            .await
            .expect(":destroy");
        assert_eq!(until_done(&a, &job.pjob_id).await.state, "succeeded");
        until_state(&a, &new_id, MachineState::Deleted).await;
        assert!(
            !platform.hcloud.volumes().iter().any(|v| idv(v) == volume),
            "the volume is gone with its machine"
        );
        let kinds = kinds_of(&platform, &instance).await;
        for kind in [
            "machine.creating",
            "machine.running",
            "machine.identity_issued",
            "machine.ready",
            "machine.stopped",
            "machine.started",
            "machine.hibernated",
            "machine.resumed",
            "machine.destroyed",
        ] {
            assert!(kinds.iter().any(|k| k == kind), "{kind}: {kinds:?}");
        }
    }

    /// A1-3 on the Proxmox double: hibernation is a stop (the VM's disk cannot outlive it, decision
    /// 8), so no export is needed; resume starts the same machine; destroy still meets the gate.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_proxmox_machine_pauses_hibernates_and_resumes_through_the_api() {
        let Some(platform) = Platform::start().await else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let run = run_id();
        let tenant = fixture::ADMITTED_TENANT;
        a.put_tenant_quota(tenant, &quota(10), None)
            .await
            .expect("tenant");
        let instance = format!("{run}-ins-p");
        let accepted = a
            .create_machine(
                &machine_spec(
                    tenant,
                    &instance,
                    "etie_e2e-token-not-a-secret",
                    "homelab",
                    "proxmox",
                ),
                None,
            )
            .await
            .expect("POST /v1/machines");
        let id = accepted.machine_id;
        let view = until_state(&a, &id, MachineState::Running).await;
        assert_eq!(view.backend, "proxmox");
        a.issue_identity(
            &id,
            &issue(
                &view,
                view.image_version.as_deref().unwrap_or("2026.10"),
                None,
                false,
            ),
            Some(&format!("{run}-p")),
        )
        .await
        .expect(":issue-identity");
        stop(&a, &id).await;
        a.resume_machine(&id, &ResumeRequest::default(), None)
            .await
            .expect("resume");
        until_state(&a, &id, MachineState::Running).await;
        let job = a
            .hibernate_machine(&id, &HibernateRequest::default(), None)
            .await
            .expect(":hibernate (a stop)");
        assert_eq!(until_done(&a, &job.pjob_id).await.state, "succeeded");
        let hibernated = until_state(&a, &id, MachineState::Hibernated).await;
        let vmid: u32 = hibernated
            .provider_server_id
            .clone()
            .unwrap_or_default()
            .parse()
            .expect("vmid");
        assert_eq!(
            platform.pve.status_of(vmid).as_deref(),
            Some("stopped"),
            "the VM is kept, stopped"
        );
        let resumed = a
            .resume_machine(&id, &ResumeRequest::default(), None)
            .await
            .expect(":resume");
        assert!(resumed.new_machine_id.is_none(), "the same machine starts");
        until_state(&a, &id, MachineState::Running).await;
        let p = problem(a.destroy_machine(&id, &archive(None), None).await);
        assert_eq!(p.reason.as_deref(), Some("export_not_verified"));
    }

    /// A1-4: chaos, then the reconciler finds no orphan. A crash between `create` and the database is
    /// adopted on recovery; a server deleted behind the provisioner's back fails its machine; one
    /// powered off is started once; a stray managed server is reported (the known-bad control), and
    /// once staff remove it the next run reports no orphan.
    #[tokio::test(flavor = "multi_thread")]
    async fn after_chaos_the_reconciler_finds_no_orphans() {
        let run = run_id();
        let target = format!("chaos-{run}");
        let target_for_edit = target.clone();
        let Some(platform) = Platform::start_with(move |p| {
            if let Some(targets) = p["platform_targets"].as_array_mut() {
                // This app reconciles only its own target: other tests' machines live on other doubles.
                targets.retain(|t| t["target_id"] == "conf-hetzner-eu");
                for t in targets.iter_mut() {
                    if t["target_id"] == "conf-hetzner-eu" {
                        t["target_id"] = json!(target_for_edit);
                    }
                }
            }
            p["reconcile_interval_s"] = json!(1);
            p["orphan_grace_s"] = json!(0);
            p["recover_interval_s"] = json!(1);
        })
        .await
        else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let tenant = format!("{run}-chaos");
        a.put_tenant_quota(&tenant, &quota(6), None)
            .await
            .expect("tenant");
        let mut ids = Vec::new();
        for n in 0..3 {
            let accepted = a
                .create_machine(
                    &machine_spec(
                        &tenant,
                        &format!("{run}-c{n}"),
                        "etie_e2e-token-not-a-secret",
                        "eu",
                        "hetzner",
                    ),
                    None,
                )
                .await
                .expect("create");
            ids.push(accepted.machine_id);
        }
        let mut views = Vec::new();
        for id in &ids {
            let view = until_state_explained(&platform, &a, id, MachineState::Running).await;
            assert_eq!(view.target_id, target);
            views.push(view);
        }
        let http = reqwest::Client::new();
        let api = |path: &str| format!("{}{path}", platform.hcloud.base_url);
        let act = |answer: serde_json::Value| {
            // Hetzner actions apply when they are read (the double's rule).
            let http = http.clone();
            let base = platform.hcloud.base_url.clone();
            async move {
                if let Some(action) = answer["action"]["id"].as_u64() {
                    for _ in 0..10 {
                        let _ = http
                            .get(format!("{base}/actions/{action}"))
                            .bearer_auth("x")
                            .send()
                            .await;
                    }
                }
            }
        };
        // 1. A crash between `create` and the database: the row forgets the server and the job
        // lease runs out, as if the process died there. The machine reads Running a moment before
        // its job ends (two writes, `transition` then `conclude`). A crash written in between would
        // be undone by that end, which marks the job `succeeded` again, and recovery would never
        // take it. So the crash waits for the job's end.
        let mut ended = false;
        for _ in 0..crate::e2e::looks(100) {
            let state: String = sqlx::query_scalar(
                "SELECT state FROM p_provisioner.machine_jobs WHERE machine_id = $1 AND kind = 'machine.provision'",
            )
            .bind(&ids[0])
            .fetch_one(platform.app.inspect())
            .await
            .expect("the provision job");
            if state == "succeeded" {
                ended = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(ended, "{}'s provision job never ended", ids[0]);
        sqlx::query(
            "UPDATE p_provisioner.machines SET state = 'creating', provider_server_id = NULL, ipv4 = NULL WHERE machine_id = $1",
        )
        .bind(&ids[0])
        .execute(platform.app.inspect())
        .await
        .expect("forget the server");
        let crashed = sqlx::query(
            "UPDATE p_provisioner.machine_jobs SET state = 'running', lease_until = now() - interval '1 minute',
                    steps = '[]'::jsonb WHERE machine_id = $1 AND kind = 'machine.provision' AND state = 'succeeded'",
        )
        .bind(&ids[0])
        .execute(platform.app.inspect())
        .await
        .expect("an expired lease");
        assert_eq!(
            crashed.rows_affected(),
            1,
            "nothing but the crash wrote to the job after it ended"
        );
        let adopted = until_state(&a, &ids[0], MachineState::Running).await;
        assert_eq!(
            adopted.provider_server_id, views[0].provider_server_id,
            "the same server, adopted"
        );
        // 2. Deleted behind the provisioner's back.
        let server = views[1].provider_server_id.clone().expect("server");
        let answer: serde_json::Value = http
            .post(api(&format!("/servers/{server}/actions/change_protection")))
            .bearer_auth("x")
            .json(&json!({ "delete": false }))
            .send()
            .await
            .expect("unprotect")
            .json()
            .await
            .unwrap_or_default();
        act(answer).await;
        let answer: serde_json::Value = http
            .delete(api(&format!("/servers/{server}")))
            .bearer_auth("x")
            .send()
            .await
            .expect("delete")
            .json()
            .await
            .unwrap_or_default();
        act(answer).await;
        // 3. Powered off behind its back.
        let off: u64 = views[2]
            .provider_server_id
            .clone()
            .expect("server")
            .parse()
            .expect("id");
        platform.hcloud.set_server_status(off, "off");
        // 4. A stray managed server with no row (the known-bad control).
        let stray: serde_json::Value = http
            .post(api("/servers"))
            .bearer_auth("x")
            .json(&json!({ "name": format!("stray-{run}"), "server_type": "cpx31", "image": "ubuntu-24.04", "location": "fsn1",
                "labels": { "one.ever.co/managed-by": "ever-one-provisioner", "one.ever.co/env": "dev",
                            "one.ever.co/role": "agent-instance", "one.ever.co/machine": format!("stray{run}") } }))
            .send()
            .await
            .expect("stray")
            .json()
            .await
            .expect("json");
        let stray_id = stray["server"]["id"].as_u64().expect("stray id");
        act(stray.clone()).await;
        until_state(&a, &ids[1], MachineState::Failed).await;
        let mut orphan_seen = false;
        for _ in 0..crate::e2e::looks(200) {
            let n: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM p_provisioner.reconcile_findings WHERE kind = 'orphan' AND target_id = $1 AND provider_id = $2",
            )
            .bind(&target)
            .bind(stray_id.to_string())
            .fetch_one(platform.app.inspect())
            .await
            .expect("findings");
            if n > 0 {
                orphan_seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(orphan_seen, "the stray server is reported, never deleted");
        assert!(
            platform
                .hcloud
                .servers()
                .iter()
                .any(|s| s["id"].as_u64() == Some(stray_id)),
            "the reconciler deletes nothing"
        );
        let kinds = kinds_of(&platform, &format!("{run}-c1")).await;
        assert!(
            kinds.iter().any(|k| k == "machine.unhealthy")
                && kinds.iter().any(|k| k == "machine.failed"),
            "{kinds:?}"
        );
        let kinds = kinds_of(&platform, &format!("{run}-c2")).await;
        assert!(
            kinds.iter().any(|k| k == "machine.unhealthy"),
            "provider_off: {kinds:?}"
        );
        for _ in 0..crate::e2e::looks(100) {
            if platform
                .hcloud
                .servers()
                .iter()
                .any(|s| s["id"].as_u64() == Some(off) && s["status"] == "running")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            a.machine(&ids[2]).await.expect("GET").state,
            MachineState::Running,
            "started once, not failed"
        );
        // Staff remove the stray server; the next run reports no orphan over the fleet.
        let answer: serde_json::Value = http
            .delete(api(&format!("/servers/{stray_id}")))
            .bearer_auth("x")
            .send()
            .await
            .expect("delete stray")
            .json()
            .await
            .unwrap_or_default();
        act(answer).await;
        // A run is dated from its start: one that read the fleet before this moment and was written
        // down after it still counts the stray server.
        let since = time::OffsetDateTime::now_utc();
        let mut clean = None;
        for _ in 0..crate::e2e::looks(200) {
            let row: Option<(i32, i32, i32, bool)> = sqlx::query_as(
                "SELECT orphans, missing, machines, started_at <> finished_at
                   FROM p_provisioner.reconcile_runs
                  WHERE started_at > $1 AND finished_at IS NOT NULL AND $2 = ANY(target_ids)
                  ORDER BY started_at DESC LIMIT 1",
            )
            .bind(since)
            .bind(&target)
            .fetch_optional(platform.app.inspect())
            .await
            .expect("runs");
            if row.is_some() {
                clean = row;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let (orphans, missing, machines, dated) = clean.expect("a run after the chaos");
        assert!(dated, "a run's start is not the moment it was written down");
        assert_eq!(
            (orphans, missing),
            (0, 0),
            "after the chaos the reconciler finds no orphans"
        );
        assert!(machines >= 3);
    }

    /// A1-4: a listing read just before a server was created leaves it out, while its machine
    /// already runs (the provision ended between the listing and the rows). The reconciler asks
    /// the provider for that server before it calls the machine missing, so the machine stays
    /// Running. A server that is gone still fails its machine (the chaos test).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_the_listing_missed_is_not_missing() {
        let run = run_id();
        let target = format!("late-{run}");
        let target_for_edit = target.clone();
        let Some(platform) = Platform::start_with(move |p| {
            if let Some(targets) = p["platform_targets"].as_array_mut() {
                // This app reconciles only its own target: other tests' machines live on other doubles.
                targets.retain(|t| t["target_id"] == "conf-hetzner-eu");
                for t in targets.iter_mut() {
                    if t["target_id"] == "conf-hetzner-eu" {
                        t["target_id"] = json!(target_for_edit);
                    }
                }
            }
            p["reconcile_interval_s"] = json!(1);
            p["orphan_grace_s"] = json!(0);
        })
        .await
        else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let tenant = format!("{run}-late");
        a.put_tenant_quota(&tenant, &quota(2), None)
            .await
            .expect("tenant");
        let instance = format!("{run}-l0");
        let id = a
            .create_machine(
                &machine_spec(
                    &tenant,
                    &instance,
                    "etie_e2e-token-not-a-secret",
                    "eu",
                    "hetzner",
                ),
                None,
            )
            .await
            .expect("create")
            .machine_id;
        let view = until_state_explained(&platform, &a, &id, MachineState::Running).await;
        let server: u64 = view
            .provider_server_id
            .clone()
            .expect("server")
            .parse()
            .expect("id");
        platform.hcloud.set_server_listed(server, false);
        // Two whole runs that read the fleet after the gap opened.
        let since = time::OffsetDateTime::now_utc();
        let mut missed: Vec<i32> = Vec::new();
        for _ in 0..crate::e2e::looks(200) {
            missed = sqlx::query_scalar(
                "SELECT missing FROM p_provisioner.reconcile_runs
                  WHERE started_at > $1 AND finished_at IS NOT NULL AND $2 = ANY(target_ids)
                  ORDER BY started_at",
            )
            .bind(since)
            .bind(&target)
            .fetch_all(platform.app.inspect())
            .await
            .expect("runs");
            if missed.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        platform.hcloud.set_server_listed(server, true);
        assert!(missed.len() >= 2, "two runs after the gap: {missed:?}");
        assert!(
            missed.iter().all(|n| *n == 0),
            "no run calls it missing: {missed:?}"
        );
        assert_eq!(
            a.machine(&id).await.expect("GET").state,
            MachineState::Running,
            "still running"
        );
        let kinds = kinds_of(&platform, &instance).await;
        assert!(
            !kinds
                .iter()
                .any(|k| k == "machine.unhealthy" || k == "machine.failed"),
            "{kinds:?}"
        );
    }

    /// A1-5: a machine stopped past `hibernate_after` hibernates when the gate names a verified
    /// export; without one, `machine.hibernate_due` is sent once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_machine_stopped_too_long_hibernates_only_with_an_export() {
        let run = run_id();
        let target = format!("timer-{run}");
        let target_for_edit = target.clone();
        let Some(platform) = Platform::start_with(move |p| {
            if let Some(targets) = p["platform_targets"].as_array_mut() {
                // This app reconciles only its own target: other tests' machines live on other doubles.
                targets.retain(|t| t["target_id"] == "conf-hetzner-eu");
                for t in targets.iter_mut() {
                    if t["target_id"] == "conf-hetzner-eu" {
                        t["target_id"] = json!(target_for_edit);
                    }
                }
            }
            p["reconcile_interval_s"] = json!(1);
            p["hibernate_after_s"] = json!(1);
            p["orphan_grace_s"] = json!(3600);
        })
        .await
        else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let tenant = format!("{run}-timer");
        a.put_tenant_quota(&tenant, &quota(4), None)
            .await
            .expect("tenant");
        let instance = format!("{run}-t1");
        let id = a
            .create_machine(
                &machine_spec(
                    &tenant,
                    &instance,
                    "etie_e2e-token-not-a-secret",
                    "eu",
                    "hetzner",
                ),
                None,
            )
            .await
            .expect("create")
            .machine_id;
        until_state(&a, &id, MachineState::Running).await;
        stop(&a, &id).await;
        wait_kind(&platform, &instance, "machine.hibernate_due").await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let due = kinds_of(&platform, &instance)
            .await
            .iter()
            .filter(|k| *k == "machine.hibernate_due")
            .count();
        assert_eq!(due, 1, "once per stopped period");
        assert_eq!(
            a.machine(&id).await.expect("GET").state,
            MachineState::Stopped,
            "nothing moves without an export"
        );
        gates(&platform)
            .set(Arc::new(FixtureGate {
                ids: Vec::new(),
                latest: true,
            }))
            .unwrap();
        until_state(&a, &id, MachineState::Hibernated).await;
        let audit: Option<String> = sqlx::query_scalar(
            "SELECT caller_subject FROM p_provisioner.machine_destroy_audit WHERE instance_id = $1 AND reason = 'hibernate'",
        )
        .bind(&instance)
        .fetch_optional(platform.app.inspect())
        .await
        .expect("audit")
        .flatten();
        assert_eq!(audit.as_deref(), Some("system:hibernate-after-72h"));
    }

    /// A1-6: cost accrues by state and cost model; the report's tenant total equals its instance
    /// rows and the statement; `total_usd = machine_usd + inference_usd` with the gateway's cost;
    /// the statement verifies.
    #[tokio::test(flavor = "multi_thread")]
    async fn cost_is_accrued_reported_and_signed_at_cost() {
        let run = run_id();
        let target = format!("cost-{run}");
        let target_for_edit = target.clone();
        let Some(platform) = Platform::start_with(move |p| {
            if let Some(targets) = p["platform_targets"].as_array_mut() {
                // This app reconciles only its own target: other tests' machines live on other doubles.
                targets.retain(|t| t["target_id"] == "conf-hetzner-eu");
                for t in targets.iter_mut() {
                    if t["target_id"] == "conf-hetzner-eu" {
                        t["target_id"] = json!(target_for_edit);
                        // Test-only rates large enough to show within seconds (not a price list).
                        t["cost_model"] = json!({ "kind": "rate_card", "rate_card": {
                            "eur_per_vcpu_hour": "36", "eur_per_gb_ram_hour": "3.6",
                            "eur_per_gb_disk_month": "730", "eur_per_ipv4_month": "730" } });
                    }
                }
            }
            p["cost_accrue_interval_s"] = json!(1);
        })
        .await
        else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let tenant = format!("{run}-cost");
        a.put_tenant_quota(&tenant, &quota(4), None)
            .await
            .expect("tenant");
        let instance = format!("{run}-k1");
        let id = a
            .create_machine(
                &machine_spec(
                    &tenant,
                    &instance,
                    "etie_e2e-token-not-a-secret",
                    "eu",
                    "hetzner",
                ),
                None,
            )
            .await
            .expect("create")
            .machine_id;
        until_state(&a, &id, MachineState::Running).await;
        // The gateway's hourly row for this instance (its own e2e proves how rows are written).
        let hour = time::OffsetDateTime::now_utc()
            .replace_minute(0)
            .and_then(|t| t.replace_second(0))
            .and_then(|t| t.replace_nanosecond(0))
            .expect("hour");
        sqlx::query(
            "INSERT INTO p_inference_gateway.usage_hourly (hour_utc, instance_id, runtime, model, task_class, caller,
                 tenant_id, client_id, managed, cost_centre, model_provider, requests, cost_usd)
             VALUES ($1, $2, 'claude-code', 'anthropic/m', 'code', $3, $4, 'client-1', true, 'production', 'anthropic', 2, 0.123456)",
        )
        .bind(hour)
        .bind(&instance)
        .bind(fixture::CALLER_A)
        .bind(&tenant)
        .execute(platform.app.inspect())
        .await
        .expect("an inference row");
        let mut accrued = false;
        for _ in 0..crate::e2e::looks(200) {
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM p_provisioner.machine_cost_hours WHERE machine_id = $1 AND running_s > 0")
                .bind(&id)
                .fetch_one(platform.app.inspect())
                .await
                .expect("hours");
            if n > 0 {
                accrued = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(accrued, "the running machine accrued");
        let day = |t: time::OffsetDateTime| {
            format!("{:04}-{:02}-{:02}", t.year(), u8::from(t.month()), t.day())
        };
        let now = time::OffsetDateTime::now_utc();
        let (from, to) = (
            day(now - time::Duration::days(1)),
            day(now + time::Duration::days(1)),
        );
        let per_instance = a
            .cost_report(Some(&tenant), &from, &to)
            .await
            .expect("report");
        let row = per_instance
            .iter()
            .find(|r| r.instance_id.as_deref() == Some(instance.as_str()))
            .expect("the instance's row");
        assert!(
            row.compute_eur > rust_decimal::Decimal::ZERO
                && row.running_hours >= rust_decimal::Decimal::ZERO,
            "{row:?}"
        );
        assert_eq!(row.inference_usd, rust_decimal::Decimal::new(123_456, 6));
        assert_eq!(
            row.total_usd,
            (row.machine_usd + row.inference_usd).round_dp(4)
        );
        assert_eq!(row.cost_basis, "rate_card");
        // The machine runs on, so its cost may grow between two reads. The tenant's total is held
        // against its instances' only when theirs is the same before and after it.
        let total = |rows: &[CostReportRow]| -> rust_decimal::Decimal {
            rows.iter().map(|r| r.total_usd).sum()
        };
        let by_tenant_path =
            format!("/v1/cost-report?tenant_id={tenant}&from={from}&to={to}&group_by=tenant");
        let mut compared = false;
        for _ in 0..100 {
            let before = a
                .cost_report(Some(&tenant), &from, &to)
                .await
                .expect("before");
            let by_tenant: Vec<CostReportRow> = a
                .raw("GET", &by_tenant_path, None, None)
                .await
                .map(|r| serde_json::from_value(r.body).expect("rows"))
                .expect("by tenant");
            let after = a
                .cost_report(Some(&tenant), &from, &to)
                .await
                .expect("after");
            if total(&before) == total(&after) {
                assert_eq!(total(&by_tenant), total(&before));
                compared = true;
                break;
            }
        }
        assert!(compared, "the cost stood still while it was read");
        let period = format!("{:04}-{:02}", now.year(), u8::from(now.month()));
        let statement = a.cost_statement(&tenant, &period).await.expect("statement");
        assert_eq!(statement.status, "open");
        assert!(
            ever_one_plugin_provisioner::cost::verify(&statement),
            "the signature verifies"
        );
        let mut forged = statement.clone();
        forged.totals["total_usd"] = json!("0");
        assert!(
            !ever_one_plugin_provisioner::cost::verify(&forged),
            "a changed total fails"
        );
        assert!(
            statement
                .rows
                .iter()
                .any(|r| r.inference_usd == rust_decimal::Decimal::new(123_456, 6))
        );
        // Without fx the cost routes say so (the known-bad configuration).
        let csv = a
            .raw(
                "GET",
                &format!("/v1/cost-report?tenant_id={tenant}&from={from}&to={to}&format=csv"),
                None,
                None,
            )
            .await
            .expect("csv");
        assert_eq!(csv.status, 200);
    }

    /// Spec 018 decision 7: `:revoke` isolates the machine and revokes its identity.
    #[tokio::test(flavor = "multi_thread")]
    async fn revoke_isolates_the_machine_and_its_identity() {
        let Some(platform) = Platform::start().await else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let run = run_id();
        let tenant = format!("{run}-rv");
        a.put_tenant_quota(&tenant, &quota(2), None)
            .await
            .expect("tenant");
        let instance = format!("{run}-r1");
        let id = a
            .create_machine(
                &machine_spec(
                    &tenant,
                    &instance,
                    "etie_e2e-token-not-a-secret",
                    "eu",
                    "hetzner",
                ),
                None,
            )
            .await
            .expect("create")
            .machine_id;
        let view = until_state(&a, &id, MachineState::Running).await;
        a.issue_identity(
            &id,
            &issue(&view, "2026.10", None, false),
            Some(&format!("{run}-rv")),
        )
        .await
        .expect("issue");
        a.revoke_machine(
            &id,
            &ReasonRequest {
                reason: "e2e".into(),
                incident_id: None,
            },
            None,
        )
        .await
        .expect(":revoke");
        assert_eq!(
            a.machine(&id).await.expect("GET").state,
            MachineState::Quarantined
        );
        assert!(
            !ever_one_plugin_provisioner::bao::memory_instance(&instance).role,
            "the role is deleted"
        );
        let live: i64 = sqlx::query_scalar("SELECT count(*) FROM p_provisioner.identity_certs WHERE machine_id = $1 AND revoked_at IS NULL")
            .bind(&id)
            .fetch_one(platform.app.inspect())
            .await
            .expect("certs");
        assert_eq!(live, 0);
    }
}

// ── spec 019: export before destroy on every backend ─────────────────────────────────────────

/// Spec 019 A13-1…A13-6 against the real service, the Hetzner, Proxmox and S3 doubles and the
/// memory secrets backend: the real export gate (no fixture), Ever One's own verification, the
/// hand-over and the restore, legal hold, the wipe and Ever One's own retention.
mod export_before_destroy {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use ever_one_platform_api::provisioner::{
        DestroyRequest, Event, ExportComplete, ExportCreated, ExportManifest, ExportRequest,
        ExportState, ExportView, HandoverRequest, HibernateRequest, LegalHoldRequest, MachineState,
        StopRequest, WipeReport, WipeRequest,
    };
    use ever_one_platform_client::PlatformClient;
    use ever_one_platform_conformance::fixture;
    use ever_one_workspace_export::{Manifest, Root};
    use serde_json::json;

    use super::{BUCKET, Platform, machine_spec, own_target, problem, quota, run_id, until_state};

    /// A machine-shaped workspace with a unique plaintext marker in it (to prove no plaintext
    /// object ever reaches the bucket), plus what the export leaves out.
    struct Tree {
        dir: PathBuf,
        marker: String,
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Tree {
        fn new(run: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("export-{run}-{}", ulid::Ulid::new()));
            let marker = format!("PLAINTEXT-MARKER-{run}-{}", ulid::Ulid::new());
            let t = Self { dir, marker };
            t.write(
                "workspace/acme/api/README.md",
                format!("# api\n{}\n", t.marker).as_bytes(),
            );
            t.write("workspace/acme/api/src/main.rs", b"fn main() {}\n");
            t.write("workspace/acme/api/node_modules/x/index.js", b"left out");
            t.write("work/task-1/notes.txt", b"notes\n");
            t.write("memory/brief.md", b"the brief\n");
            t.write("home-agent/.claude/settings.json", b"{}\n");
            t.write("home-agent/.cache/big", b"left out");
            // Over 128 KiB of noise: the ciphertext spans several age chunks.
            let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
            let noise: Vec<u8> = (0..160 * 1024)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed.to_le_bytes()[0]
                })
                .collect();
            t.write("workspace/acme/api/blob.bin", &noise);
            t
        }

        fn write(&self, rel: &str, body: &[u8]) {
            let path = self.dir.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, body).expect("write");
        }

        fn roots(&self) -> Vec<Root> {
            ["workspace", "work", "memory", "home-agent"]
                .iter()
                .map(|n| Root::new(n, self.dir.join(n)))
                .collect()
        }

        fn pack(&self, recipient: &str) -> (Manifest, Vec<u8>) {
            ever_one_workspace_export::pack(&self.roots(), recipient, Vec::new()).expect("pack")
        }
    }

    fn contract(m: &Manifest) -> ExportManifest {
        ExportManifest {
            file_count: m.file_count,
            bytes: m.bytes,
            sha256_tar: m.sha256_tar.clone(),
            sha256_ciphertext: m.sha256_ciphertext.clone(),
            git_heads: m.git_heads.clone(),
            skipped: m.skipped,
            format: m.format.clone(),
        }
    }

    async fn upload(created: &ExportCreated, bytes: &[u8]) {
        let http = reqwest::Client::new();
        let size = usize::try_from(created.upload.part_size).expect("size");
        for (n, chunk) in bytes.chunks(size).enumerate() {
            let r = http
                .put(&created.upload.urls[n])
                .body(chunk.to_vec())
                .send()
                .await
                .expect("upload");
            assert!(r.status().is_success(), "part {}: {}", n + 1, r.status());
        }
    }

    async fn open(a: &PlatformClient, machine: &str, retention_days: u16) -> ExportCreated {
        a.create_export(
            machine,
            &ExportRequest {
                reason: "offboarding".into(),
                retention_days,
            },
            None,
        )
        .await
        .expect("POST exports")
    }

    /// Waits for the verification to end.
    async fn settled(a: &PlatformClient, id: &str) -> ExportView {
        for _ in 0..crate::e2e::looks(100) {
            let v = a.export(id).await.expect("GET export");
            if matches!(v.state, ExportState::Verified | ExportState::Failed) {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("export {id} never settled");
    }

    /// Downloads a hand-over once its copy is there.
    async fn ready(url: &str) -> Vec<u8> {
        for _ in 0..crate::e2e::looks(100) {
            let r = reqwest::get(url).await.expect("download");
            if r.status().is_success() {
                return r.bytes().await.expect("bytes").to_vec();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the copy was never ready");
    }

    /// Opens an export, uploads `bytes`, completes it with `manifest` and waits for the verdict.
    async fn export(
        a: &PlatformClient,
        machine: &str,
        bytes: &[u8],
        manifest: &ExportManifest,
    ) -> (ExportCreated, ExportView) {
        let created = open(a, machine, 30).await;
        upload(&created, bytes).await;
        a.complete_export(
            &created.export_id,
            &ExportComplete {
                manifest: manifest.clone(),
            },
            None,
        )
        .await
        .expect(":complete");
        let view = settled(a, &created.export_id).await;
        (created, view)
    }

    fn archive(export: Option<&str>, approvals: &[&str]) -> DestroyRequest {
        DestroyRequest {
            reason: "offboarding".into(),
            approval_refs: approvals.iter().map(|a| (*a).to_owned()).collect(),
            export_id: export.map(str::to_owned),
            mode: "archive".into(),
        }
    }

    async fn events_of(platform: &Platform, instance: &str) -> Vec<Event> {
        let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
            "SELECT kind, data FROM p_provisioner.machine_events WHERE instance_id = $1 ORDER BY seq",
        )
        .bind(instance)
        .fetch_all(platform.app.inspect())
        .await
        .expect("events");
        rows.into_iter()
            .map(|(kind, data)| {
                serde_json::from_value(
                    json!({ "id": "e", "type": kind, "at": "2026-10-25T00:00:00Z",
                    "tenant_id": "t", "labels": {}, "data": data }),
                )
                .expect("event")
            })
            .collect()
    }

    async fn wait_event(platform: &Platform, instance: &str, kind: &str) -> Event {
        for _ in 0..crate::e2e::looks(100) {
            if let Some(e) = events_of(platform, instance)
                .await
                .into_iter()
                .find(|e| e.kind == kind)
            {
                return e;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("no {kind} for {instance}");
    }

    async fn new_machine(
        a: &PlatformClient,
        tenant: &str,
        instance: &str,
        residency: &str,
        backend: &str,
    ) -> String {
        let id = a
            .create_machine(
                &machine_spec(
                    tenant,
                    instance,
                    "etie_e2e-token-not-a-secret",
                    residency,
                    backend,
                ),
                None,
            )
            .await
            .expect("create")
            .machine_id;
        until_state(a, &id, MachineState::Running).await;
        id
    }

    async fn stop(a: &PlatformClient, id: &str) {
        a.stop_machine(
            id,
            &StopRequest {
                mode: "graceful".into(),
                timeout_s: 5,
            },
            None,
        )
        .await
        .expect(":stop");
        until_state(a, id, MachineState::Stopped).await;
    }

    fn refused<T: std::fmt::Debug>(
        result: Result<T, ever_one_platform_client::ClientError>,
        reason: &str,
    ) {
        let p = problem(result);
        assert_eq!(p.reason.as_deref(), Some(reason), "{p:?}");
    }

    /// A13-1, A13-2, A13-6 on the Hetzner double: with the real gate, a destroy or hibernation
    /// without a verified export is refused — no export, a pending one, a corrupted one (in the
    /// first, a middle or the last chunk, truncated, with garbage after it), a lying manifest,
    /// another instance's, one opened before the machine's last running period; a good one lets the
    /// archive destroy through and the audit row names it.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(
        clippy::too_many_lines,
        reason = "every refusal, then the destroy it allows"
    )]
    async fn the_real_gate_refuses_every_destroy_without_a_verified_export() {
        let Some(platform) = Platform::start().await else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let run = run_id();
        let tenant = format!("{run}-gate");
        a.put_tenant_quota(&tenant, &quota(4), None)
            .await
            .expect("tenant");
        let instance = format!("{run}-g1");
        let id = new_machine(&a, &tenant, &instance, "eu", "hetzner").await;
        // No export at all: refused by the real gate (no fixture is registered here).
        refused(
            a.destroy_machine(&id, &archive(None, &[]), None).await,
            "export_not_verified",
        );
        refused(
            a.hibernate_machine(&id, &HibernateRequest { export_id: None }, None)
                .await,
            "export_not_verified",
        );
        let tree = Tree::new(&run);
        let pending = open(&a, &id, 30).await;
        let recipient = pending.recipient.clone().expect("the recipient (1.1.0)");
        refused(
            a.destroy_machine(&id, &archive(Some(&pending.export_id), &[]), None)
                .await,
            "export_not_verified",
        );
        let (manifest, good) = tree.pack(&recipient);
        assert!(good.len() > 2 * 65_536, "several chunks: {}", good.len());
        let honest = contract(&manifest);
        // A13-2: a byte flipped anywhere, a truncation, trailing garbage.
        let header = good
            .windows(4)
            .position(|w| w == b"\n---")
            .expect("age header")
            + 60;
        let mut bads: Vec<(&str, Vec<u8>)> = Vec::new();
        for (name, at) in [
            ("first", header + 5),
            ("middle", good.len() / 2),
            ("last", good.len() - 9),
        ] {
            let mut b = good.clone();
            b[at] ^= 0x01;
            bads.push((name, b));
        }
        bads.push(("truncated", good[..good.len() - 1000].to_vec()));
        let mut longer = good.clone();
        longer.extend_from_slice(b"garbage after the end");
        bads.push(("appended", longer));
        for (name, bytes) in &bads {
            let (created, view) = export(&a, &id, bytes, &honest).await;
            assert_eq!(view.state, ExportState::Failed, "{name}: {view:?}");
            assert!(
                matches!(
                    view.failed_check.as_deref(),
                    Some("decrypt" | "sha256_ciphertext")
                ),
                "{name}: {view:?}"
            );
            refused(
                a.destroy_machine(&id, &archive(Some(&created.export_id), &[]), None)
                    .await,
                "export_not_verified",
            );
            let failed = wait_event(&platform, &instance, "export.failed").await;
            assert!(failed.data["check"].is_string());
        }
        // A manifest that lies about the files or the bytes.
        for (check, lie) in [
            (
                "file_count",
                ExportManifest {
                    file_count: honest.file_count - 1,
                    ..honest.clone()
                },
            ),
            (
                "bytes",
                ExportManifest {
                    bytes: honest.bytes + 1,
                    ..honest.clone()
                },
            ),
            (
                "sha256_tar",
                ExportManifest {
                    sha256_tar: "0".repeat(64),
                    ..honest.clone()
                },
            ),
        ] {
            let (_, view) = export(&a, &id, &good, &lie).await;
            assert_eq!(view.failed_check.as_deref(), Some(check), "{view:?}");
        }
        // Another instance's verified export.
        let other_instance = format!("{run}-g2");
        let other = new_machine(&a, &tenant, &other_instance, "eu", "hetzner").await;
        let other_created = open(&a, &other, 30).await;
        let (om, ob) = tree.pack(other_created.recipient.as_deref().expect("recipient"));
        upload(&other_created, &ob).await;
        a.complete_export(
            &other_created.export_id,
            &ExportComplete {
                manifest: contract(&om),
            },
            None,
        )
        .await
        .expect(":complete");
        assert_eq!(
            settled(&a, &other_created.export_id).await.state,
            ExportState::Verified
        );
        refused(
            a.destroy_machine(&id, &archive(Some(&other_created.export_id), &[]), None)
                .await,
            "export_not_verified",
        );
        // Spec 019: the presigned URLs never reach the idempotency table; a replay of the same key
        // answers the same export with fresh URLs.
        let replay_key = format!("{run}-replay");
        let since: time::OffsetDateTime = sqlx::query_scalar("SELECT now()")
            .fetch_one(platform.app.inspect())
            .await
            .expect("now");
        let first = a
            .create_export(
                &id,
                &ExportRequest {
                    reason: "offboarding".into(),
                    retention_days: 30,
                },
                Some(&replay_key),
            )
            .await
            .expect("POST exports");
        let again = a
            .create_export(
                &id,
                &ExportRequest {
                    reason: "offboarding".into(),
                    retention_days: 30,
                },
                Some(&replay_key),
            )
            .await
            .expect("replay");
        assert_eq!(first.export_id, again.export_id);
        assert!(!again.upload.urls.is_empty() && again.upload.urls[0].contains("X-Amz-Signature"));
        let stored: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_provisioner.idempotency WHERE created_at >= $1 AND response::text LIKE '%X-Amz-Signature%'",
        )
        .bind(since)
        .fetch_one(platform.app.inspect())
        .await
        .expect("scan");
        assert_eq!(stored, 0, "no presigned URL is stored");
        // A part smaller than the part size before the last: the store refuses to complete the upload,
        // and the export ends failed (non-retryable).
        let small = open(&a, &id, 30).await;
        let http = reqwest::Client::new();
        for (n, body) in [(0, vec![1u8; 1024]), (1, vec![2u8; 1024])] {
            let r = http
                .put(&small.upload.urls[n])
                .body(body)
                .send()
                .await
                .expect("upload");
            assert!(r.status().is_success());
        }
        let refused_upload = problem(
            a.complete_export(
                &small.export_id,
                &ExportComplete {
                    manifest: honest.clone(),
                },
                None,
            )
            .await,
        );
        assert_eq!(
            refused_upload.reason.as_deref(),
            Some("upload_refused"),
            "{refused_upload:?}"
        );
        assert_eq!(
            a.export(&small.export_id)
                .await
                .expect("GET")
                .failed_check
                .as_deref(),
            Some("upload")
        );
        // The good export: Ever One's own figures, and manifest.json beside the object.
        let (created, view) = export(&a, &id, &good, &honest).await;
        assert_eq!(view.state, ExportState::Verified, "{view:?}");
        assert_eq!(view.file_count, Some(manifest.file_count));
        assert_eq!(view.bytes, Some(manifest.bytes));
        assert_eq!(
            view.sha256_tar.as_deref(),
            Some(manifest.sha256_tar.as_str())
        );
        assert_eq!(
            view.sha256_ciphertext.as_deref(),
            Some(manifest.sha256_ciphertext.as_str())
        );
        let key = view.object_key.clone().expect("object key");
        // Written right after the verdict (best effort): give it a moment.
        let mut doc = None;
        for _ in 0..crate::e2e::looks(100) {
            doc = platform.s3.object(BUCKET, &format!("{key}.manifest.json"));
            if doc.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let doc = doc.expect("manifest.json");
        let doc: serde_json::Value = serde_json::from_slice(&doc).expect("json");
        assert_eq!(doc["verification"]["file_count"], manifest.file_count);
        // A new running period after the export: the export no longer covers the machine.
        stop(&a, &id).await;
        a.start_machine(&id, None).await.expect(":start");
        until_state(&a, &id, MachineState::Running).await;
        refused(
            a.destroy_machine(&id, &archive(Some(&created.export_id), &[]), None)
                .await,
            "export_not_verified",
        );
        // A fresh export opened in this period lets the archive destroy through.
        let (fresh, view) = export(&a, &id, &good, &honest).await;
        assert_eq!(view.state, ExportState::Verified);
        let server = a
            .machine(&id)
            .await
            .expect("GET")
            .provider_server_id
            .expect("server");
        a.destroy_machine(&id, &archive(Some(&fresh.export_id), &[]), None)
            .await
            .expect(":destroy");
        until_state(&a, &id, MachineState::Deleted).await;
        assert!(
            !platform.hcloud.servers().iter().any(|s| s["id"]
                .as_u64()
                .map(|i| i.to_string())
                .as_deref()
                == Some(server.as_str())),
            "the server is gone"
        );
        // A13-6: the destroy audit row names the export with Ever One's own figures.
        let (export_id, sha, until): (Option<String>, Option<String>, Option<time::OffsetDateTime>) =
            sqlx::query_as(
                "SELECT export_id, verified_sha256_ciphertext, retention_until FROM p_provisioner.machine_destroy_audit
                  WHERE instance_id = $1",
            )
            .bind(&instance)
            .fetch_one(platform.app.inspect())
            .await
            .expect("audit row");
        assert_eq!(export_id.as_deref(), Some(fresh.export_id.as_str()));
        assert_eq!(sha.as_deref(), Some(manifest.sha256_ciphertext.as_str()));
        assert_eq!(until, Some(view.retention_until));
        let destroyed = wait_event(&platform, &instance, "machine.destroyed").await;
        assert_eq!(destroyed.data["export_id"], fresh.export_id.as_str());
    }

    /// A13-1 on the Proxmox double and the Hetzner hibernation: the same gate on every backend.
    #[tokio::test(flavor = "multi_thread")]
    async fn proxmox_and_hibernation_pass_the_same_gate() {
        let Some(platform) = Platform::start().await else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let run = run_id();
        a.put_tenant_quota(fixture::ADMITTED_TENANT, &quota(9), None)
            .await
            .expect("tenant");
        let tree = Tree::new(&run);
        let instance = format!("{run}-p1");
        let id = new_machine(
            &a,
            fixture::ADMITTED_TENANT,
            &instance,
            "homelab",
            "proxmox",
        )
        .await;
        refused(
            a.destroy_machine(&id, &archive(None, &[]), None).await,
            "export_not_verified",
        );
        let created = open(&a, &id, 30).await;
        let (m, bytes) = tree.pack(created.recipient.as_deref().expect("recipient"));
        upload(&created, &bytes).await;
        a.complete_export(
            &created.export_id,
            &ExportComplete {
                manifest: contract(&m),
            },
            None,
        )
        .await
        .expect(":complete");
        assert_eq!(
            settled(&a, &created.export_id).await.state,
            ExportState::Verified
        );
        a.destroy_machine(&id, &archive(Some(&created.export_id), &[]), None)
            .await
            .expect(":destroy");
        until_state(&a, &id, MachineState::Deleted).await;
        // Hetzner hibernation: an export opened in the running period, then stop, then hibernate.
        let tenant = format!("{run}-hib");
        a.put_tenant_quota(&tenant, &quota(2), None)
            .await
            .expect("tenant");
        let hinstance = format!("{run}-h1");
        let hid = new_machine(&a, &tenant, &hinstance, "eu", "hetzner").await;
        let hcreated = open(&a, &hid, 30).await;
        let (hm, hb) = tree.pack(hcreated.recipient.as_deref().expect("recipient"));
        upload(&hcreated, &hb).await;
        a.complete_export(
            &hcreated.export_id,
            &ExportComplete {
                manifest: contract(&hm),
            },
            None,
        )
        .await
        .expect(":complete");
        assert_eq!(
            settled(&a, &hcreated.export_id).await.state,
            ExportState::Verified
        );
        stop(&a, &hid).await;
        a.hibernate_machine(
            &hid,
            &HibernateRequest {
                export_id: Some(hcreated.export_id.clone()),
            },
            None,
        )
        .await
        .expect(":hibernate");
        until_state(&a, &hid, MachineState::Hibernated).await;
    }

    /// A13-3: the customer's copy opens with the customer's key and not with the instance's; a
    /// fresh instance restores the export through a `restore` hand-over to its own key; no
    /// plaintext object ever exists in the bucket.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines, reason = "two hand-overs and a restore")]
    async fn the_export_hands_over_and_restores_into_a_fresh_instance() {
        let Some(platform) = Platform::start().await else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let run = run_id();
        let tenant = format!("{run}-ho");
        a.put_tenant_quota(&tenant, &quota(2), None)
            .await
            .expect("tenant");
        let instance = format!("{run}-ho1");
        let id = new_machine(&a, &tenant, &instance, "eu", "hetzner").await;
        let tree = Tree::new(&run);
        let created = open(&a, &id, 30).await;
        let (manifest, bytes) = tree.pack(created.recipient.as_deref().expect("recipient"));
        upload(&created, &bytes).await;
        // Not verified yet: no hand-over.
        refused(
            a.handover_export(
                &created.export_id,
                &HandoverRequest {
                    age_recipient: ever_one_workspace_export::generate().recipient,
                    recipient_kind: "customer".into(),
                    ttl_h: 72,
                },
                None,
            )
            .await,
            "export_not_verified",
        );
        a.complete_export(
            &created.export_id,
            &ExportComplete {
                manifest: contract(&manifest),
            },
            None,
        )
        .await
        .expect(":complete");
        assert_eq!(
            settled(&a, &created.export_id).await.state,
            ExportState::Verified
        );
        let bad = problem(
            a.handover_export(
                &created.export_id,
                &HandoverRequest {
                    age_recipient: "ssh-ed25519 AAAA".into(),
                    recipient_kind: "customer".into(),
                    ttl_h: 72,
                },
                None,
            )
            .await,
        );
        assert_eq!(bad.status, 422);
        // The customer's copy.
        let customer = ever_one_workspace_export::generate();
        let view = a
            .handover_export(
                &created.export_id,
                &HandoverRequest {
                    age_recipient: customer.recipient.clone(),
                    recipient_kind: "customer".into(),
                    ttl_h: 72,
                },
                None,
            )
            .await
            .expect(":handover");
        let ready = wait_event(&platform, &instance, "export.handover_ready").await;
        assert_eq!(ready.data["handover_id"], view.handover_id.as_str());
        let copy = reqwest::get(&view.url)
            .await
            .expect("download")
            .bytes()
            .await
            .expect("bytes")
            .to_vec();
        let no_cipher_hash = Manifest {
            sha256_ciphertext: String::new(),
            ..manifest.clone()
        };
        let figures =
            ever_one_workspace_export::verify(copy.as_slice(), &customer.identity, &no_cipher_hash)
                .expect("the copy opens with the customer's key");
        assert_eq!(figures.sha256_tar, manifest.sha256_tar);
        let instance_identity =
            ever_one_plugin_provisioner::bao::memory_archive_identity(&instance)
                .expect("the instance identity (memory backend)");
        assert!(
            ever_one_workspace_export::verify(copy.as_slice(), &instance_identity, &no_cipher_hash)
                .is_err(),
            "the copy does not open with the instance identity"
        );
        // Restore into a fresh instance: its own ephemeral key, a `restore` hand-over, unpack.
        let fresh_key = ever_one_workspace_export::generate();
        let restore = a
            .handover_export(
                &created.export_id,
                &HandoverRequest {
                    age_recipient: fresh_key.recipient.clone(),
                    recipient_kind: "restore".into(),
                    ttl_h: 1,
                },
                None,
            )
            .await
            .expect(":handover restore");
        let mut restore_copy = Vec::new();
        for _ in 0..crate::e2e::looks(100) {
            let r = reqwest::get(&restore.url).await.expect("download");
            if r.status().is_success() {
                restore_copy = r.bytes().await.expect("bytes").to_vec();
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!restore_copy.is_empty(), "the restore copy is ready");
        let fresh_dir =
            std::env::temp_dir().join(format!("export-fresh-{run}-{}", ulid::Ulid::new()));
        let roots: Vec<Root> = ["workspace", "work", "memory", "home-agent"]
            .iter()
            .map(|n| Root::new(n, fresh_dir.join(n)))
            .collect();
        let restored = ever_one_workspace_export::unpack(
            restore_copy.as_slice(),
            &fresh_key.identity,
            Some(&no_cipher_hash),
            &roots,
            false,
        )
        .expect("restore into a fresh instance");
        assert_eq!(restored.figures.file_count, manifest.file_count);
        assert_eq!(restored.links_left_out, 0);
        for rel in [
            "workspace/acme/api/README.md",
            "workspace/acme/api/blob.bin",
            "workspace/acme/api/src/main.rs",
            "work/task-1/notes.txt",
            "memory/brief.md",
            "home-agent/.claude/settings.json",
        ] {
            assert_eq!(
                std::fs::read(fresh_dir.join(rel)).expect(rel),
                std::fs::read(tree.dir.join(rel)).expect(rel),
                "{rel}"
            );
        }
        assert!(!fresh_dir.join("workspace/acme/api/node_modules").exists());
        assert!(!fresh_dir.join("home-agent/.cache").exists());
        let _ = std::fs::remove_dir_all(&fresh_dir);
        // No plaintext object: every version under the instance's prefix is age ciphertext or the
        // figures document, and none holds the marker.
        let listed = a.export(&created.export_id).await.expect("GET");
        assert_eq!(listed.handovers.len(), 2, "{listed:?}");
        let key = listed.object_key.expect("key");
        let prefix = &key[..=key.rfind('/').expect("prefix")];
        let versions = platform.s3.versions(BUCKET, prefix);
        assert!(versions.len() >= 4, "{versions:?}");
        for v in &versions {
            let body = platform.s3.object(BUCKET, &v.key).expect("object");
            assert!(
                body.starts_with(b"age-encryption.org/v1") || v.key.ends_with(".manifest.json"),
                "{} is neither ciphertext nor the figures",
                v.key
            );
            assert!(
                !body
                    .windows(tree.marker.len())
                    .any(|w| w == tree.marker.as_bytes()),
                "{} holds plaintext",
                v.key
            );
        }
        let _ = Path::new("");
    }

    /// A13-3 and A13-8 together: the runtime's own export (the function `export_workspace` runs)
    /// streams into the real provisioner's presigned part URLs and Ever One verifies it; the
    /// customer's copy opens with the customer's key; a fresh instance's runtime restores it through
    /// `restore_workspace`'s two phases (`prepare` → `:handover {restore}` → `fetch`), its key never
    /// leaving its memory.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(
        clippy::too_many_lines,
        reason = "an export, two hand-overs and a restore"
    )]
    async fn the_runtime_exports_and_a_fresh_runtime_restores() {
        use ever_one_instance_agent::export::Archive;
        use ever_one_instance_proto::link::{
            ExportUpload, ExportWorkspaceArgs, RestorePhase, RestoreWorkspaceArgs,
        };

        let Some(platform) = Platform::start().await else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let run = run_id();
        let tenant = format!("{run}-rt");
        a.put_tenant_quota(&tenant, &quota(2), None)
            .await
            .expect("tenant");
        let instance = format!("{run}-rt1");
        let id = new_machine(&a, &tenant, &instance, "eu", "hetzner").await;
        let tree = Tree::new(&run);
        let created = open(&a, &id, 30).await;
        let recipient = created.recipient.clone().expect("recipient");
        // The runtime reads the recipient from the secrets edge (`kv-instances/<id>/archive`), where
        // Ever One wrote it; the controller passes its copy, and the two must agree.
        let runtime = Archive::with_roots(reqwest::Client::new(), tree.roots());
        let args = ExportWorkspaceArgs {
            export_id: created.export_id.clone(),
            upload: ExportUpload {
                urls: created.upload.urls.clone(),
                part_size: created.upload.part_size,
                expires_at: created.upload.expires_at,
            },
            recipient: recipient.clone(),
        };
        let other = ever_one_workspace_export::generate().recipient;
        let mismatch = runtime
            .export(&args, Some(&other))
            .await
            .expect_err("another recipient");
        assert_eq!(mismatch.code, "recipient_mismatch");
        let done = runtime
            .export(&args, Some(&recipient))
            .await
            .expect("export_workspace");
        assert_eq!(done.export_id, created.export_id);
        // The controller passes the runtime's manifest on as it is.
        let claimed = serde_json::to_value(&done.manifest).expect("manifest");
        let manifest: Manifest = serde_json::from_value(claimed).expect("the format's manifest");
        a.complete_export(
            &created.export_id,
            &ExportComplete {
                manifest: contract(&manifest),
            },
            None,
        )
        .await
        .expect(":complete");
        let view = settled(&a, &created.export_id).await;
        assert_eq!(view.state, ExportState::Verified, "{view:?}");
        assert_eq!(
            view.sha256_ciphertext.as_deref(),
            Some(manifest.sha256_ciphertext.as_str()),
            "Ever One's own hash is the runtime's"
        );
        // The customer's copy.
        let customer = ever_one_workspace_export::generate();
        let handed = a
            .handover_export(
                &created.export_id,
                &HandoverRequest {
                    age_recipient: customer.recipient.clone(),
                    recipient_kind: "customer".into(),
                    ttl_h: 72,
                },
                None,
            )
            .await
            .expect(":handover");
        let copy = ready(&handed.url).await;
        let no_cipher_hash = Manifest {
            sha256_ciphertext: String::new(),
            ..manifest.clone()
        };
        ever_one_workspace_export::verify(copy.as_slice(), &customer.identity, &no_cipher_hash)
            .expect("the copy opens with the customer's key");
        // A fresh instance: its runtime prepares a key, Ever One re-encrypts to it, the runtime
        // fetches, verifies and unpacks.
        let fresh_tree = Tree {
            dir: std::env::temp_dir().join(format!("export-rt-{run}-{}", ulid::Ulid::new())),
            marker: String::new(),
        };
        let fresh = Archive::with_roots(reqwest::Client::new(), fresh_tree.roots());
        let prepared = fresh.prepare("rst_1").expect("prepare");
        let restore = a
            .handover_export(
                &created.export_id,
                &HandoverRequest {
                    age_recipient: prepared.recipient.expect("recipient"),
                    recipient_kind: "restore".into(),
                    ttl_h: 1,
                },
                None,
            )
            .await
            .expect(":handover restore");
        assert!(!ready(&restore.url).await.is_empty());
        let restored = fresh
            .fetch(&RestoreWorkspaceArgs {
                restore_id: "rst_1".into(),
                phase: RestorePhase::Fetch,
                url: Some(restore.url.clone()),
                manifest: Some(done.manifest.clone()),
                overwrite: false,
            })
            .await
            .expect("restore_workspace fetch");
        assert_eq!(restored.file_count, Some(manifest.file_count));
        assert_eq!(
            restored.sha256_tar.as_deref(),
            Some(manifest.sha256_tar.as_str())
        );
        for rel in [
            "workspace/acme/api/README.md",
            "workspace/acme/api/blob.bin",
            "workspace/acme/api/src/main.rs",
            "work/task-1/notes.txt",
            "home-agent/.claude/settings.json",
        ] {
            assert_eq!(
                std::fs::read(fresh_tree.dir.join(rel)).expect(rel),
                std::fs::read(tree.dir.join(rel)).expect(rel),
                "{rel}"
            );
        }
        // What the export leaves out, and `memory`: the client memory repo's checkout, which a fresh
        // instance clones again.
        for rel in [
            "workspace/acme/api/node_modules",
            "home-agent/.cache",
            "memory",
        ] {
            assert!(!fresh_tree.dir.join(rel).exists(), "{rel}");
        }
        assert!(
            !fresh.holds_key("rst_1"),
            "the restore key went with the fetch"
        );
    }

    /// A13-4: with a legal hold nothing wipes; lifted, Ever One wipes an export past
    /// `retention_until` + 7 days on its own (no `:wipe` call) and every §8.5 check passes; a wipe
    /// whose verification finds a leftover reports `wipe.failed`, never a partial success.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(
        clippy::too_many_lines,
        reason = "hold, retention, a failed check, a caller's wipe"
    )]
    async fn ever_one_wipes_past_retention_on_its_own_unless_a_hold_is_set() {
        let Some(platform) = Platform::start_with(|p| {
            p["archive"]["retention_interval_s"] = json!(1);
            own_target(p);
        })
        .await
        else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let run = run_id();
        let tenant = format!("{run}-rt");
        a.put_tenant_quota(&tenant, &quota(4), None)
            .await
            .expect("tenant");
        let tree = Tree::new(&run);
        let mut archived = Vec::new();
        for n in 1..=2 {
            let instance = format!("{run}-rt{n}");
            let id = new_machine(&a, &tenant, &instance, "eu", "hetzner").await;
            let created = open(&a, &id, 7).await;
            let (m, b) = tree.pack(created.recipient.as_deref().expect("recipient"));
            upload(&created, &b).await;
            a.complete_export(
                &created.export_id,
                &ExportComplete {
                    manifest: contract(&m),
                },
                None,
            )
            .await
            .expect(":complete");
            assert_eq!(
                settled(&a, &created.export_id).await.state,
                ExportState::Verified
            );
            // The live machine blocks a wipe.
            refused(
                a.wipe_instance(&instance, &WipeRequest::default(), None)
                    .await,
                "machines_exist",
            );
            if n == 2 {
                // An export opened and never completed: its open upload goes with the wipe.
                let open_one = open(&a, &id, 7).await;
                let r = reqwest::Client::new()
                    .put(&open_one.upload.urls[0])
                    .body(vec![7u8; 2048])
                    .send()
                    .await
                    .expect("upload");
                assert!(r.status().is_success());
            }
            a.destroy_machine(&id, &archive(Some(&created.export_id), &[]), None)
                .await
                .expect(":destroy");
            until_state(&a, &id, MachineState::Deleted).await;
            archived.push((instance, id, created));
        }
        let (held, _, held_export) = &archived[0];
        let (free, free_id, free_export) = &archived[1];
        a.legal_hold(
            held,
            &LegalHoldRequest {
                legal_hold: true,
                reason: "e2e case".into(),
                case_ref: Some("case-1".into()),
            },
            None,
        )
        .await
        .expect("hold");
        refused(
            a.wipe_instance(held, &WipeRequest::default(), None).await,
            "legal_hold",
        );
        assert!(
            a.export(&held_export.export_id)
                .await
                .expect("GET")
                .legal_hold
        );
        // Known-bad control for the wipe's own verification: a leftover server with the free
        // machine's labels makes the check fail, and the wipe says so.
        let label = ever_one_provisioner_api::labels::label_value(
            free_id.split_once('_').map_or(free_id.as_str(), |(_, r)| r),
        );
        let http = reqwest::Client::new();
        let stray: serde_json::Value = http
            .post(format!("{}/servers", platform.hcloud.base_url))
            .bearer_auth("x")
            .json(&json!({ "name": format!("left-{run}"), "server_type": "cpx31", "image": "ubuntu-24.04", "location": "fsn1",
                "labels": { "one.ever.co/managed-by": "ever-one-provisioner", "one.ever.co/env": "dev",
                            "one.ever.co/role": "agent-instance", "one.ever.co/machine": label } }))
            .send()
            .await
            .expect("leftover")
            .json()
            .await
            .expect("json");
        // Spec 019: while a wipe runs a hold is refused (it would be lost); while an export is
        // verified or handed over, a wipe is refused (it would race the writes).
        sqlx::query(
            "INSERT INTO p_provisioner.wipe_reports (wipe_id, caller, tenant_id, instance_id, initiated_by, state, lease_until)
             VALUES ($1, $2, $3, $4, 'caller', 'running', now() + interval '1 hour')",
        )
        .bind(format!("wipe_{run}"))
        .bind(fixture::CALLER_A)
        .bind(&tenant)
        .bind(free.as_str())
        .execute(platform.app.inspect())
        .await
        .expect("a running wipe");
        refused(
            a.legal_hold(
                free,
                &LegalHoldRequest {
                    legal_hold: true,
                    reason: "late".into(),
                    case_ref: None,
                },
                None,
            )
            .await,
            "wipe_running",
        );
        sqlx::query("DELETE FROM p_provisioner.wipe_reports WHERE wipe_id = $1")
            .bind(format!("wipe_{run}"))
            .execute(platform.app.inspect())
            .await
            .expect("cleanup");
        sqlx::query("UPDATE p_provisioner.exports SET state = 'verifying' WHERE export_id = $1")
            .bind(&free_export.export_id)
            .execute(platform.app.inspect())
            .await
            .expect("busy");
        refused(
            a.wipe_instance(free, &WipeRequest::default(), None).await,
            "exports_busy",
        );
        sqlx::query("UPDATE p_provisioner.exports SET state = 'verified' WHERE export_id = $1")
            .bind(&free_export.export_id)
            .execute(platform.app.inspect())
            .await
            .expect("verified again");
        // Then force the clock: both exports are past retention_until + 7 days.
        sqlx::query(
            "UPDATE p_provisioner.exports SET retention_until = now() - interval '8 days'
              WHERE instance_id = ANY($1)",
        )
        .bind(vec![held.clone(), free.clone()])
        .execute(platform.app.inspect())
        .await
        .expect("force the clock");
        let failed = wait_event(&platform, free, "wipe.failed").await;
        let report: WipeReport =
            serde_json::from_value(failed.data["report"].clone()).expect("report");
        assert!(!report.passed);
        assert!(ever_one_plugin_provisioner::wipe::verify(&report), "signed");
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.check == "machines_absent" && !c.passed),
            "{report:?}"
        );
        assert_ne!(
            a.export(&free_export.export_id).await.expect("GET").state,
            ExportState::Wiped,
            "a failed wipe wipes nothing in the record"
        );
        // Staff remove the leftover; Ever One's next retention pass wipes the instance.
        let stray_id = stray["server"]["id"].as_u64().expect("id");
        let answer: serde_json::Value = http
            .delete(format!("{}/servers/{stray_id}", platform.hcloud.base_url))
            .bearer_auth("x")
            .send()
            .await
            .expect("delete leftover")
            .json()
            .await
            .unwrap_or_default();
        // The double applies an action when it is read.
        if let Some(action) = answer["action"]["id"].as_u64() {
            for _ in 0..10 {
                let _ = http
                    .get(format!("{}/actions/{action}", platform.hcloud.base_url))
                    .bearer_auth("x")
                    .send()
                    .await;
            }
        }
        let done = wait_event(&platform, free, "wipe.completed").await;
        assert_eq!(done.data["initiated_by"], "retention");
        let report: WipeReport =
            serde_json::from_value(done.data["report"].clone()).expect("report");
        assert!(report.passed && ever_one_plugin_provisioner::wipe::verify(&report));
        for check in [
            "machines_absent",
            "objects_absent",
            "keys_destroyed",
            "tailnet_device_absent",
        ] {
            assert!(
                report.checks.iter().any(|c| c.check == check && c.passed),
                "{check}: {report:?}"
            );
        }
        let mut tampered = report.clone();
        tampered.passed = false;
        assert!(
            !ever_one_plugin_provisioner::wipe::verify(&tampered),
            "the signature binds"
        );
        assert_eq!(
            a.export(&free_export.export_id).await.expect("GET").state,
            ExportState::Wiped
        );
        let key = a
            .export(&free_export.export_id)
            .await
            .expect("GET")
            .object_key
            .expect("key");
        let prefix = &key[..=key.rfind('/').expect("prefix")];
        assert!(
            platform.s3.versions(BUCKET, prefix).is_empty(),
            "no version left"
        );
        assert_eq!(platform.s3.open_uploads(), 0, "no open upload left");
        assert!(ever_one_plugin_provisioner::bao::memory_archive_identity(free).is_none());
        let keys = ever_one_plugin_provisioner::bao::memory_instance(free);
        assert!(!keys.volume_key && !keys.archive_key && !keys.role);
        // The held instance was never wiped, by anyone.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            !events_of(&platform, held)
                .await
                .iter()
                .any(|e| e.kind.starts_with("wipe.")),
            "nothing wipes under a legal hold"
        );
        assert_eq!(
            a.export(&held_export.export_id).await.expect("GET").state,
            ExportState::Verified
        );
        // Lifted: the next pass wipes it too.
        a.legal_hold(
            held,
            &LegalHoldRequest {
                legal_hold: false,
                reason: "case closed".into(),
                case_ref: None,
            },
            None,
        )
        .await
        .expect("lift");
        let done = wait_event(&platform, held, "wipe.completed").await;
        assert_eq!(done.data["initiated_by"], "retention");
    }

    /// A13-5 in prod: one approval can neither archive-destroy inside the retention window nor wipe
    /// before `retention_until`; two distinct ones can.
    #[tokio::test(flavor = "multi_thread")]
    async fn in_prod_a_single_approval_cannot_destroy_or_wipe_inside_the_window() {
        let Some(platform) = Platform::start_with(|p| {
            p["env"] = json!("prod");
            own_target(p);
        })
        .await
        else {
            return;
        };
        let a = platform.caller(fixture::CALLER_A, "dev");
        let run = run_id();
        let tenant = format!("{run}-prod");
        a.put_tenant_quota(&tenant, &quota(2), None)
            .await
            .expect("tenant");
        let instance = format!("{run}-pr1");
        let id = new_machine(&a, &tenant, &instance, "eu", "hetzner").await;
        let tree = Tree::new(&run);
        let created = open(&a, &id, 30).await;
        let (m, b) = tree.pack(created.recipient.as_deref().expect("recipient"));
        upload(&created, &b).await;
        a.complete_export(
            &created.export_id,
            &ExportComplete {
                manifest: contract(&m),
            },
            None,
        )
        .await
        .expect(":complete");
        assert_eq!(
            settled(&a, &created.export_id).await.state,
            ExportState::Verified
        );
        refused(
            a.destroy_machine(&id, &archive(Some(&created.export_id), &["apr-1"]), None)
                .await,
            "second_approval_required",
        );
        refused(
            a.destroy_machine(
                &id,
                &archive(Some(&created.export_id), &["apr-1", "apr-1"]),
                None,
            )
            .await,
            "second_approval_required",
        );
        a.destroy_machine(
            &id,
            &archive(Some(&created.export_id), &["apr-1", "apr-2"]),
            None,
        )
        .await
        .expect(":destroy with two approvals");
        until_state(&a, &id, MachineState::Deleted).await;
        refused(
            a.wipe_instance(
                &instance,
                &WipeRequest {
                    approval_refs: vec!["apr-3".into()],
                },
                None,
            )
            .await,
            "second_approval_required",
        );
        a.wipe_instance(
            &instance,
            &WipeRequest {
                approval_refs: vec!["apr-3".into(), "apr-4".into()],
            },
            None,
        )
        .await
        .expect(":wipe with two approvals");
        let done = wait_event(&platform, &instance, "wipe.completed").await;
        assert_eq!(done.data["initiated_by"], "caller");
    }
}
