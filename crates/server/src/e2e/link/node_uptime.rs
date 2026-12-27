//! Spec 037 / H16 (A-H16-12's control): a check of the workspace's private network runs at a node's
//! agent through `probe.run`. A fixture on another loopback address stands for that network: One
//! refuses a check of it at its own vantage point, a node reaches it. A node of another workspace
//! is refused as a vantage point, and a round whose node is offline decides nothing.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_plugin_observe::uptime::probe::Probe;
use ever_one_plugin_observe::uptime::{claim, record, rounds};
use ever_one_runner_agent::link::{Handlers, Transport};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{agent_with, base, link_mode, served_app, server, unique};

/// A fixture on 127.0.0.2 that answers 200 while `up` holds and 503 otherwise.
async fn private_fixture(up: Arc<AtomicBool>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let up = up.clone();
            tokio::spawn(async move {
                let mut ask = [0u8; 2048];
                let _ = stream.read(&mut ask).await;
                let status = if up.load(Ordering::SeqCst) {
                    "200 OK"
                } else {
                    "503 Service Unavailable"
                };
                let text =
                    format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                let _ = stream.write_all(text.as_bytes()).await;
            });
        }
    });
    port
}

/// One step of the probe program at `at`: the checks' states after it, by name.
async fn step(
    app: &crate::e2e::App,
    ws: ever_one_core::WorkspaceId,
    at: OffsetDateTime,
) -> Vec<String> {
    let pool = app.inspect();
    let checks = claim(pool, ws, at, true).await.unwrap();
    let probe = Probe {
        loopback: true,
        sealer: None,
        nodes: app
            .assembled
            .composition
            .host
            .resources()
            .get::<TargetDirectory>(),
    };
    let rounds = rounds(&probe, &checks, at).await;
    let mut tx = pool.begin().await.unwrap();
    let mut events = Vec::new();
    for (check, round) in checks.iter().zip(&rounds) {
        for e in record::record(&mut tx, check, round, at).await.unwrap() {
            events.push(e.event_type);
        }
    }
    tx.commit().await.unwrap();
    events
}

fn by_name<'a>(list: &'a Value, name: &str) -> &'a Value {
    list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or(&Value::Null)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one vantage point's whole contract")]
async fn a_node_runs_a_check_of_the_workspaces_private_network() {
    let scratch = std::env::temp_dir().join(format!("one-nodeuptime-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("nodeuptime")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        None,
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
    let target: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let ws: ever_one_core::WorkspaceId = sqlx::query_scalar::<_, String>(
        "SELECT workspace_id FROM p_compute.targets WHERE server_id = $1",
    )
    .bind(&server_id)
    .fetch_one(app.inspect())
    .await
    .unwrap()
    .parse()
    .unwrap();
    let up = Arc::new(AtomicBool::new(false));
    let port = private_fixture(up.clone()).await;
    let url = format!("http://127.0.0.2:{port}/health");
    let body = |name: &str, vantages: Value| {
        json!({
            "name": name, "kind": "http", "config": { "url": url }, "vantages": vantages,
            "interval_s": 30, "timeout_s": 5, "failure_threshold": 1,
        })
    };

    // One refuses the private address at its own vantage point; a node may reach it.
    let (status, refused) = owner
        .call(
            Method::POST,
            "/v1/observe/uptime",
            Some(body("from one", json!(["one"]))),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, bad) = owner
        .call(
            Method::POST,
            "/v1/observe/uptime",
            Some(body("elsewhere", json!(["tgt_01notthisworkspacesnode00"]))),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    let (status, made) = owner
        .call(
            Method::POST,
            "/v1/observe/uptime",
            Some(body("inside", json!([target]))),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");

    // Down at the node (503), then up: the node voted both times.
    let t0 = OffsetDateTime::now_utc();
    assert_eq!(step(&app, ws, t0).await, ["uptime.down"]);
    up.store(true, Ordering::SeqCst);
    let t1 = t0 + Duration::seconds(30);
    assert_eq!(step(&app, ws, t1).await, ["uptime.up"]);
    let (_, list) = owner.call(Method::GET, "/v1/observe/uptime", None).await;
    let inside = by_name(&list, "inside");
    assert_eq!(inside["state"], "up", "{list}");
    assert_eq!(
        inside["last_result"]["vantages"][&target]["ok"], true,
        "{list}"
    );

    // With the node's agent stopped (its link offline), a round none answered decides nothing,
    // even with the service failing: the state and the failures stay, and the result says why.
    node.stop().await;
    link_mode(&mut owner, &server_id, "offline", 10).await;
    up.store(false, Ordering::SeqCst);
    assert!(
        step(&app, ws, t1 + Duration::seconds(30)).await.is_empty(),
        "a silent round decides nothing"
    );
    let (_, list) = owner.call(Method::GET, "/v1/observe/uptime", None).await;
    let inside = by_name(&list, "inside");
    assert_eq!(inside["state"], "up", "{list}");
    assert_eq!(inside["failures"], 0, "{list}");
    assert!(inside["last_result"]["ok"].is_null(), "{list}");
    assert!(
        inside["last_result"]["vantages"][&target]["silent"].is_string(),
        "{list}"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}
