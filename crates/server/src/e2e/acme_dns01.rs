//! Spec 027 / H06 decision 8 (A-H06-2, its DNS-01 half; scenario 4): One issues a bound wildcard's
//! certificate by DNS-01 through the zone the team connected, against a local ACME directory. The
//! fake directory here validates the challenge as a CA would: it looks the `TXT
//! _acme-challenge.<apex>` up (through `dns-fake`, where One wrote it) and compares it with the key
//! authorization of the account that asked. The certificate is kept (key sealed), the wildcard is
//! served with it, and the challenge record goes. `e2e::link::edge_installation` issues the
//! installation's wildcard against the same directory.

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_one_dns_api::{RecordType, Resolver};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Client, app_with, unique};

/// Tests that run `domains.certificates-issue` take turns: a run drops the installation's orders
/// its own app's settings do not want, and every test app shares the orders.
pub(super) static ISSUING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A one-order ACME directory (RFC 8555, the parts One uses).
pub(super) struct Ca {
    base: String,
    nonce: u64,
    thumbprint: String,
    identifier: String,
    token: String,
    /// Whether it saw the challenge answered.
    pub(super) valid: bool,
    chain: Option<String>,
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    issuer_pem: String,
}

pub(super) type Shared = Arc<Mutex<Ca>>;

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The JWS a client posts: its protected header and payload (empty for POST-as-GET).
fn jws(body: &[u8]) -> (Value, Value) {
    let outer: Value = serde_json::from_slice(body).unwrap();
    let open = |field: &str| {
        URL_SAFE_NO_PAD
            .decode(outer[field].as_str().unwrap())
            .unwrap()
    };
    let protected: Value = serde_json::from_slice(&open("protected")).unwrap();
    let payload = open("payload");
    let payload = if payload.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&payload).unwrap()
    };
    (protected, payload)
}

fn reply(ca: &mut Ca, status: StatusCode, location: Option<String>, body: Value) -> Response {
    ca.nonce += 1;
    let mut headers = HeaderMap::new();
    headers.insert(
        "replay-nonce",
        HeaderValue::from_str(&format!("n{}", ca.nonce)).unwrap(),
    );
    if let Some(l) = location {
        headers.insert("location", HeaderValue::from_str(&l).unwrap());
    }
    (status, headers, axum::Json(body)).into_response()
}

fn order(ca: &Ca) -> Value {
    let status = match (&ca.chain, ca.valid) {
        (Some(_), _) => "valid",
        (None, true) => "ready",
        (None, false) => "pending",
    };
    json!({
        "status": status,
        "identifiers": [{ "type": "dns", "value": format!("*.{}", ca.identifier) }],
        "authorizations": [format!("{}/authz", ca.base)],
        "finalize": format!("{}/finalize", ca.base),
        "certificate": ca.chain.as_ref().map(|_| format!("{}/cert", ca.base)),
    })
}

fn challenge(ca: &Ca) -> Value {
    json!({
        "type": "dns-01", "url": format!("{}/chal", ca.base), "token": ca.token,
        "status": if ca.valid { "valid" } else { "pending" },
    })
}

async fn directory(State(ca): State<Shared>) -> Response {
    let base = ca.lock().unwrap().base.clone();
    axum::Json(json!({
        "newNonce": format!("{base}/nonce"),
        "newAccount": format!("{base}/account"),
        "newOrder": format!("{base}/order"),
    }))
    .into_response()
}

async fn nonce(State(ca): State<Shared>) -> Response {
    let mut ca = ca.lock().unwrap();
    reply(&mut ca, StatusCode::OK, None, json!({}))
}

