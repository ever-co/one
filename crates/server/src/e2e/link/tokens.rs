//! Enrolment tokens over a real agent (spec 025 / H04).

use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_runner_agent::connect::{ConnectConfig, connect};
use ever_one_runner_agent::link::{Outbox, Transport};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Agent, base, host, link_mode, served_app, server, unique};

/// The new server a token enrolled (the one with its `team=web` label: the team has another
/// server), once it exists: its id, labels and policy level.
async fn enrolled(app: &super::App, token_id: &str) -> (String, Value, Value) {
    let deadline = tokio::time::Instant::now() + super::super::GIVE_UP;
    while tokio::time::Instant::now() < deadline {
        let row: Option<(String, Value, Value)> = sqlx::query_as(
            "SELECT s.id, s.labels, s.policy FROM p_compute.servers s
               JOIN p_compute.enrolment_tokens t ON t.workspace_id = s.workspace_id
              WHERE t.id = $1 AND s.labels ->> 'team' = 'web' AND s.deleted_at IS NULL",
        )
        .bind(token_id)
        .fetch_optional(app.inspect())
        .await
        .unwrap();
        if let Some(row) = row {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("no server was enrolled with {token_id}");
}

/// A token made with labels, a group and a policy enrols a node that carries all three (the group
/// by the labels its selector requires), once per use; a token whose labels contradict its group is
/// refused; an unused token counts against the server limit until it expires or is revoked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enrolment_token_enrols_a_node_with_its_labels_group_and_policy() {
    let scratch = std::env::temp_dir().join(format!("one-tokens-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("tokens")).await;
    // A team on a plan with servers, and one server already.
    let _ = server(&app, &mut owner).await;
    let (status, group) = owner
        .call(
            Method::PUT,
            "/v1/compute/server-groups/prod",
            Some(json!({ "selector": "tier=prod,gpu,!spot" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{group}");
    let (status, refused) = owner
        .call(
            Method::POST,
            "/v1/compute/node-tokens",
            Some(json!({ "name": "bad", "labels": { "spot": "yes" }, "group": "prod" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, made) = owner
        .call(
            Method::POST,
            "/v1/compute/node-tokens",
            Some(
                json!({ "name": "rack-1", "labels": { "team": "web" }, "group": "prod",
                         "policy": { "read_only": true }, "uses": 1 }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["token"].as_str().unwrap().to_owned();
    let token_id = made["id"].as_str().unwrap().to_owned();
    assert!(
        made["install"]["node"]
            .as_str()
            .is_some_and(|c| c.contains("ONE_AGENT_ENROLL")),
        "{made}"
    );

    // The agent installed with it enrols, links, and the server carries all three.
    let cancel = CancellationToken::new();
    let cfg = ConnectConfig {
        url: base(&app),
        token: String::new(),
        enroll: Some(token.clone()),
        state_dir: Some(scratch.join("state")),
        in_process: true,
        link: Transport::WebSocket,
        probe: host(&scratch),
        handlers: ever_one_runner_agent::link::Handlers::new(),
        outbox: Arc::new(Outbox::new()),
        engine: None,
        geoip: None,
    };
    let node = Agent {
        cancel: cancel.clone(),
        outbox: cfg.outbox.clone(),
        task: tokio::spawn(async move {
            let _ = connect(cfg, cancel).await;
        }),
    };
    let (id, labels, policy) = enrolled(&app, &token_id).await;
    link_mode(&mut owner, &id, "ws", 30).await;
    assert_eq!(
        labels,
        json!({ "team": "web", "tier": "prod", "gpu": "" }),
        "its own and its group's"
    );
    assert_eq!(policy, json!({ "read_only": true }));
    let (_, groups) = owner
        .call(Method::GET, "/v1/compute/server-groups", None)
        .await;
    let prod = groups
        .as_array()
        .and_then(|g| g.iter().find(|g| g["name"] == "prod"))
        .cloned()
        .unwrap_or_default();
    assert!(
        prod["servers"]
            .as_array()
            .is_some_and(|s| s.iter().any(|s| s == id.as_str())),
        "in the group: {prod}"
    );
    let (_, effective) = owner
        .call(
            Method::GET,
            &format!("/v1/compute/servers/{id}/policy"),
            None,
        )
        .await;
    assert_eq!(effective["policy"]["read_only"], true, "{effective}");
    assert_eq!(effective["sources"]["read_only"], "node");
    node.stop().await;

    // Its one use is spent: a second machine is refused.
    let second = reqwest::Client::new()
        .post(format!("{}/v1/compute/agent/enroll", base(&app)))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status().as_u16(), 401);

    // Unused uses count against the server limit until the token is revoked or expires.
    let mut held = Vec::new();
    for n in 0..12 {
        let (status, out) = owner
            .call(
                Method::POST,
                "/v1/compute/node-tokens",
                Some(json!({ "name": format!("spare-{n}") })),
            )
            .await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            break;
        }
        assert_eq!(status, StatusCode::OK, "{out}");
        held.push(out["id"].as_str().unwrap().to_owned());
    }
    assert!(
        held.len() >= 2,
        "the limit leaves room for two tokens: {held:?}"
    );
    let (status, over) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "over" })),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{over}");
    let (status, _) = owner
        .call(
            Method::DELETE,
            &format!("/v1/compute/node-tokens/{}", held[0]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, room) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "room" })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a revoked token holds nothing: {room}"
    );
    sqlx::query(
        "UPDATE p_compute.enrolment_tokens SET expires_at = now() - interval '1 second'
          WHERE id = $1",
    )
    .bind(&held[1])
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, again) = owner
        .call(
            Method::POST,
            "/v1/compute/node-tokens",
            Some(json!({ "name": "after-expiry" })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an expired token holds nothing: {again}"
    );
    let (_, listed) = owner
        .call(Method::GET, "/v1/compute/node-tokens", None)
        .await;
    let first = listed["tokens"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["id"] == token_id.as_str()))
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        (&first["used"], &first["live"]),
        (&json!(1), &json!(false)),
        "{first}"
    );
    assert!(first.get("token").is_none(), "a token is shown once");
    let _ = std::fs::remove_dir_all(&scratch);
}
