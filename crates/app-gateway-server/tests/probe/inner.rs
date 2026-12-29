//! No external server or DNS. The gateway asks One on a loopback port and
//! checks the staged app on the private socket used by a node's inner proxy.

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Redirect, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ever_one_app_gateway_api::{GatewayControls, ProbeMethod, fake::FakeGateway};
use ever_one_app_gateway_core::{Answered, StoreOp};
use ever_one_app_gateway_link::{LinkApi, probe::ProbeHub};
use ever_one_app_gateway_server::{
    link::{Link, LinkSettings, LinkTo},
    serve::{Apps, Limits, Listen, Serve},
};
use ever_one_crypto::es256::Es256PublicKey;
use serde_json::{Value, json};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{Db, Reach, Release};

const AUDIENCE: &str = "https://one.example.com";
const PRIVATE: &str = "private response text";
// One deterministic timestamp on both sides. The replay tests separately
// exercise future, current and expired claims using the same verifier.
const NOW: u64 = 1_797_667_200;

both!(checks_stay_inside_the_gateway);

async fn checks_stay_inside_the_gateway(db: Db) {
    tokio::time::timeout(Duration::from_secs(25), exchange(&db))
        .await
        .expect("live link answered");
    db.done().await;
}

async fn exchange(db: &Db) {
    let release = Release::new();
    let socket = std::env::temp_dir().join(format!("eo-probe-{}.sock", ulid::Ulid::new()));
    let inner = UnixListener::bind(&socket).expect("private socket");
    let (observed, requests) = mpsc::channel(10);
    let service = Router::new().fallback(move |method: Method, path: Uri, fields: HeaderMap| {
        let observed = observed.clone();
        async move {
            observed
                .send((method.clone(), path.clone(), fields))
                .await
                .expect("test request");
            answer(&method, &path)
        }
    });
    let backend = tokio::spawn(async move { axum::serve(inner, service).await });

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("local control plane");
    let shell = release.shell(db.store.clone(), Reach::Node);
    let address = "127.0.0.1:0".parse().expect("local front");
    let serve = Serve {
        shell: shell.clone(),
        limits: Limits::default(),
        clock: Arc::new(|| NOW * 1_000),
        apps: Apps::Inner(socket.clone()),
        copies: None,
    };
    let running = serve
        .start_serving(Listen::Port(address), None)
        .await
        .expect("gateway online");
    let settings = LinkSettings {
        to: LinkTo::Port(listener.local_addr().expect("loopback")),
        audience: AUDIENCE.into(),
        digest: Some(release.wish.digest.clone()),
        report_every: Duration::from_secs(60),
    };
    let link = Link::new(
        shell,
        release.wish.gateway.clone(),
        settings,
        Arc::new(|| NOW * 1_000),
    )
    .await
    .expect("gateway link");
    let controls = GatewayControls::new();
    let fake = FakeGateway::new();
    fake.install_control(&controls).expect("control slot");
    let Value::Object(jwk) = link.key().jwk() else {
        panic!("missing public control key");
    };
    fake.give_control_key(&release.wish.gateway, &link.key().id, jwk);
    let hub = ProbeHub::with_clock(Arc::new(|| NOW));
    let api = LinkApi::new(controls, AUDIENCE)
        .expect("origin")
        .with_clock(Arc::new(|| NOW))
        .with_probes(hub.clone());
    let router = Router::new().nest("/v1/app-gateway/link", api.router());
    let one = tokio::spawn(async move { axum::serve(listener, router).await });
    let stop = CancellationToken::new();
    let connected = tokio::spawn(link.with_probes(&running).run(stop.clone()));

    check_results(db, &release, &hub, &fake, requests).await;
    stop.cancel();
    connected.await.expect("link stopped");
    running.drain().await;
    one.abort();
    backend.abort();
    let _ = std::fs::remove_file(socket);
}

