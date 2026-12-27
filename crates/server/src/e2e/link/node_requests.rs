//! Spec 037 / H16 (decision 21, A-H16-14's storage scan): the edge's access lines a node ships
//! become `request` records of the route's resource. A workspace's records keep the client's /24
//! unless it says otherwise: no full address is stored in `anonymised` mode (a scan of the stored
//! rows), `full` keeps it (the control), `off` keeps none, and each change is audited. Another
//! server's lines for the resource, and lines of a route no workload owns, are not kept.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_node_proto::NodeSinks;
use ever_one_node_proto::frame::{LogBatch, LogLine, Stream};
use ever_one_runner_agent::link::{Handlers, Transport};
use serde_json::{Value, json};

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

/// Now in Unix milliseconds, after any moment handed out before: lines made together keep their
/// order by time (records are read in time order, and two in one millisecond would tie).
fn next_ms() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now =
        u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap();
    let last = LAST
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |last| {
            Some(now.max(last + 1))
        })
        .unwrap_or(now);
    now.max(last + 1)
}

/// An access line as the agent ships it, from `client`.
fn access(route: &str, path: &str, status: u16, client: &str) -> LogLine {
    let at_ms = next_ms();
    LogLine {
        at_ms,
        source: "edge".into(),
        stream: Stream::Stdout,
        text: json!({
            "at_ms": at_ms, "route": route, "host": "shop.test", "method": "GET", "path": path,
            "status": status, "bytes": 512, "duration_ms": 31, "upstream": "10.0.0.2:8080",
            "client": client, "referrer": "news.example", "ua_family": "Firefox",
        })
        .to_string(),
        workload: None,
    }
}

fn batch(lines: Vec<LogLine>) -> LogBatch {
    LogBatch {
        seq: 1,
        dropped: 0,
        lines,
    }
}

/// The resource's request records, oldest first.
async fn records(app: &crate::e2e::App, resource: &str, at_least: usize) -> Vec<Value> {
    let mut rows = Vec::new();
    for _ in 0..crate::e2e::looks(250) {
        rows = sqlx::query_scalar::<_, Value>(
            "SELECT jsonb_build_object('route', route, 'level', level, 'node_id', node_id,
                                       'attributes', attributes)
               FROM p_logs.lines WHERE resource_id = $1 AND source = 'request' ORDER BY ts, id",
        )
        .bind(resource)
        .fetch_all(app.inspect())
        .await
        .unwrap();
        if rows.len() >= at_least {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    rows
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_records_keep_the_client_address_as_the_workspace_says() {
    let scratch = std::env::temp_dir().join(format!("one-noderequests-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("noderequests")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let _node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        None,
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
            Some(json!({ "name": format!("noderequests-{}", tag()), "kind": "app" })),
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
                    "routes": [{ "name": "http", "process": "web", "port": "http", "access_log": "full" }],
                },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let resource_id = resource["id"].as_str().unwrap().to_owned();
    let environment = resource["environment_id"].as_str().unwrap().to_owned();
    let route = format!("{environment}/{resource_id}/http");
    let sinks = app
        .assembled
        .composition
        .host
        .resources()
        .get::<NodeSinks>()
        .unwrap();

    // Anonymised unless the workspace says otherwise.
    let (status, settings) = owner.call(Method::GET, "/v1/observe/settings", None).await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    assert_eq!(settings["client_address"], "anonymised");
    sinks.logs(
        &server_id,
        &batch(vec![
            access(&route, "/users/42", 200, "203.0.113.9"),
            access(&route, "/boom", 503, "203.0.113.9"),
            access("", "/", 404, "203.0.113.9"),
            access("env_01none/res_01none/http", "/", 200, "203.0.113.9"),
        ]),
    );
    // Another server cannot file requests under this resource.
    sinks.logs(
        "srv_01notthisservers00000000",
        &batch(vec![access(&route, "/stolen", 200, "203.0.113.9")]),
    );
    let rows = records(&app, &resource_id, 2).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["route"], "shop.test/users/42");
    assert_eq!(rows[0]["level"], "info");
    assert_eq!(rows[0]["node_id"], server_id.as_str());
    let a = &rows[0]["attributes"];
    assert_eq!(a["method"], "GET");
    assert_eq!(a["path"], "/users/42");
    assert_eq!(a["status"], 200);
    assert_eq!(a["duration_ms"], 31);
    assert_eq!(a["bytes_out"], 512);
    assert_eq!(a["upstream"], "10.0.0.2:8080");
    assert_eq!(a["ua_family"], "Firefox");
    assert_eq!(a["referrer_host"], "news.example");
    assert_eq!(a["client_ip"], "203.0.113.0", "the /24");
    assert_eq!(rows[1]["level"], "error");
    // The storage scan: the full address is nowhere in what was stored.
    let full: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM p_logs.lines l WHERE l::text LIKE '%203.0.113.9%')
              + (SELECT count(*) FROM p_observe.traffic_top t WHERE t::text LIKE '%203.0.113.9%')",
    )
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(full, 0, "no full client address in anonymised mode");

    // The control: `full` keeps the address; only a manager may change it.
    let (status, set) = owner
        .call(
            Method::PUT,
            "/v1/observe/settings",
            Some(json!({ "client_address": "full" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    sinks.logs(
        &server_id,
        &batch(vec![access(&route, "/full", 200, "198.51.100.7")]),
    );
    let rows = records(&app, &resource_id, 3).await;
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[2]["attributes"]["client_ip"], "198.51.100.7");

    // `off` keeps none.
    let (status, _) = owner
        .call(
            Method::PUT,
            "/v1/observe/settings",
            Some(json!({ "client_address": "off" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    sinks.logs(
        &server_id,
        &batch(vec![access(&route, "/off", 200, "192.0.2.44")]),
    );
    let rows = records(&app, &resource_id, 4).await;
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert!(rows[3]["attributes"].get("client_ip").is_none(), "{rows:?}");
    let (status, settings) = owner.call(Method::GET, "/v1/observe/settings", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["client_address"], "off");
    // Each change is audited with the mode before and after.
    let changes: Vec<Value> = sqlx::query_scalar(
        "SELECT data->'client_address' FROM one_audit
          WHERE action = 'observe.settings_changed'
            AND workspace_id = (SELECT workspace_id FROM p_compute.servers WHERE id = $1)
          ORDER BY at, id",
    )
    .bind(&server_id)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        changes,
        [
            json!({ "from": "anonymised", "to": "full" }),
            json!({ "from": "full", "to": "off" }),
        ]
    );
    let (status, _) = owner
        .call(
            Method::PUT,
            "/v1/observe/settings",
            Some(json!({ "client_address": "everything" })),
        )
        .await;
    assert!(status.is_client_error(), "{status}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        records(&app, &resource_id, 4).await.len(),
        4,
        "nothing else was kept"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}
