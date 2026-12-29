//! Signed directory on a real HTTP listener and SQLite store. Only the
//! initial browser sessions are fixtures. The API cannot create such a session.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "isolated HTTP tests"
)]
mod running;

use ever_one_app_gateway_core::{Answered, Decision, Event, Person, Session, SessionKind, StoreOp};
use ever_one_app_gateway_server::serve::Limits;
use http_body_util::BodyExt as _;
use hyper::Request;
use running::{
    App, Gateway, HOME, NOTES, NOW, empty, full, send, session_hash, signed_in, to_notes,
};
use serde_json::{Value, json};

const TOKEN: &str = "X-Ever-Form-Token";
const ADA: &str = "current-admin";

async fn sign_in(g: &Gateway, cookie: &str, who: &str, at: u64) {
    let session = Session {
        hash: session_hash(cookie),
        kind: SessionKind::Home,
        sid: format!("ses_{cookie}"),
        host: HOME.into(),
        person: Person {
            id: who.into(),
            source: "src_1".into(),
            ..Person::default()
        },
        signed_in_at: at,
        seen_at: NOW,
        ends_at: NOW + running::DAY,
    };
    let put = StoreOp::SessionPut {
        session: Box::new(session),
        replaces: None,
    };
    assert!(matches!(g.store.step(&put, &[]).await, Answered::Done));
}

async fn get(g: &Gateway, host: &str, cookie: &str, bearer: bool) -> (u16, Option<String>, Value) {
    let mut request = Request::get("/.ever/admin/v1/access")
        .header("Host", host)
        .header("Cookie", format!("__Host-ever_home={cookie}"));
    if bearer {
        request = request.header("Authorization", "Bearer fixture");
    }
    let response = send(g.front, request.body(empty()).unwrap()).await;
    let status = response.status().as_u16();
    let token = response
        .headers()
        .get(TOKEN)
        .map(|h| h.to_str().unwrap().to_string());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        token,
        serde_json::from_slice(&bytes).unwrap_or_default(),
    )
}

