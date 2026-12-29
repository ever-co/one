//! Isolated private-node process checks.
use super::{
    super::{Install, InstallAccess, Installer, Status, store},
    *,
};
use crate::{control::Control, testing::Memory};
use ever_one_app_gateway_api::{GatewayControls, GatewayHosts};
use ever_one_app_gateway_link::LinkApi;
use ever_one_crypto::{es256::Es256Signer, sigv4::sha256_hex};
use ever_one_programs::{Engine, Starter, harness::ProgramHarness};
use ever_one_secrets_api::SecretsBackends;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};

const HOME: &str = "apps.example.org";
const AUDIENCE: &str = "https://one.example.org";
const CLAIM: &str = "/.ever/claim";
const EXAMPLE: &str = "notes.example.org";

fn fixture() -> Config {
    let state = std::env::temp_dir().join(format!("gw-{}", ulid::Ulid::new()));
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    Config {
        workspace: WorkspaceId::new(),
        target: "tgt_node".into(),
        gateway: "gtw_install".into(),
        home_host: HOME.into(),
        owner: "cp_test".into(),
        program: state.join("gateway"),
        digest: format!("sha256:{}", "1".repeat(64)),
        caddy: state.join("caddy"),
        caddy_digest: format!("sha256:{}", "2".repeat(64)),
        audience: AUDIENCE.into(),
        link: state.join("link.sock"),
        app: Some(AppSocket {
            host: EXAMPLE.into(),
            route: "app_notes".into(),
            path: state.join("app.sock"),
        }),
        state,
    }
}

fn executable(path: &Path) -> String {
    format!("sha256:{}", sha256_hex(&fs::read(path).unwrap()))
}

