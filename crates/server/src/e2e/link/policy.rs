//! The agent policy over a real link (spec 025 / H04).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_runner_agent::connect::{ConnectConfig, connect};
use ever_one_runner_agent::link::{Outbox, Transport};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Agent, base, host, link_mode, served_app, server, unique};

/// An agent that keeps its state (the pushed policy among it) under `scratch/state`.
fn keeping_agent(url: &str, token: &str, scratch: &Path) -> Agent {
    let cancel = CancellationToken::new();
    let outbox = Arc::new(Outbox::new());
    let cfg = ConnectConfig {
        url: url.to_owned(),
        token: token.to_owned(),
        enroll: None,
        state_dir: Some(scratch.join("state")),
        in_process: true,
        link: Transport::WebSocket,
        probe: host(scratch),
        handlers: ever_one_runner_agent::link::Handlers::new(),
        outbox: outbox.clone(),
        engine: None,
        geoip: None,
    };
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            let _ = connect(cfg, cancel).await;
        }
    });
    Agent {
        cancel,
        outbox,
        task,
    }
}

/// The hash of the policy the agent keeps, once it is `want`.
async fn kept(scratch: &Path, want: &str) -> Value {
    let path = scratch.join("state").join("policy.json");
    let mut last = Value::Null;
    for _ in 0..crate::e2e::looks(100) {
        if let Ok(bytes) = std::fs::read(&path) {
            last = serde_json::from_slice(&bytes).unwrap_or_default();
            if last["hash"] == want {
                return last;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the node never kept the policy {want}: {last}");
}

/// A policy set at the node, a group, a rule and the workspace's default resolves most specific
/// first (`null` clears, an absent key leaves), reaches the node over its link, and a node that was
/// offline while it changed gets it at its next `hello`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agent_policy_resolves_by_level_and_reaches_the_node() {
    let scratch = std::env::temp_dir().join(format!("one-policy-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("policy")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let node = keeping_agent(&base(&app), &token, &scratch);
    link_mode(&mut owner, &server_id, "ws", 20).await;
    let call = |method: Method, path: String, body: Value| (method, path, body);
    for (method, path, body) in [
        call(
            Method::PUT,
            format!("/v1/compute/servers/{server_id}/labels"),
            json!({ "labels": { "tier": "prod" } }),
        ),
        call(
            Method::PUT,
            "/v1/compute/policy".into(),
            json!({ "policy": { "metrics": false, "discovery_period_s": 3600,
                                "masking": ["*_TOKEN"] } }),
        ),
        call(
            Method::PUT,
            "/v1/compute/policy-rules/edge".into(),
            json!({ "selector": "tier=prod",
                    "policy": { "update_mode": "approve-first", "metrics": true } }),
        ),
        call(
            Method::PUT,
            "/v1/compute/server-groups/db".into(),
            json!({ "selector": "tier=prod",
                    "policy": { "pinned_version": "1.4.2", "masking": null } }),
        ),
    ] {
        let (status, out) = owner.call(method, &path, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{path}: {out}");
    }
    let (status, set) = owner
        .call(
            Method::PUT,
            &format!("/v1/compute/servers/{server_id}/policy"),
            Some(json!({ "policy": { "metrics": false } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["pushed"], true, "{set}");

    let (status, got) = owner
        .call(
            Method::GET,
            &format!("/v1/compute/servers/{server_id}/policy"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    let policy = &got["policy"];
    assert_eq!(policy["metrics"], false, "the node beats the rule: {got}");
    assert_eq!(got["sources"]["metrics"], "node");
    assert_eq!(policy["update_mode"], "approve-first");
    assert_eq!(got["sources"]["update_mode"], "rule:edge");
    assert_eq!(policy["pinned_version"], "1.4.2");
    assert_eq!(got["sources"]["pinned_version"], "group:db");
    assert_eq!(policy["masking"], json!([]), "the group cleared it");
    assert_eq!(got["sources"]["masking"], "group:db (cleared)");
    assert_eq!(policy["discovery_period_s"], 3600);
    assert_eq!(got["sources"]["read_only"], "built-in");
    let hash = got["hash"].as_str().unwrap().to_owned();
    assert_eq!(kept(&scratch, &hash).await["policy"], *policy);

    // A refusal says why.
    let (status, bad) = owner
        .call(
            Method::PUT,
            "/v1/compute/policy",
            Some(json!({ "policy": { "discovery_period_s": 5 } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");

    // Offline while the default changes: the node gets it at its next `hello`.
    node.stop().await;
    let (status, out) = owner
        .call(
            Method::PUT,
            "/v1/compute/policy",
            Some(json!({ "policy": { "read_only": true } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (_, now) = owner
        .call(
            Method::GET,
            &format!("/v1/compute/servers/{server_id}/policy"),
            None,
        )
        .await;
    assert_eq!(now["policy"]["read_only"], true, "{now}");
    assert_ne!(now["hash"], hash.as_str());
    let node = keeping_agent(&base(&app), &token, &scratch);
    let caught_up = kept(&scratch, now["hash"].as_str().unwrap()).await;
    assert_eq!(caught_up["policy"]["read_only"], true);
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}
