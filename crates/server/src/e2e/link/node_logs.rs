//! Spec 037 / H16 (A-H16-2 on One's side): a node's workload output reaches the hosting log store.
//! The agent follows a managed container's output and ships it labelled with its workload; One
//! keeps the lines of a resource placed on that node, with where they ran, the level each says and
//! a stack trace folded into one record. Lines another server sends for the same resource, or lines
//! for another environment, are not kept.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use ever_one_node_proto::NodeSinks;
use ever_one_node_proto::frame::{LineWorkload, LogBatch, LogLine, Stream};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{Handlers, Transport};
use serde_json::json;

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

/// A kept line: resource, process key, node, target, release, stream, level, message.
type Row = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
);

fn now_ns() -> u64 {
    u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos()).unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nodes_workload_output_is_kept_with_where_it_ran() {
    let scratch = std::env::temp_dir().join(format!("one-nodelogs-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "logs": { "retain_hosting_bodies": true } }),
    )
    .await
    else {
        return;
    };
    let mut owner = app.sign_in(&unique("nodelogs")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let engine = Arc::new(FakeEngine::new());
    let _node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        Some(engine.clone()),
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
            Some(json!({ "name": format!("nodelogs-{}", tag()), "kind": "app" })),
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
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let resource_id = resource["id"].as_str().unwrap().to_owned();
    let environment = resource["environment_id"].as_str().unwrap().to_owned();
    let project_id = project["id"].as_str().unwrap().to_owned();

    // The agent follows a container that appears now; it writes an error with its trace.
    let name = format!("one-{}-web-0", tag());
    engine.add_foreign(
        &name,
        &[
            ("ever.managed", "true"),
            ("ever.environment", environment.as_str()),
            ("ever.resource", resource_id.as_str()),
            ("ever.process", "web"),
            ("ever.replica", "0"),
            ("ever.release", "rel_01nodelogs0000000000000000"),
        ],
    );
    let at = now_ns();
    engine.write_log_at(&name, "listening on 8080", false, at);
    engine.write_log_at(
        &name,
        r#"{"level":"error","msg":"boom"}"#,
        true,
        at + 1_000_000,
    );
    engine.write_log_at(&name, "    at handler (app.js:1)", true, at + 2_000_000);
    let rows = |app: &super::App| {
        let (pool, project_id) = (app.inspect().clone(), project_id.clone());
        async move {
            sqlx::query_as::<_, Row>(
                "SELECT resource_id, process_key, node_id, target_id, release_id, stream, level, message
                   FROM p_logs.lines WHERE project_id = $1 ORDER BY ts",
            )
            .bind(&project_id)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let mut kept = Vec::new();
    for _ in 0..crate::e2e::looks(500) {
        kept = rows(&app).await;
        if kept.len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert_eq!(kept.len(), 2, "two records, the trace folded: {kept:?}");
    let (res, process, node, target, release, stream, level, message) = &kept[1];
    assert_eq!(
        (res, process.as_str(), node, target),
        (&resource_id, "web/0", &server_id, &target_id)
    );
    assert_eq!(release.as_deref(), Some("rel_01nodelogs0000000000000000"));
    assert_eq!((stream.as_str(), level.as_str()), ("stderr", "error"));
    assert_eq!(
        message.as_deref(),
        Some("{\"level\":\"error\",\"msg\":\"boom\"}\n    at handler (app.js:1)")
    );
    assert_eq!((kept[0].5.as_str(), kept[0].6.as_str()), ("stdout", "info"));

    // Another server, or another environment, cannot file lines under this resource.
    let sinks = app
        .assembled
        .composition
        .host
        .resources()
        .get::<NodeSinks>()
        .unwrap();
    let forged = |scope: String| LogBatch {
        seq: 1,
        dropped: 0,
        lines: vec![LogLine {
            at_ms: now_ns() / 1_000_000,
            source: "c".into(),
            stream: Stream::Stdout,
            text: "forged".into(),
            workload: Some(LineWorkload {
                scope,
                process: "web".into(),
                replica: 0,
                release: None,
            }),
        }],
    };
    sinks.logs(
        "srv_01notthisservers00000000",
        &forged(format!("{environment}/{resource_id}")),
    );
    sinks.logs(
        &server_id,
        &forged(format!("env_01other0000000000000000/{resource_id}")),
    );
    // The sink writes in a task of its own: a line of the right server after the forged ones
    // shows they were handled.
    sinks.logs(&server_id, &{
        let mut ok = forged(format!("{environment}/{resource_id}"));
        ok.lines[0].text = "after".into();
        ok
    });
    let mut texts = Vec::new();
    for _ in 0..crate::e2e::looks(250) {
        texts = rows(&app)
            .await
            .into_iter()
            .filter_map(|r| r.7)
            .collect::<Vec<_>>();
        if texts.iter().any(|t| t == "after") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert!(texts.iter().any(|t| t == "after"), "{texts:?}");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let texts: Vec<String> = rows(&app).await.into_iter().filter_map(|r| r.7).collect();
    assert!(!texts.iter().any(|t| t == "forged"), "{texts:?}");
    let _ = std::fs::remove_dir_all(&scratch);
}
