//! Spec 027 / H06 decision 4a: the `oidc` gate's round trip on the assembled app. A
//! visitor of a gated route without a token goes to sso-oidc's gate start, which sends them to
//! the team's own issuer (`oidc-fake` here, over the loopback as a real one would be reached).
//! The client secret is read just in time from the route's configuration. A verified address the
//! route lets in, by address or `@domain`, or a group from the ID token's `groups` claim, comes
//! back with a one-time code for the host; the node there trades it once for the host's token,
//! which passes that gate only. Anyone else is told why, and never reaches the host.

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

use super::super::Client;
use super::super::sso::Idp;
use super::{agent_with, base, link_mode, served_app, server, tag, unique};

fn value(outcome: Outcome) -> Value {
    match outcome {
        Outcome::Ok { value } => value,
        other => panic!("{other:?}"),
    }
}

/// The path and query of an absolute URL (the router answers both the issuer and the API).
fn path_of(url: &str) -> String {
    url.split_once("://").map_or_else(
        || url.to_owned(),
        |(_, rest)| {
            rest.find('/')
                .map_or_else(|| "/".to_owned(), |i| rest[i..].to_owned())
        },
    )
}

/// A visitor's round trip from the gate's sign-in to the issuer and back: where they are sent
/// (the host's callback), or the status of the page that turned them away.
async fn round_trip(visitor: &mut Client, sign_in: &str) -> Result<String, StatusCode> {
    let (status, to_issuer) = visitor.redirect(&path_of(sign_in)).await;
    assert_eq!(status, StatusCode::FOUND, "start: {to_issuer}");
    assert!(to_issuer.contains("/oidc-fake/"), "{to_issuer}");
    let (status, back) = visitor.redirect(&path_of(&to_issuer)).await;
    assert_eq!(status, StatusCode::FOUND, "authorize: {back}");
    let back = path_of(&back);
    assert!(back.starts_with("/v1/sso-oidc/gate/callback?"), "{back}");
    let (status, to_host) = visitor.redirect(&back).await;
    if status == StatusCode::FOUND {
        Ok(to_host)
    } else {
        Err(status)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oidc_gates_visitor_signs_in_at_the_teams_issuer_and_passes_that_gate_only() {
    let scratch = std::env::temp_dir().join(format!("one-oidcgate-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({ "oidc-fake": { "enabled": true } })).await else {
        return;
    };
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("oidcgate")).await;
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

    // The team's issuer, and the route's resource holding the client secret in its configuration.
    let idp = Idp::new(&app, &base(&app)).await;
    let t = tag();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("oidcgate-{t}"), "kind": "app" })),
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
                },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let resource = resource["id"].as_str().unwrap().to_owned();
    let (status, set) = owner
        .call(
            Method::POST,
            "/v1/secrets/variables",
            Some(
                json!({ "resource": resource, "name": "GATE_OIDC_SECRET", "kind": "secret",
                         "value": idp.secret }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");

    // The route `web` behind an `oidc` gate, as the node target sent it.
    let host = format!("oidc-{t}.example.com");
    let domain = format!("corp-{t}.example");
    let subject = Subject::new(workspace, "prj_oidcgate", "env_oidcgate", resource.as_str());
    let scope = ever_one_plugin_target_node::compile::scope(&subject);
    let route = ever_one_plugin_target_node::edge::route_id(&subject, "web");
    let mut r = HttpRoute::new(
        route.clone(),
        &[host.as_str()],
        vec![Upstream {
            process: format!("{scope}/web"),
            port: 8080,
            address: None,
        }],
    );
    r.auth = Auth::Oidc {
        issuer: idp.issuer.clone(),
        client_id: idp.client_id.clone(),
        client_secret: Some("GATE_OIDC_SECRET".into()),
        allowed_emails: vec![format!("@{domain}")],
        allowed_groups: vec!["ops".into()],
    };
    let state = EdgeState {
        generation: 1,
        http_routes: vec![r],
        ..EdgeState::default()
    };
    Scopes::new(pool.clone())
        .record(&target_id, &scope, &subject, &Declared::new(), &state)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO p_domains.served_hosts (target_id, workspace_id, workload, route, host)
         VALUES ($1, $2, $3, 'web', $4)",
    )
    .bind(&target_id)
    .bind(workspace.to_string())
    .bind(format!("prj_oidcgate/env_oidcgate/{resource}"))
    .bind(&host)
    .execute(pool)
    .await
    .unwrap();
    let asks = resources.get::<NodeAsks>().unwrap();
    let gate = asks.get(EDGE_GATE).unwrap();
    let session = asks.get(EDGE_GATE_SESSION).unwrap();
    let ask = |token: Option<&str>| json!({ "route": route, "host": host, "uri": "/admin?tab=1", "token": token });

    // No token: the gate's own sign-in, back to the path asked for on that host.
    let first = value(gate.answer(&server_id, &ask(None)).await);
    assert_eq!(first["allow"], false, "{first}");
    let sign_in = first["location"].as_str().unwrap().to_owned();
    assert!(
        sign_in.ends_with(&format!(
            "/v1/sso-oidc/gate/start?host={host}&return=/admin%3Ftab%3D1"
        )),
        "{sign_in}"
    );

    // Someone of the domain comes back to the host with a one-time code.
    idp.post(
        &app,
        "next",
        json!({ "sub": "u-ana", "email": format!("Ana@{domain}"), "email_verified": true }),
    )
    .await;
    let mut visitor = app.client();
    let to_host = round_trip(&mut visitor, &sign_in).await.unwrap();
    let callback = format!("https://{host}/.ever/auth/callback?code=");
    assert!(to_host.starts_with(&callback), "{to_host}");
    assert!(to_host.ends_with("&return=/admin%3Ftab%3D1"), "{to_host}");
    let one_time = to_host[callback.len()..]
        .split('&')
        .next()
        .unwrap()
        .to_owned();
    let kept: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_sso_oidc.gate_flows WHERE host = $1")
            .bind(&host)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(kept, 0, "a flow is taken once");
    // The secret never reaches the flow, the codes or the events.
    let planted: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM p_domains.gate_codes r WHERE strpos((r.*)::text, $1) > 0)
              + (SELECT count(*) FROM one_outbox o WHERE strpos(o.data::text, $1) > 0)
              + (SELECT count(*) FROM one_audit a WHERE strpos(a.data::text, $1) > 0)",
    )
    .bind(&idp.secret)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(planted, 0);

    // The node trades it for the host's token, which passes as that address.
    let trade = json!({ "host": host, "code": one_time });
    let answered = value(session.answer(&server_id, &trade).await);
    let host_token = answered["token"].as_str().unwrap().to_owned();
    let passed = value(gate.answer(&server_id, &ask(Some(&host_token))).await);
    assert_eq!(
        (&passed["allow"], &passed["account"]),
        (&json!(true), &json!(format!("oidc:ana@{domain}"))),
        "{passed}"
    );

    // A group the route lets in, from the ID token's `groups` claim.
    idp.post(
        &app,
        "next",
        json!({ "sub": "u-bo", "email": "bo@elsewhere.example", "email_verified": true,
                "claims": { "groups": ["eng", "ops"] } }),
    )
    .await;
    let mut grouped = app.client();
    let to_host = round_trip(&mut grouped, &sign_in).await.unwrap();
    assert!(to_host.starts_with(&callback), "{to_host}");

    // Anyone else is turned away at One, never reaching the host; a look-alike domain too.
    for email in ["eve@elsewhere.example", &format!("eve@evil{domain}")] {
        idp.post(
            &app,
            "next",
            json!({ "sub": "u-eve", "email": email, "email_verified": true }),
        )
        .await;
        let mut stranger = app.client();
        assert_eq!(
            round_trip(&mut stranger, &sign_in).await,
            Err(StatusCode::FORBIDDEN),
            "{email}"
        );
    }
    // An address the issuer did not verify is not taken.
    idp.post(
        &app,
        "next",
        json!({ "sub": "u-unverified", "email": format!("ana@{domain}"), "email_verified": false }),
    )
    .await;
    let mut unverified = app.client();
    assert_eq!(
        round_trip(&mut unverified, &sign_in).await,
        Err(StatusCode::FORBIDDEN)
    );

    // A callback in another browser than the one that started it is refused (login CSRF).
    idp.post(
        &app,
        "next",
        json!({ "sub": "u-ana", "email": format!("ana@{domain}"), "email_verified": true }),
    )
    .await;
    let mut started = app.client();
    let (_, to_issuer) = started.redirect(&path_of(&sign_in)).await;
    let (_, back) = started.redirect(&path_of(&to_issuer)).await;
    let (status, _) = app.client().redirect(&path_of(&back)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The host's token passes an `oidc` gate only: behind a `platform` gate it signs in again.
    let mut platform = HttpRoute::new(
        route.clone(),
        &[host.as_str()],
        vec![Upstream {
            process: format!("{scope}/web"),
            port: 8080,
            address: None,
        }],
    );
    platform.auth = Auth::Platform { roles: Vec::new() };
    Scopes::new(pool.clone())
        .record(
            &target_id,
            &scope,
            &subject,
            &Declared::new(),
            &EdgeState {
                generation: 2,
                http_routes: vec![platform],
                ..EdgeState::default()
            },
        )
        .await
        .unwrap();
    let crossed = value(gate.answer(&server_id, &ask(Some(&host_token))).await);
    assert!(
        crossed["allow"] == false && crossed["location"].is_string(),
        "{crossed}"
    );
}
