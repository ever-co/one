//! Spec 027 / H06 (decision 10a, A-H06-12 on One's side): the certificate asks on the assembled
//! app. A node hands One a certificate its edge obtained for a host a resource placed on it
//! answers; One keeps it with the key sealed and hands it back to a node of that resource that
//! holds nothing (a replaced one) or something that ends sooner. Another server's node can neither
//! hand one in nor take one, and a certificate that does not name its host is refused.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use ever_one_edge_api::kept::{FETCH, KEEP};
use ever_one_node_proto::{NodeAsks, Outcome};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{Handlers, Transport};
use serde_json::{Value, json};

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

/// A self-signed certificate for `host`: its chain and its key.
fn certificate(host: &str) -> (String, String) {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec![host.to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    (cert.pem(), key.serialize_pem())
}

fn code(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Error { code, .. } => code.as_str().to_owned(),
        Outcome::Ok { .. } => "ok".into(),
        other @ Outcome::Accepted { .. } => format!("{other:?}"),
    }
}

fn value(outcome: Outcome) -> Value {
    match outcome {
        Outcome::Ok { value } => value,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nodes_certificate_is_kept_sealed_and_comes_back_only_to_its_hosts_nodes() {
    let scratch = std::env::temp_dir().join(format!("one-edgecerts-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("edgecerts")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let _node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        Some(Arc::new(FakeEngine::new())),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
    let target_id: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("certs-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, resource) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "web",
                "spec": {
                    "image": "ghcr.io/acme/shop:1.4",
                    "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
                    "routes": [{ "name": "web", "process": "web", "port": "http" }]
                },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let (status, routes) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.routes",
            Some(json!({ "input": { "resource": resource["id"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{routes}");
    let host = routes[0]["generated"].as_str().unwrap().to_owned();

    let asks = app
        .assembled
        .composition
        .host
        .resources()
        .get::<NodeAsks>()
        .unwrap();
    let (keep, fetch) = (asks.get(KEEP).unwrap(), asks.get(FETCH).unwrap());
    let (chain, key) = certificate(&host);
    let issued = json!({ "host": host, "chain_pem": chain, "key_pem": key });
    let other = "srv_01notthisservers00000000";

    // Another server's node cannot hand in a certificate for this host.
    assert_eq!(code(&keep.answer(other, &issued).await), "forbidden");
    // A certificate that does not name the host is refused.
    let (wrong_chain, wrong_key) = certificate("elsewhere.example.com");
    let wrong = json!({ "host": host, "chain_pem": wrong_chain, "key_pem": wrong_key });
    assert_eq!(code(&keep.answer(&server_id, &wrong).await), "invalid");

    // The node's own is kept once, its key sealed.
    assert_eq!(value(keep.answer(&server_id, &issued).await)["kept"], true);
    assert_eq!(
        value(keep.answer(&server_id, &issued).await)["kept"],
        false,
        "the same certificate is not kept again"
    );
    let (stored, sealed): (String, String) =
        sqlx::query_as("SELECT chain_pem, key_sealed FROM p_domains.certificates WHERE host = $1")
            .bind(&host)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(stored, chain);
    assert!(!sealed.contains("PRIVATE KEY"), "the key is sealed");

    // A node of the resource holding nothing (a replaced one) takes it back; one holding a
    // certificate that lasts as long takes nothing; another server's node takes nothing.
    let held = |not_after: Value| json!({ "hosts": [{ "host": host, "not_after": not_after }] });
    let back = value(fetch.answer(&server_id, &held(Value::Null)).await);
    assert_eq!(back["certificates"][0]["key_pem"], key.as_str());
    assert_eq!(back["certificates"][0]["chain_pem"], chain.as_str());
    let as_long: i64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM not_after)::BIGINT FROM p_domains.certificates WHERE host = $1",
    )
    .bind(&host)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        value(fetch.answer(&server_id, &held(json!(as_long))).await)["certificates"],
        json!([])
    );
    let sooner = json!(as_long - 1);
    assert_eq!(
        value(fetch.answer(&server_id, &held(sooner)).await)["certificates"][0]["chain_pem"],
        chain.as_str(),
        "a node holding one that ends sooner takes the kept one"
    );
    assert_eq!(
        value(fetch.answer(other, &held(Value::Null)).await)["certificates"],
        json!([])
    );
}
