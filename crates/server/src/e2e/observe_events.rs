//! Spec 037 / H16 (A-H16-13, the events already emitted): the timeline takes a workspace's events
//! from the outbox in order (a deploy started, an alert firing, variables changed, a rollback),
//! keeps each kind's allow-listed fields only (a planted field proves the filter), takes an event
//! once however often it is delivered, tells each new row as `observe.event`, and pages and filters
//! by resource and kind.

use axum::http::{Method, StatusCode};
use ever_one_core::PendingEvent;
use serde_json::{Value, json};

use super::notifications::team;
use super::{App, app_with, unique};

async fn emit(app: &App, events: &[PendingEvent]) {
    let mut tx = app.inspect().begin().await.unwrap();
    for e in events {
        ever_one_db::OutboxWriter::append(&mut tx, e).await.unwrap();
    }
    tx.commit().await.unwrap();
}

fn kinds(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["kind"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "scenario 6's whole sequence")]
async fn the_timeline_keeps_a_workspaces_events_in_order_with_their_allowed_fields() {
    let Some(app) = app_with("http://localhost:8970", json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("events")).await;
    let workspace = team(&mut owner).await;
    // Scenario 6 as the outbox carries it today, one event per transaction so the order is
    // the outbox's.
    let sequence = [
        PendingEvent::new(
            format!("deployments:{workspace}"),
            "deployment.started",
            json!({ "id": "dep_1", "resource_id": "res_web", "project_id": "prj_1",
                    "environment_id": "env_prod", "status": "running",
                    "planted": "a field no allow-list names" }),
        ),
        PendingEvent::new(
            format!("observe:{workspace}"),
            "alert.firing",
            json!({ "workspace_id": workspace, "rule": "Memory", "severity": "critical",
                    "resource": "res_web", "summary": "web at 97 %" }),
        ),
        PendingEvent::new(
            format!("secrets:{workspace}"),
            "variables.changed",
            json!({ "names": ["FEATURE_X"], "scope": "environment", "change": "updated",
                    "resource_id": "res_web", "value": "never kept" }),
        ),
        PendingEvent::new(
            format!("deployments:{workspace}"),
            "deployment.rolled_back",
            json!({ "id": "dep_2", "resource_id": "res_web", "status": "rolled_back" }),
        ),
        // Not in the catalogue: it never reaches the timeline.
        PendingEvent::new(
            format!("deployments:{workspace}"),
            "deployment.queued",
            json!({ "id": "dep_3", "resource_id": "res_web" }),
        ),
    ];
    for e in &sequence {
        emit(&app, std::slice::from_ref(e)).await;
    }
    app.drain_consumer("observe.events").await;

    let (status, page) = owner
        .call(Method::GET, "/v1/observe/events?resource=res_web", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    // Newest first: scenario 6 read backwards.
    assert_eq!(
        kinds(&page),
        [
            "deployment.rolled_back",
            "variables.changed",
            "alert.firing",
            "deployment.started"
        ]
    );
    let started = &page["items"][3];
    assert_eq!(started["title"], "Deploy started");
    assert_eq!(started["severity"], "info");
    assert_eq!(started["source"], "deployments");
    assert_eq!(started["project"], "prj_1");
    assert_eq!(started["environment"], "env_prod");
    assert_eq!(
        started["detail"],
        json!({ "id": "dep_1", "status": "running" })
    );
    assert_eq!(page["items"][2]["severity"], "critical");
    assert_eq!(page["items"][2]["title"], "Memory is firing");
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT detail::text FROM p_observe.events WHERE workspace_id = $1")
            .bind(&workspace)
            .fetch_all(app.inspect())
            .await
            .unwrap();
    assert!(
        stored
            .iter()
            .all(|d| !d.contains("planted") && !d.contains("never kept")),
        "{stored:?}"
    );

    // Each new row is told on the workspace's topic; a second delivery keeps nothing twice.
    let told: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE topic = $1 AND event_type = 'observe.event'",
    )
    .bind(format!("observe:{workspace}"))
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(told, 4);
    let first_id: String = sqlx::query_scalar(
        "SELECT id FROM one_outbox WHERE topic = $1 AND event_type = 'deployment.started'",
    )
    .bind(format!("deployments:{workspace}"))
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let again: ever_one_core::Event = serde_json::from_value(json!({
        "id": first_id, "seq": 1, "topic": format!("deployments:{workspace}"),
        "type": "deployment.started", "ts": "2026-12-01T10:00:00Z",
        "data": { "id": "dep_1", "resource_id": "res_web" },
    }))
    .unwrap();
    ever_one_plugin_observe::events::keep(app.inspect(), &again)
        .await
        .unwrap();
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_observe.events WHERE workspace_id = $1")
            .bind(&workspace)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(rows, 4, "an event is kept once");

    // Filters and pages: deploys only, two at a time.
    let (_, deploys) = owner
        .call(Method::GET, "/v1/observe/events?kind=deployment.", None)
        .await;
    assert_eq!(
        kinds(&deploys),
        ["deployment.rolled_back", "deployment.started"]
    );
    let (_, first) = owner
        .call(
            Method::GET,
            "/v1/observe/events?resource=res_web&limit=2",
            None,
        )
        .await;
    assert_eq!(
        kinds(&first),
        ["deployment.rolled_back", "variables.changed"]
    );
    let next = first["next"].as_str().unwrap().to_owned();
    let (_, second) = owner
        .call(
            Method::GET,
            &format!("/v1/observe/events?resource=res_web&limit=2&before={next}"),
            None,
        )
        .await;
    assert_eq!(kinds(&second), ["alert.firing", "deployment.started"]);
    let (status, _) = owner
        .call(Method::GET, "/v1/observe/events?severity=loud", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The same page through the action (the CLI's `call`, MCP and the assistant's tool).
    let (status, called) = owner
        .call(
            Method::POST,
            "/v1/actions/observe.events.list",
            Some(json!({ "input": { "resource": "res_web", "kind": "deployment." } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{called}");
    let through = called.get("output").unwrap_or(&called);
    assert_eq!(
        kinds(through),
        ["deployment.rolled_back", "deployment.started"]
    );

    // Another workspace sees none of it.
    let mut stranger = app.sign_in(&unique("events-other")).await;
    team(&mut stranger).await;
    let (_, theirs) = stranger.call(Method::GET, "/v1/observe/events", None).await;
    assert!(kinds(&theirs).is_empty(), "{theirs}");
}