fn bind(path: &Path) -> UnixListener {
    let listener = UnixListener::bind(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    listener
}

#[tokio::test]
async fn only_private_pinned_state_can_be_planned_or_resumed() {
    let mut c = fixture();
    let _link = bind(&c.link);
    let _app = bind(&c.app.as_ref().unwrap().path);
    for path in [&c.program, &c.caddy] {
        fs::write(path, b"never executed").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let (_, key) = Es256Signer::generate().unwrap();
    let wish = c.request().wish(key.public());
    assert!(disk::plan(&c, &wish).is_err());
    c.digest = executable(&c.program);
    c.caddy_digest = executable(&c.caddy);
    let wish = c.request().wish(key.public());
    assert!(!disk::plan(&c, &wish).unwrap());
    assert!(disk::prepare(&c, &wish, HostStep::Start).is_err());
    disk::prepare(&c, &wish, HostStep::Resources).unwrap();
    assert_eq!(disk::wanted(&c).unwrap(), wish);
    let other_pin = c
        .request()
        .wish(Es256Signer::generate().unwrap().1.public());
    assert!(disk::prepare(&c, &other_pin, HostStep::Resources).is_err());
    let prepared = disk::prepare(&c, &wish, HostStep::Start).unwrap().unwrap();
    assert!(disk::prepare(&c, &wish, HostStep::Start).is_err());
    drop(prepared);
    c.owner = "cp_different".into();
    assert!(disk::wanted(&c).is_err());
    c.owner = "cp_test".into();
    fs::set_permissions(&c.state, fs::Permissions::from_mode(0o750)).unwrap();
    assert!(disk::plan(&c, &wish).is_err());
}

struct Approved;
#[async_trait]
impl InstallAccess for Approved {
    async fn authorize(&self, request: &Request) -> Result<()> {
        if request.actor != "act_admin" {
            return Err(refused());
        }
        Ok(())
    }
}

struct Reply {
    status: u16,
    headers: String,
    body: String,
}

async fn request(path: &Path, host: &str, target: &str, fields: &str, body: &str) -> Reply {
    let method = if body.is_empty() { "GET" } else { "POST" };
    let line = format!(
        "{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n{fields}\r\n{body}",
        body.len()
    );
    let mut socket = UnixStream::connect(path).await.unwrap();
    socket.write_all(line.as_bytes()).await.unwrap();
    let mut text = String::new();
    timeout(Duration::from_secs(8), socket.read_to_string(&mut text))
        .await
        .unwrap()
        .unwrap();
    let (headers, body) = text.split_once("\r\n\r\n").unwrap();
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    Reply {
        status,
        headers: headers.into(),
        body: body.into(),
    }
}

async fn redeem(entry: &Path, token: &str) -> (String, Vec<String>) {
    let fields =
        format!("Origin: https://{HOME}\r\nContent-Type: application/x-www-form-urlencoded\r\n");
    let body = format!("invite={token}");
    let wrong =
        format!("Origin: https://{EXAMPLE}\r\nContent-Type: application/x-www-form-urlencoded\r\n");
    assert_eq!(request(entry, HOME, CLAIM, &wrong, &body).await.status, 403);
    assert_eq!(
        request(entry, EXAMPLE, CLAIM, &fields, &body).await.status,
        503
    );
    let other = format!("invite={}", "x".repeat(110));
    assert_eq!(
        request(entry, HOME, CLAIM, &fields, &other).await.status,
        400
    );
    let one = request(entry, HOME, CLAIM, &fields, &body);
    let two = request(entry, HOME, CLAIM, &fields, &body);
    let (a, b) = tokio::join!(one, two);
    let (ok, denied) = if a.status == 200 { (a, b) } else { (b, a) };
    assert_eq!(ok.status, 200);
    assert_ne!(denied.status, 200);
    assert!(!ok.body.contains(token));
    let data: Value = serde_json::from_str(&ok.body).unwrap();
    let codes: BTreeSet<_> = data["recovery"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert_eq!(codes.len(), 10);
    assert!(codes.iter().all(|s| s.len() == 43));
    let headers = ok.headers.to_ascii_lowercase();
    for expected in ["cache-control: no-store", "httponly", "secure"] {
        assert!(headers.contains(expected));
    }
    (cookie(&ok), codes.iter().map(|s| (*s).to_owned()).collect())
}

fn cookie(ok: &Reply) -> String {
    let cookie = ok
        .headers
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("set-cookie: "))
        .unwrap();
    cookie
        .split_once(": ")
        .unwrap()
        .1
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

async fn setup(
    harness: &ProgramHarness,
    node: &Arc<LocalNode>,
    request: &Request,
) -> (Installer, Engine) {
    let pool = harness.pool();
    let backend = Arc::new(Memory::default());
    let backends = SecretsBackends::new();
    backends.register(backend).unwrap();
    let hosts = GatewayHosts::new();
    hosts.register(node.clone()).unwrap();
    let installer = Installer::new(hosts, node.clone(), Arc::new(Approved), backends);
    let engine = Engine::builder(pool.clone()).build();
    engine
        .register(Install::new(Some(installer.clone())))
        .unwrap();
    installer
        .start(pool, &Starter::new(&engine), request.clone())
        .await
        .unwrap();
    engine.run_due(20).await.unwrap();
    let status = installer.status(pool, request).await.unwrap();
    assert!(
        matches!(&status,Status::Waiting(w) if matches!(w.cause.as_str(),"policy_not_confirmed"|"administrator_claim_required")),
        "{status:?}"
    );
    (installer, engine)
}

async fn claim(
    installer: &Installer,
    node: &LocalNode,
    starter: &Starter,
    pool: &sqlx::PgPool,
    action: &Request,
    entry: &Path,
    binding: &store::Binding,
) -> (NodeReceipt, String, Vec<String>) {
    let c = &node.config;
    let wish = &binding.wish;
    let form = request(entry, HOME, CLAIM, "", "").await;
    assert_eq!(form.status, 200);
    assert!(form.body.contains(wish.policy_key["kid"].as_str().unwrap()));
    assert!(
        form.headers
            .to_ascii_lowercase()
            .contains("content-security-policy: default-src 'none'")
    );
    let before = node.observe(wish, &c.owner).await.unwrap().unwrap();
    assert!(before.claim == ClaimState::Unclaimed);
    let now = starter.now().unix_timestamp();
    assert!(
        node.arm_first(wish, &c.owner, [9; 32], now - 1)
            .await
            .is_err()
    );
    assert!(
        node.arm_first(wish, &c.owner, [9; 32], now + 4000)
            .await
            .is_err()
    );
    let link = installer.issue_claim(pool, starter, action).await.unwrap();
    assert!(installer.issue_claim(pool, starter, action).await.is_err());
    let ClaimState::Offered { hash, expires_at } =
        node.observe(wish, &c.owner).await.unwrap().unwrap().claim
    else {
        panic!("offer missing")
    };
    node.arm_first(wish, &c.owner, hash, expires_at)
        .await
        .unwrap();
    assert!(
        node.arm_first(wish, &c.owner, [9; 32], expires_at)
            .await
            .is_err()
    );
    let fragment = link.expose().split_once('#').unwrap().1;
    let (cookie, codes) = redeem(entry, fragment).await;
    let admin = format!("Cookie: {cookie}\r\n");
    let policy = "/.ever/admin/v1/policy";
    assert_eq!(request(entry, HOME, policy, &admin, "").await.status, 200);
    assert!(
        node.arm_first(wish, &c.owner, hash, expires_at)
            .await
            .is_err()
    );
    (before, admin, codes)
}

const RECOVER: &str = "/.ever/recover";
const NOTICES: &str = "/.ever/admin/v1/recovery";

fn origin() -> String {
    format!("Origin: https://{HOME}\r\nContent-Type: application/x-www-form-urlencoded\r\n")
}

async fn recover(node: &LocalNode, entry: &Path, admin: &str, codes: &[String]) -> String {
    // The local supervisor can find the socket but its actual kernel uid
    // must not be able to issue the owner instruction.
    let mut client = UnixStream::connect(node.recovery_socket().await.unwrap())
        .await
        .unwrap();
    let command = json!({"gateway":node.config.gateway,"workspace":format!("wks_{}",node.config.workspace),
        "home":HOME,"hash":vec![7u8;32]});
    let _ = client.write_all(format!("{command}\n").as_bytes()).await;
    let mut response = Vec::new();
    let _ = timeout(Duration::from_secs(3), client.read_to_end(&mut response))
        .await
        .unwrap();
    assert!(response.is_empty());
    assert_eq!(request(entry, HOME, NOTICES, admin, "").await.status, 200);
    assert_eq!(request(entry, HOME, NOTICES, "", "").await.status, 401);
    let form = request(entry, HOME, RECOVER, admin, "").await;
    assert_eq!(form.status, 200);
    assert!(form.body.contains("name=\"token\""));
    let head = origin();
    let body = format!("code={}", codes[0]);
    let wrong = head.replace(HOME, EXAMPLE);
    assert_eq!(
        request(entry, HOME, RECOVER, &wrong, &body).await.status,
        403
    );
    assert_eq!(
        request(entry, HOME, RECOVER, &format!("{admin}{head}"), &body)
            .await
            .status,
        403
    );
    assert_ne!(
        request(entry, EXAMPLE, RECOVER, &head, &body).await.status,
        200
    );
    let bad = request(entry, HOME, RECOVER, &head, "code=wrong").await;
    assert_eq!(bad.status, 400);
    assert!(bad.body.contains("sign_in_failed"));
    let one = request(entry, HOME, RECOVER, &head, &body);
    let two = request(entry, HOME, RECOVER, &head, &body);
    let (a, b) = tokio::join!(one, two);
    let (ok, rejected) = if a.status == 200 { (a, b) } else { (b, a) };
    assert_eq!(ok.status, 200);
    assert_eq!(rejected.status, 400);
    assert!(rejected.body.contains("sign_in_failed"));
    assert!(
        codes
            .iter()
            .all(|secret| !ok.body.contains(secret) && !rejected.body.contains(secret))
    );
    assert_eq!(request(entry, HOME, NOTICES, admin, "").await.status, 401);
    let fresh = format!("Cookie: {}\r\n", cookie(&ok));
    let notices = request(entry, HOME, NOTICES, &fresh, "").await;
    assert_eq!(notices.status, 200);
    assert_eq!(notices.body.matches("admin.recover.code").count(), 1);
    assert!(codes.iter().all(|secret| !notices.body.contains(secret)));
    fresh
}

async fn recovered_after_restart(entry: &Path, admin: &str, codes: &[String]) {
    let head = origin();
    let ask = |index: usize| format!("code={}", codes[index]);
    let spent = request(entry, HOME, RECOVER, &head, &ask(0)).await;
    assert_eq!(spent.status, 400);
    assert!(spent.body.contains("sign_in_failed"));
    let browser = format!("{admin}Accept: text/html\r\nSec-Fetch-Site: same-origin\r\n");
    let form = request(entry, HOME, RECOVER, &browser, "").await;
    assert_eq!(form.status, 200);
    let token = form
        .body
        .split_once("name=\"token\" value=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0;
    let body = format!("{}&token={token}", ask(1));
    let second = request(entry, HOME, RECOVER, &format!("{browser}{head}"), &body).await;
    assert_eq!(second.status, 200);
    assert!(second.body.contains("Review recovery activity"));
    assert!(!second.body.contains(token));
    assert_eq!(request(entry, HOME, NOTICES, admin, "").await.status, 401);
    let fresh = format!("Cookie: {}\r\n", cookie(&second));
    let notice = request(entry, HOME, NOTICES, &fresh, "").await;
    assert_eq!(notice.status, 200);
    assert_eq!(notice.body.matches("admin.recover.code").count(), 2);
    let page = request(
        entry,
        HOME,
        NOTICES,
        &format!("{fresh}Accept: text/html\r\n"),
        "",
    )
    .await;
    assert_eq!(page.status, 200);
    assert_eq!(
        page.body
            .matches("Administrator signed in with a recovery code")
            .count(),
        2
    );
    assert!(codes.iter().all(|secret| !page.body.contains(secret)));
    assert_eq!(
        request(entry, HOME, RECOVER, &head, &ask(2)).await.status,
        429
    );
}

async fn private_probe(
    pool: &sqlx::PgPool,
    installer: &Installer,
    hub: &ever_one_app_gateway_link::probe::ProbeHub,
    binding: &store::Binding,
    upstream: UnixListener,
) {
    use ever_one_app_gateway_api::{
        Access, AppRef, AppRoute, AppSignIn, AppUpstream, ProbeCall, ProbeMethod,
    };
    use ever_one_app_gateway_link::probe::ApprovedStage;
    let wish = &binding.wish;
    let backend = crate::keys::backend(&installer.backends).unwrap();
    let key = installer
        .keys
        .ready(
            &mut pool.acquire().await.unwrap(),
            backend.as_ref(),
            wish.workspace,
        )
        .await
        .unwrap()
        .unwrap();
    let route = AppRoute {
        app: AppRef {
            workspace: wish.workspace,
            app: "app_notes".into(),
            environment: "production".into(),
        },
        target: wish.target.clone(),
        resource: Some("res_notes".into()),
        host: EXAMPLE.into(),
        upstream: AppUpstream::Port(8080),
        access: Access::default(),
        rights: vec![],
        sign_in: AppSignIn::default(),
        closed_paths: vec!["/internal".into()],
        check_paths: vec!["/health.json".into()],
    };
    let version = format!("sha256:{}", "c".repeat(64));
    let probe = hub
        .bind(
            ApprovedStage {
                wish,
                owner: &binding.owner,
                route: &route,
                version: &version,
            },
            key.signer,
        )
        .unwrap();
    let mut call = ProbeCall {
        app: route.app.clone(),
        version,
        method: ProbeMethod::Get,
        signed_in: false,
        path: "/health.json".into(),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let router = axum::Router::new().route(
        "/health.json",
        axum::routing::get(move |headers: axum::http::HeaderMap| async move {
            let valid = headers.contains_key("x-ever-identity")
                && !headers.contains_key("x-ever-route")
                && !headers.contains_key("authorization")
                && !headers.contains_key("cookie");
            tx.send(valid).await.unwrap();
            "private check passed"
        }),
    );
    let app = tokio::spawn(async move { axum::serve(upstream, router).await.unwrap() });
    assert!(matches!(probe.call(&call).await.unwrap().status, 401 | 403));
    assert!(rx.try_recv().is_err());
    call.signed_in = true;
    assert_eq!(probe.call(&call).await.unwrap().status, 200);
    assert_eq!(rx.recv().await, Some(true));
    app.abort();
}

/// Browser → local administrator API → separate signed changes → normal
/// signed policy. No synthetic browser session or direct store writes.
async fn local_removal(
    pool: &sqlx::PgPool,
    installer: &Installer,
    config: &Config,
    entry: &Path,
    admin: &str,
) -> u64 {
    let response = request(entry, HOME, "/.ever/admin/v1/access", admin, "").await;
    assert_eq!(response.status, 200);
    let token = response
        .headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("x-ever-form-token"))
        .map(|(_, value)| value.trim())
        .unwrap();
    let fields = format!(
        "{admin}Origin: https://{HOME}\r\nContent-Type: application/json\r\nX-Ever-Form-Token: {token}\r\n"
    );
    let removed = request(
        entry,
        HOME,
        "/.ever/admin/v1/people/remove",
        &fields,
        r#"{"person":"per_absent"}"#,
    )
    .await;
    assert_eq!(removed.status, 200);
    let (change, activity): (Value, Value) = timeout(Duration::from_secs(10), async {
        loop {
            let saved = sqlx::query_as(
                "SELECT c.entry, g.report->'changes' FROM p_app_gateway.local_changes c
                 JOIN p_app_gateway.gateways g ON g.id=c.gateway_id
                 WHERE c.gateway_id=$1 AND c.number=1 AND g.report->'changes'->0->>'id'=c.change_id",
            )
            .bind(&config.gateway)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(record) = saved {
                break record;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("a signed local change");
    assert_eq!(
        activity,
        json!([{"number":1,"id":change["change"]["id"],"action":"person.remove"}])
    );
    assert_eq!(
        change["effect"],
        json!({"action":"remove","person":"per_absent"})
    );
    let backend = crate::keys::backend(&installer.backends).unwrap();
    let ready = installer
        .keys
        .ready(
            &mut pool.acquire().await.unwrap(),
            backend.as_ref(),
            config.workspace,
        )
        .await
        .unwrap()
        .unwrap();
    let signing = crate::keys::Signing::new(backend.as_ref(), Some(ready));
    let mut tx = pool.begin().await.unwrap();
    let issued = crate::publish::sign_next(
        &mut tx,
        &signing,
        &config.gateway,
        &config.owner,
        time::OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let bytes: Vec<u8> = issued
        .parts
        .iter()
        .flat_map(|part| part.bytes.iter().copied())
        .collect();
    let doc: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(doc["localSeen"], change["change"]);
    assert_eq!(doc["people"][0]["id"], "per_absent");
    assert_eq!(doc["people"][0]["status"], "removed");
    check_removal(entry, admin, issued.version).await;
    issued.version
}

async fn check_removal(entry: &Path, admin: &str, version: u64) {
    let policy = "/.ever/admin/v1/policy";
    timeout(Duration::from_secs(10), async {
        loop {
            let response = request(entry, HOME, policy, admin, "").await;
            assert_eq!(response.status, 200);
            let data: Value = serde_json::from_str(&response.body).unwrap();
            if data["version"] == version {
                assert_eq!(data["changesUnknown"], false);
                assert_eq!(
                    data["changes"][0]["change"]["takes"]["person"],
                    "per_absent"
                );
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the issued policy reached the real gateway");
}

/// Run explicitly with administrator-pinned development binaries and a
/// disposable PostgreSQL fixture. No HTTP listener is exposed on TCP.
#[tokio::test]
#[ignore = "requires unprivileged Linux, EVER_TEST_GATEWAY, EVER_TEST_CADDY and isolated PostgreSQL"]
async fn first_claim_and_restart_through_actual_gateway_and_private_caddy() {
    let mut c = fixture();
    c.program = std::env::var("EVER_TEST_GATEWAY").unwrap().into();
    c.caddy = std::env::var("EVER_TEST_CADDY").unwrap().into();
    c.digest = executable(&c.program);
    c.caddy_digest = executable(&c.caddy);
    let harness = ProgramHarness::new().await.unwrap().unwrap();
    let pool = harness.pool();
    crate::testing::tables(&mut pool.acquire().await.unwrap()).await;
    c.owner = crate::owner::of(&mut pool.acquire().await.unwrap())
        .await
        .unwrap();
    let listener = bind(&c.link);
    let upstream = bind(&c.app.as_ref().unwrap().path);
    // The test host's virtual clock can jump backwards by a few seconds
    // under load. Exercise a five-second-old order within its real one-minute
    // lifetime. The gateway still rejects every order dated in its future.
    let hub = ever_one_app_gateway_link::probe::ProbeHub::with_clock(Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .saturating_sub(5)
    }));
    let controls = GatewayControls::new();
    controls
        .install(Arc::new(Control::new(pool.clone(), Arc::default())))
        .unwrap();
    let api = LinkApi::new(controls, AUDIENCE)
        .unwrap()
        .with_probes(hub.clone())
        .with_hold(Duration::from_millis(100));
    let router = axum::Router::new().nest("/v1/app-gateway/link", api.router());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let node = LocalNode::new(c.clone()).unwrap();
    let mut action = c.request();
    action.actor = "act_admin".into();
    let (installer, engine) = setup(&harness, &node, &action).await;
    let starter = Starter::new(&engine);
    let entry = node.entry().await.unwrap();
    let locked = request(&entry, EXAMPLE, "/", "", "").await;
    assert_eq!(locked.status, 503);
    assert!(locked.body.contains("app_not_ready"));
    let refused = request(&entry, "other.example.org", "/", "", "").await;
    assert_eq!(refused.status, 421);
    assert!(
        node.reset_first_admin(c.workspace, &c.gateway, [8; 32])
            .await
            .is_err()
    );
    let binding = timeout(Duration::from_secs(95), async {
        loop {
            let binding = store::binding(pool, &action).await.unwrap().unwrap();
            if binding.confirmed {
                break binding;
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("actual signed policy report");
    let wish = &binding.wish;
    let (before, admin, codes) =
        claim(&installer, &node, &starter, pool, &action, &entry, &binding).await;
    let admin = recover(&node, &entry, &admin, &codes).await;
    private_probe(pool, &installer, &hub, &binding, upstream).await;
    let policy = "/.ever/admin/v1/policy";
    timeout(Duration::from_secs(40), async {
        loop {
            engine.run_due(20).await.unwrap();
            if installer.status(pool, &action).await.unwrap() == Status::Ready {
                break;
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("final installer checks");
    let version = local_removal(pool, &installer, &c, &entry, &admin).await;
    node.shutdown().await;
    let restarted = LocalNode::new(c.clone()).unwrap();
    assert!(restarted.resume().await.unwrap().private_network);
    let after = restarted.observe(wish, &c.owner).await.unwrap().unwrap();
    assert!(after.claim == ClaimState::Claimed);
    assert_ne!(after.generation, before.generation);
    assert_eq!(after.control, before.control);
    let fresh = restarted.entry().await.unwrap();
    assert_ne!(request(&fresh, HOME, CLAIM, "", "").await.status, 200);
    assert_eq!(request(&fresh, HOME, policy, &admin, "").await.status, 200);
    check_removal(&fresh, &admin, version).await;
    recovered_after_restart(&fresh, &admin, &codes).await;
    assert!(
        restarted
            .arm_first(wish, &c.owner, [9; 32], starter.now().unix_timestamp() + 60)
            .await
            .is_err()
    );
    restarted.shutdown().await;
    server.abort();
}