async fn acme(State(ca): State<Shared>, Path(what): Path<String>, body: Bytes) -> Response {
    let (protected, payload) = jws(&body);
    // As a CA: a challenge is checked against what DNS answers now.
    let found = if what == "chal" {
        let name = format!("_acme-challenge.{}", ca.lock().unwrap().identifier);
        txt(&name).await
    } else {
        Vec::new()
    };
    let mut ca = ca.lock().unwrap();
    let base = ca.base.clone();
    match what.as_str() {
        "account" => {
            let jwk = &protected["jwk"];
            let canonical = format!(
                r#"{{"crv":"{}","kty":"{}","x":"{}","y":"{}"}}"#,
                jwk["crv"].as_str().unwrap(),
                jwk["kty"].as_str().unwrap(),
                jwk["x"].as_str().unwrap(),
                jwk["y"].as_str().unwrap()
            );
            ca.thumbprint = b64(&Sha256::digest(canonical.as_bytes()));
            reply(
                &mut ca,
                StatusCode::CREATED,
                Some(format!("{base}/acct")),
                json!({ "status": "valid" }),
            )
        }
        "order" => {
            let value = payload["identifiers"][0]["value"].as_str().unwrap();
            ca.identifier = value.strip_prefix("*.").unwrap().to_owned();
            let body = order(&ca);
            reply(
                &mut ca,
                StatusCode::CREATED,
                Some(format!("{base}/o")),
                body,
            )
        }
        "o" => {
            let body = order(&ca);
            reply(&mut ca, StatusCode::OK, None, body)
        }
        "authz" => {
            let body = json!({
                "identifier": { "type": "dns", "value": ca.identifier },
                "status": if ca.valid { "valid" } else { "pending" },
                "challenges": [challenge(&ca)],
                "wildcard": true,
            });
            reply(&mut ca, StatusCode::OK, None, body)
        }
        "chal" => {
            // The record must hold this account's key authorization digest.
            let wanted = b64(&Sha256::digest(
                format!("{}.{}", ca.token, ca.thumbprint).as_bytes(),
            ));
            ca.valid = found.contains(&wanted);
            let body = challenge(&ca);
            reply(&mut ca, StatusCode::OK, None, body)
        }
        "finalize" => {
            let der = URL_SAFE_NO_PAD
                .decode(payload["csr"].as_str().unwrap())
                .unwrap();
            let csr = rcgen::CertificateSigningRequestParams::from_der(&der.into()).unwrap();
            let leaf = csr.signed_by(&ca.issuer).unwrap();
            ca.chain = Some(format!("{}{}", leaf.pem(), ca.issuer_pem));
            let body = order(&ca);
            reply(&mut ca, StatusCode::OK, None, body)
        }
        "cert" => {
            ca.nonce += 1;
            let chain = ca.chain.clone().unwrap_or_default();
            (
                StatusCode::OK,
                [
                    (
                        "content-type",
                        "application/pem-certificate-chain".to_owned(),
                    ),
                    ("replay-nonce", format!("n{}", ca.nonce)),
                ],
                chain,
            )
                .into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The TXT values at `name` in the fake zone (where One's sync wrote them).
pub(super) async fn txt(name: &str) -> Vec<String> {
    ever_one_plugin_dns_fake::Fake::shared()
        .lookup(name, RecordType::Txt)
        .await
        .unwrap_or_default()
}

/// Starts the directory on a free loopback port; its URL.
pub(super) async fn start() -> (String, Shared) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Fake ACME CA");
    let issuer_pem = params.self_signed(&key).unwrap().pem();
    let ca = Arc::new(Mutex::new(Ca {
        base: base.clone(),
        nonce: 0,
        thumbprint: String::new(),
        identifier: String::new(),
        token: ulid::Ulid::new().to_string(),
        valid: false,
        chain: None,
        issuer: rcgen::Issuer::new(params, key),
        issuer_pem,
    }));
    let router = axum::Router::new()
        .route("/dir", get(directory))
        .route("/nonce", get(nonce).head(nonce))
        .route("/{what}", post(acme))
        .with_state(ca.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("{base}/dir"), ca)
}

async fn act(client: &mut Client, action: &str, input: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/actions/{action}"),
            Some(json!({ "input": input })),
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bound_wildcard_gets_its_certificate_by_dns01() {
    let (directory, ca) = start().await;
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "domains": { "acme_directory": directory } }),
    )
    .await
    else {
        return;
    };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();
    let zone = format!("z{tag}.example.com");
    let wildcard = format!("*.m.{zone}");
    let mut alice = app.sign_in(&unique("acme-dns01")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Acme {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("m-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app", "name": "web",
                "spec": {
                    "image": "ghcr.io/acme/m:1.0",
                    "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
                    "routes": [{ "name": "web", "process": "web", "port": "http" }]
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let resource = web["id"].as_str().unwrap().to_owned();

    // The team connects its zone, adds the wildcard (verified, as a passing check leaves it) and
    // binds it: it waits for a certificate.
    let (status, connected) = act(
        &mut alice,
        "domains.dns-connect",
        json!({ "provider": "fake", "zone": zone, "token": format!("dns-token-{tag}") }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{connected}");
    let connection = connected["id"].as_str().unwrap().to_owned();
    let (status, added) = alice
        .call(
            Method::POST,
            "/v1/domains",
            Some(json!({ "name": wildcard })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    sqlx::query(
        "UPDATE p_domains.domains SET status = 'verified', verified_at = now() WHERE name = $1",
    )
    .bind(&wildcard)
    .execute(pool)
    .await
    .unwrap();
    let (status, bound) = act(
        &mut alice,
        "domains.bind",
        json!({ "name": wildcard, "resource": resource,
                "environment": web["environment_id"], "route": "web" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bound}");

    // The order moves on, a step per run (a worker may run some of them too): the challenge is
    // written through the connection, seen, answered, and the certificate kept.
    let turn = ISSUING.lock().await;
    let issue = app.jobs.handler("domains.certificates-issue").unwrap();
    let kept = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT chain_pem FROM p_domains.certificates WHERE host = $1 AND source = 'one-dns01'",
        )
        .bind(&wildcard)
        .fetch_optional(pool)
        .await
        .unwrap()
    };
    // The first run opens the order; the route says One is obtaining the certificate.
    issue.run(json!({})).await;
    let (status, routes) = act(
        &mut alice,
        "domains.routes",
        json!({ "resource": resource }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{routes}");
    let reason = routes[0]["refused"][0]["reason"]
        .as_str()
        .unwrap_or_default();
    assert!(reason.contains("by DNS-01"), "{routes}");
    let mut chain = None;
    for _ in 0..super::looks(300) {
        issue.run(json!({})).await;
        let (status, synced) = act(
            &mut alice,
            "domains.dns-sync",
            json!({ "connection": connection }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{synced}");
        sqlx::query("UPDATE p_domains.acme_orders SET next_at = now() WHERE host = $1")
            .bind(&wildcard)
            .execute(pool)
            .await
            .unwrap();
        chain = kept().await;
        if chain.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    let chain = chain.expect("a certificate issued by DNS-01");
    assert!(ca.lock().unwrap().valid, "the CA saw the challenge");
    let (_, block) = x509_parser::pem::parse_x509_pem(chain.as_bytes()).unwrap();
    let issuer = block.parse_x509().unwrap().issuer().to_string();
    assert!(issuer.contains("Fake ACME CA"), "{issuer}");
    let key: String = sqlx::query_scalar(
        "SELECT key_sealed FROM p_domains.certificates WHERE host = $1 AND source = 'one-dns01'",
    )
    .bind(&wildcard)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!key.contains("PRIVATE KEY"), "the key is kept sealed");

    // The wildcard is served now; the order is over and its record goes.
    let (status, routes) = act(
        &mut alice,
        "domains.routes",
        json!({ "resource": resource }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{routes}");
    assert_eq!(routes[0]["bound"], json!([wildcard]), "{routes}");
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_domains.acme_orders WHERE host = $1")
            .bind(&wildcard)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
    let (status, _) = act(
        &mut alice,
        "domains.dns-sync",
        json!({ "connection": connection }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        txt(&format!("_acme-challenge.m.{zone}")).await.is_empty(),
        "the challenge record went"
    );

    // An order whose host no longer needs one (here: nothing binds it) is dropped.
    let stale = format!("*.gone.{zone}");
    sqlx::query(
        "INSERT INTO p_domains.acme_orders (id, workspace_id, host, challenge_name, challenge_value)
         SELECT 'ord_stale_' || $2, workspace_id, $1, '_acme-challenge.gone.' || $3, 'x'
           FROM p_domains.domains WHERE name = $4",
    )
    .bind(&stale)
    .bind(&tag)
    .bind(&zone)
    .bind(&wildcard)
    .execute(pool)
    .await
    .unwrap();
    issue.run(json!({})).await;
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_domains.acme_orders WHERE host = $1")
            .bind(&stale)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(left, 0, "a stale order is dropped");
    drop(turn);
}
