//! Spec 027 / H06 decision 4a (A-H06-14 on One's side): the `platform` gate's asks
//! and its sign-in start on the assembled app. A request at a gated route without a token is sent
//! to the console's `/gate` page; a signed-in member's start mints a one-time code for the host,
//! which only the node serving it trades, once, for the host's token; the token passes while the
//! session is live and the member holds one of the gate's roles. Another server's node is not
//! answered, and nothing leaves the host's own paths.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload_target::{Subject, TargetDirectory};
use ever_one_edge_api::{Auth, EdgeState, HttpRoute, Upstream};
use ever_one_node_proto::runtime::{EDGE_GATE, EDGE_GATE_SESSION};
use ever_one_node_proto::{NodeAsks, Outcome};
use ever_one_plugin_target_node::scopes::{Declared, Scopes};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{Handlers, Transport};
use serde_json::{Value, json};

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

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
async fn a_gated_routes_visitor_signs_in_once_and_passes_while_a_member() {
    let scratch = std::env::temp_dir().join(format!("one-edgegate-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("edgegate")).await;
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
            .fetch_one(pool)
            .await
            .unwrap();
    let resources = app.assembled.composition.host.resources();
    let target = resources
        .get::<TargetDirectory>()
        .unwrap()
        .resolve(&target_id)
        .await
        .unwrap()
        .unwrap();
    let workspace = target.workspace.unwrap();

    // A workload whose route `web` is behind the gate, as the node target sent it.
    let t = tag();
    let host = format!("gated-{t}.example.com");
    let resource = format!("res_gate{t}");
    let subject = Subject::new(workspace, "prj_gate", "env_gate", resource.as_str());
    let scope = ever_one_plugin_target_node::compile::scope(&subject);
    let route = ever_one_plugin_target_node::edge::route_id(&subject, "web");
    let scopes = Scopes::new(pool.clone());
    let gated = |generation: u64, roles: Vec<String>| {
        let mut r = HttpRoute::new(
            route.clone(),
            &[host.as_str()],
            vec![Upstream {
                process: format!("{scope}/web"),
                port: 8080,
                address: None,
            }],
        );
        r.auth = Auth::Platform { roles };
        EdgeState {
            generation,
            http_routes: vec![r],
            ..EdgeState::default()
        }
    };
    scopes
        .record(
            &target_id,
            &scope,
            &subject,
            &Declared::new(),
            &gated(1, Vec::new()),
        )
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO p_domains.served_hosts (target_id, workspace_id, workload, route, host)
         VALUES ($1, $2, $3, 'web', $4)",
    )
    .bind(&target_id)
    .bind(workspace.to_string())
    .bind(format!("prj_gate/env_gate/{resource}"))
    .bind(&host)
    .execute(pool)
    .await
    .unwrap();
    let asks = resources.get::<NodeAsks>().unwrap();
    let gate = asks.get(EDGE_GATE).unwrap();
    let session = asks.get(EDGE_GATE_SESSION).unwrap();
    let ask = |token: Option<&str>| json!({ "route": route, "host": host, "uri": "/admin?tab=1", "token": token });

    // No token: the console's sign-in, back to the path asked for on that host.
    let first = value(gate.answer(&server_id, &ask(None)).await);
    assert_eq!(first["allow"], false, "{first}");
    let location = first["location"].as_str().unwrap();
    assert!(
        location.ends_with(&format!("/gate?host={host}&return=/admin%3Ftab%3D1")),
        "{location}"
    );
    // Another server's node is not answered for the route.
    assert_eq!(
        code(&gate.answer("srv_another", &ask(None)).await),
        "not_found"
    );

    // The start: a member gets a one-time code for the host, back to a path on it.
    let start = "/v1/domains/forward-auth/start";
    let (status, started) = owner
        .call(
            Method::POST,
            start,
            Some(json!({ "host": host, "return": "/admin?tab=1" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let redirect = started["redirect"].as_str().unwrap();
    let callback = format!("https://{host}/.ever/auth/callback?code=");
    assert!(redirect.starts_with(&callback), "{redirect}");
    assert!(redirect.ends_with("&return=/admin%3Ftab%3D1"), "{redirect}");
    let one_time = redirect[callback.len()..]
        .split('&')
        .next()
        .unwrap()
        .to_owned();
    for (body, want) in [
        (
            json!({ "host": host, "return": "//elsewhere.example" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "host": format!("nobody-{t}.example.com") }),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (status, refused) = owner.call(Method::POST, start, Some(body)).await;
        assert_eq!(status, want, "{refused}");
    }
    let mut stranger = app.sign_in(&unique("edgegate-stranger")).await;
    let (status, refused) = stranger
        .call(Method::POST, start, Some(json!({ "host": host })))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "not a member: {refused}");

    // The code becomes the host's token, once, and only for the server serving the host.
    let trade = json!({ "host": host, "code": one_time });
    assert_eq!(
        code(&session.answer("srv_another", &trade).await),
        "forbidden"
    );
    let answered = value(session.answer(&server_id, &trade).await);
    let host_token = answered["token"].as_str().unwrap().to_owned();
    let max_age = answered["max_age_s"].as_u64().unwrap();
    assert!(max_age > 0 && max_age <= 12 * 3600, "{max_age}");
    assert_eq!(
        code(&session.answer(&server_id, &trade).await),
        "not_found",
        "a code is used once"
    );
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM p_domains.gate_codes WHERE host = $1")
        .bind(&host)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(kept, 0, "nothing of the code is left");

    // The token passes as the member.
    let (_, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    let owner_id = me["account"]["id"].as_str().unwrap().to_owned();
    let passed = value(gate.answer(&server_id, &ask(Some(&host_token))).await);
    assert_eq!(
        (&passed["allow"], &passed["account"]),
        (&json!(true), &json!(owner_id)),
        "{passed}"
    );
    let forged = value(gate.answer(&server_id, &ask(Some("not-a-token"))).await);
    assert!(
        forged["allow"] == false && forged["location"].is_string(),
        "{forged}"
    );

    // A gate for another role turns the member away, saying why, without sending them round.
    scopes
        .record(
            &target_id,
            &scope,
            &subject,
            &Declared::new(),
            &gated(2, vec!["auditor".into()]),
        )
        .await
        .unwrap();
    let denied = value(gate.answer(&server_id, &ask(Some(&host_token))).await);
    assert_eq!(denied["allow"], false, "{denied}");
    assert!(denied["location"].is_null(), "{denied}");
    assert!(
        denied["reason"].as_str().unwrap().contains("auditor"),
        "{denied}"
    );

    // The session ends: signing in again.
    scopes
        .record(
            &target_id,
            &scope,
            &subject,
            &Declared::new(),
            &gated(3, Vec::new()),
        )
        .await
        .unwrap();
    sqlx::query("UPDATE one_sessions SET revoked_at = now() WHERE account_id = $1")
        .bind(&owner_id)
        .execute(pool)
        .await
        .unwrap();
    let ended = value(gate.answer(&server_id, &ask(Some(&host_token))).await);
    assert!(
        ended["allow"] == false && ended["location"].is_string(),
        "{ended}"
    );
}