async fn post(g: &Gateway, token: &str, path: &str, payload: Value) -> (u16, Value) {
    let request = Request::post(format!("/.ever/admin/v1/{path}"))
        .header("Host", HOME)
        .header("Origin", format!("https://{HOME}"))
        .header("Cookie", format!("__Host-ever_home={ADA}"))
        .header("Content-Type", "application/json")
        .header(TOKEN, token)
        .body(full(payload.to_string()))
        .unwrap();
    let response = send(g.front, request).await;
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn current(g: &Gateway) -> (u64, String) {
    let (status, token, summary) = get(g, HOME, ADA, false).await;
    assert_eq!(status, 200);
    (summary["revision"].as_u64().unwrap(), token.unwrap())
}

async fn publish(g: &Gateway, doc: &Value) {
    let (offer, mut parts) = g.control.offer(doc);
    let response = g
        .shell
        .event(Event::Policy(offer), (g.clock)(), &mut parts)
        .await
        .unwrap();
    assert!(matches!(response, Decision::PolicyTaken { .. }));
}

async fn authorized() -> Gateway {
    let app = App::start().await;
    let g = Gateway::start(app.port, Limits::default()).await;
    sign_in(&g, ADA, "per_ada", NOW).await;
    g
}

fn target(revision: u64) -> Value {
    json!({"revision":revision,"person":"per_ben"})
}

async fn notes(g: &Gateway, cookie: &str) -> u16 {
    send(g.front, to_notes("GET", "/", Some(cookie), empty()))
        .await
        .status()
        .as_u16()
}

#[tokio::test]
async fn only_a_fresh_home_admin_can_read_or_restrict() {
    let mut g = authorized().await;
    sign_in(&g, "ben", "per_ben", NOW).await;
    sign_in(&g, "old", "per_ada", NOW - 600_000).await;
    for (host, cookie, bearer) in [
        (HOME, "none", false),
        (HOME, "old", false),
        (HOME, "ben", false),
        (HOME, ADA, true),
        (NOTES, ADA, false),
    ] {
        let (status, token, body) = get(&g, host, cookie, bearer).await;
        assert_ne!(status, 200);
        assert!(token.is_none() && body.get("people").is_none());
    }
    let (revision, token) = current(&g).await;
    let path = "people/pause";
    assert_eq!(post(&g, "forged", path, target(revision)).await.0, 403);
    for (person, status) in [("per_ada", 400), ("unknown", 404)] {
        assert_eq!(
            post(
                &g,
                &token,
                path,
                json!({"revision":revision,"person":person})
            )
            .await
            .0,
            status
        );
    }
    let mut document = running::document(2, g.app_port, "active");
    document["people"][1]["groups"] = json!(["admins"]);
    publish(&g, &document).await;
    let (second, _) = current(&g).await;
    assert_eq!(post(&g, &token, path, target(revision)).await.0, 409);
    for path in ["people/pause", "people/resume", "people/end_sessions"] {
        assert_eq!(post(&g, &token, path, target(second)).await.0, 403);
    }
    assert_eq!(
        post(&g, &token, "people/remove", json!({"person":"per_ben"}))
            .await
            .0,
        403
    );
    assert_eq!(current(&g).await.0, second);
    g.drain().await;
}

#[tokio::test]
async fn directory_and_effective_access_use_signed_subjects_and_expiry() {
    let mut g = authorized().await;
    let mut doc = running::document(2, g.app_port, "active");
    doc["people"][1]["groups"] = json!(["members", "grp_writers"]);
    doc["groups"] = json!([{"id":"grp_writers","name":"Writers","claim":"external-claim"}]);
    doc["apps"][0]["grants"] = json!([
        {"subject":"grp_writers","role":"editor"},
        {"subject":"per_ben","role":"admin","until":"2025-01-01T00:00:00Z"},
        {"subject":"source:src_1","role":"admin","mailDomain":"example.com"}
    ]);
    publish(&g, &doc).await;
    let (revision, token) = current(&g).await;
    let list = |collection: &str, offset: usize| json!({"collection":collection,"revision":revision,"offset":offset,"limit":1});
    let (status, start) = post(&g, &token, "access/list", list("people", 0)).await;
    assert_eq!(status, 200);
    assert_eq!(start["next"], 1);
    let (_, end) = post(&g, &token, "access/list", list("people", 1)).await;
    assert_eq!(end["next"], Value::Null);
    assert_eq!(end["items"][0]["groups"][1], "grp_writers");
    let (_, groups) = post(&g, &token, "access/list", list("groups", 0)).await;
    assert_eq!(
        groups["items"][0],
        json!({"id":"grp_writers","name":"Writers","hasClaim":true})
    );
    let (_, apps) = post(&g, &token, "access/list", list("apps", 0)).await;
    assert_eq!(apps["items"][0]["grants"], 3);
    assert!(apps["items"][0].get("route").is_none());
    let mut query = json!({"revision":revision,"app":"app_notes","environment":"production"});
    let (_, grants) = post(&g, &token, "apps/grants", query.clone()).await;
    assert_eq!(grants["items"][0]["subject"], "grp_writers");
    query["person"] = json!("per_ben");
    let (status, check) = post(&g, &token, "access/check", query.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(check["roles"], json!(["user", "editor"]));
    assert_eq!(check["opens"], true);
    query["source"] = json!("src_1");
    assert_eq!(post(&g, &token, "access/check", query).await.0, 400);
    let mut bad = list("people", 0);
    bad["limit"] = json!(101);
    assert_eq!(post(&g, &token, "access/list", bad).await.0, 400);
    g.drain().await;
}

#[tokio::test]
async fn an_end_and_a_pause_revoke_warm_sessions_and_a_resume_restores_only_signed_rights() {
    let mut g = authorized().await;
    let old = signed_in(&g.store, "ses_before").await;
    assert_eq!(notes(&g, &old).await, 200);
    let (revision, token) = current(&g).await;
    let path = "people/end_sessions";
    let one = post(&g, &token, path, target(revision));
    let two = post(&g, &token, path, target(revision));
    let (a, b) = tokio::join!(one, two);
    let mut codes = [a.0, b.0];
    codes.sort_unstable();
    assert_eq!(codes, [200, 409]);
    assert_ne!(notes(&g, &old).await, 200);
    let new = signed_in(&g.store, "ses_new").await;
    assert_eq!(notes(&g, &new).await, 200);
    let (revision, _) = current(&g).await;
    assert_eq!(
        post(&g, &token, "people/pause", target(revision)).await.0,
        200
    );
    assert_ne!(notes(&g, &new).await, 200);
    // A newer document and a later omission must not lift the hold.
    g.offer(2, "active").await;
    let mut doc = running::document(3, g.app_port, "active");
    doc["people"].as_array_mut().unwrap().pop();
    doc["apps"][0]["access"]["default"] = json!("signed-in");
    publish(&g, &doc).await;
    let (revision, _) = current(&g).await;
    let (_, list) = post(
        &g,
        &token,
        "access/list",
        json!({"revision":revision,"collection":"people"}),
    )
    .await;
    assert_eq!(list["items"][1]["status"], "paused");
    assert_eq!(list["items"][1]["pausedHere"], true);
    assert_eq!(
        post(&g, &token, "people/resume", target(revision)).await.0,
        404
    );
    g.offer(4, "paused").await;
    let (revision, _) = current(&g).await;
    assert_eq!(
        post(&g, &token, "people/resume", target(revision)).await.0,
        409
    );
    g.offer(5, "active").await;
    let (revision, _) = current(&g).await;
    assert_eq!(
        post(&g, &token, "people/resume", target(revision)).await.0,
        200
    );
    assert_ne!(notes(&g, &new).await, 200);
    let fresh = signed_in(&g.store, "ses_fresh").await;
    assert_eq!(notes(&g, &fresh).await, 200);
    let Answered::Policy(Some(kept)) = g
        .store
        .step(&StoreOp::PolicyGet { newer_than: 0 }, &[])
        .await
    else {
        panic!("missing policy")
    };
    assert_eq!(kept.local.changes.len(), 3);
    assert!(
        kept.local
            .changes
            .iter()
            .all(|change| change.who == "per_ada")
    );
    g.drain().await;
}
