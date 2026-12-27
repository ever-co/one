//! Spec 037 / H16 (A-H16-4 on One's side): a hosted resource's lines are read from where it runs,
//! nothing stored. A page reads the last lines or those after a cursor; a follow is an SSE response
//! whose event ids are cursors, so a reader resumes with `Last-Event-ID`. Someone outside the
//! workspace reads nothing.

use std::sync::Arc;

use axum::http::{Method, StatusCode, header};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{Handlers, Transport};
use http_body_util::BodyExt;
use serde_json::{Value, json};

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

fn now_ns() -> u64 {
    u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos()).unwrap_or(0)
}

/// The messages of a page.
fn messages(page: &Value) -> Vec<&str> {
    page["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["message"].as_str().unwrap())
        .collect()
}

/// Reads an SSE body until it holds `text`.
async fn read_until(body: &mut axum::body::Body, seen: &mut String, text: &str) {
    let deadline = tokio::time::Instant::now() + crate::e2e::GIVE_UP;
    while !seen.contains(text) {
        let frame = tokio::time::timeout_at(deadline, body.frame())
            .await
            .unwrap_or_else(|_| panic!("{text:?} in time; read so far: {seen}"))
            .expect("the follow stays open")
            .unwrap();
        if let Some(data) = frame.data_ref() {
            seen.push_str(&String::from_utf8_lossy(data));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resources_lines_are_read_from_its_node_as_a_page_or_a_follow() {
    let scratch = std::env::temp_dir().join(format!("one-sourcelogs-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("sourcelogs")).await;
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
            Some(json!({ "name": format!("sourcelogs-{}", tag()), "kind": "app" })),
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
    let environment = resource["environment_id"].as_str().unwrap();
    let name = format!("one-{}-web-0", tag());
    engine.add_foreign(
        &name,
        &[
            ("ever.managed", "true"),
            ("ever.environment", environment),
            ("ever.resource", resource_id.as_str()),
            ("ever.process", "web"),
            ("ever.replica", "0"),
        ],
    );
    let at = now_ns();
    for (n, text) in ["one", "two", "three"].into_iter().enumerate() {
        engine.write_log_at(&name, text, false, at + n as u64 * 1_000_000);
    }

    // A page: the last two lines, then what comes after a cursor.
    let range = format!("/v1/logs/resources/{resource_id}/range");
    let (status, page) = owner
        .call(Method::GET, &format!("{range}?tail=2&process=web"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(messages(&page), ["two", "three"]);
    assert_eq!(page["cursor"], page["lines"][1]["cursor"]);
    assert_eq!(page["lines"][0]["process"], "web");
    let after_two = page["lines"][0]["cursor"].as_str().unwrap().to_owned();
    let after_three = page["cursor"].as_str().unwrap().to_owned();
    let (_, next) = owner
        .call(Method::GET, &format!("{range}?after={after_two}"), None)
        .await;
    assert_eq!(messages(&next), ["three"]);

    // A follow: a written line arrives as an event whose id is its cursor.
    let follow = format!("/v1/logs/resources/{resource_id}/follow");
    let response = owner
        .send(Method::GET, &format!("{follow}?tail=1"), None, &[])
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut body = response.into_body();
    let mut seen = String::new();
    read_until(&mut body, &mut seen, "three").await;
    engine.write_log_at(&name, "four", false, now_ns());
    read_until(&mut body, &mut seen, "four").await;
    assert!(seen.contains("event: line"), "{seen}");
    assert!(seen.contains(&format!("id: {after_three}")), "{seen}");
    drop(body);

    // A reader resumes after the last event it saw.
    let response = owner
        .send(
            Method::GET,
            &follow,
            None,
            &[("last-event-id", after_three.as_str())],
        )
        .await;
    let mut body = response.into_body();
    let mut resumed = String::new();
    read_until(&mut body, &mut resumed, "four").await;
    assert!(!resumed.contains("three"), "{resumed}");
    drop(body);

    // Someone outside the workspace reads nothing.
    let mut stranger = app.sign_in(&unique("sourcelogs-other")).await;
    let (status, _) = stranger
        .call(Method::GET, &format!("{range}?tail=1"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&scratch);
}