async fn check_results(
    db: &Db,
    release: &Release,
    hub: &ProbeHub,
    fake: &FakeGateway,
    mut requests: mpsc::Receiver<(Method, Uri, HeaderMap)>,
) {
    let probe = hub
        .bind(release.approval(), Arc::clone(&release.signer))
        .expect("stage");
    let mut call = release.call();
    let success = probe.call(&call).await.expect("healthy");
    assert_eq!(success.status, 200);
    assert_eq!(success.body_sha256, body_hash(PRIVATE.as_bytes()));
    let (method, path, headers) = requests.recv().await.expect("first request");
    assert_eq!(method, Method::GET);
    assert_eq!(path, "/health.json");
    verify_identity(release, db, &headers).await;

    call.signed_in = false;
    let denied = probe.call(&call).await.expect("anonymous answer");
    assert!(matches!(denied.status, 401 | 403));
    assert!(requests.try_recv().is_err());
    call.signed_in = true;
    call.method = ProbeMethod::Head;
    let head = probe.call(&call).await.expect("HEAD");
    assert_eq!(head.status, 200);
    assert_eq!(head.body_sha256, body_hash(b""));
    assert_eq!(
        requests.recv().await.expect("second request").0,
        Method::HEAD
    );

    call.path = "/check".into();
    assert!(probe.call(&call).await.is_err(), "redirect was followed");
    call.method = ProbeMethod::Get;
    assert!(
        probe.call(&call).await.is_err(),
        "oversized body was accepted"
    );
    assert_eq!(requests.len(), 2);
    let reports = fake.link_reports();
    assert_eq!(
        reports
            .iter()
            .filter(|(_, _, r)| r.get("probe").is_some())
            .count(),
        5
    );
    for (_, _, report) in reports {
        for secret in [
            PRIVATE,
            "svc_probe",
            "/health.json",
            "/check",
            "x-ever-identity",
            "set-cookie",
        ] {
            assert!(!report.to_string().contains(secret));
        }
    }
    assert_eq!(db.count("gtw_once").await, 5);
    assert_eq!(
        db.count("gtw_audit WHERE action = 'test.call.failed'")
            .await,
        2
    );
    assert_eq!(
        db.count("gtw_audit WHERE action = 'test.call.completed'")
            .await,
        3
    );
}

fn answer(method: &Method, path: &Uri) -> Response {
    if path == "/health.json" {
        return (StatusCode::OK, [("set-cookie", "private=value")], PRIVATE).into_response();
    }
    if method == Method::HEAD {
        return Redirect::temporary("/health.json").into_response();
    }
    vec![b'x'; 1024 * 1024 + 1].into_response()
}

fn body_hash(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut value = String::new();
    for b in ring::digest::digest(&ring::digest::SHA256, bytes).as_ref() {
        write!(value, "{b:02x}").expect("digest");
    }
    value
}

async fn verify_identity(release: &Release, db: &Db, headers: &HeaderMap) {
    assert_eq!(headers["x-ever-route"], "app_notes");
    assert_eq!(headers["host"], "notes.example.com");
    for name in [
        "authorization",
        "cookie",
        "ever-link",
        "x-ever-user",
        "x-ever-email",
    ] {
        assert!(!headers.contains_key(name));
    }
    let identity = headers["x-ever-identity"].to_str().expect("ASCII");
    let (input, sig) = identity.rsplit_once('.').expect("signature");
    let (header, payload) = input.split_once('.').expect("payload");
    let decode = |encoded: &str| {
        let bytes = URL_SAFE_NO_PAD.decode(encoded).expect("base64");
        serde_json::from_slice::<Value>(&bytes).expect("claims")
    };
    let header = decode(header);
    let claims = decode(payload);
    assert_eq!(claims["kind"], "service");
    assert_eq!(claims["sub"], "svc_probe");
    assert_eq!(claims["roles"], json!(["user"]));
    assert_eq!(claims["release"], release.version);
    assert_eq!(claims["aud"], "app:app_notes:production");
    for field in ["sid", "email", "email_verified", "name", "picture"] {
        assert!(claims.get(field).is_none());
    }
    let Answered::Keys(table) = db.store.step(&StoreOp::KeysGet, &[]).await else {
        panic!("keys");
    };
    let public = table
        .keys
        .iter()
        .find(|k| header["kid"] == k.id)
        .expect("gateway signing key");
    let jwk = json!({"kty":"EC","crv":"P-256","x":public.x,"y":public.y});
    let key = Es256PublicKey::from_jwk(&jwk).expect("JWK");
    assert!(key.verifies(
        input.as_bytes(),
        &URL_SAFE_NO_PAD.decode(sig).expect("signature")
    ));
}
