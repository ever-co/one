//! Spec 037 / H16 (A-H16-12, One's vantage point): uptime checks against local fixtures on a
//! loopback installation. A failing check goes down after its threshold, opens an incident and
//! emits `uptime.down`, and comes back up with `uptime.up`; a heartbeat passes while it beats; a
//! check of a private address is refused; the list shows the uptime the incidents leave. An
//! `uptime` alert rule fires while its check is down.
//!
//! The probe is driven here at chosen instants (the e2e app has no program worker), as
//! `observe.uptime_probe` drives it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_plugin_observe::uptime::probe::Probe;
use ever_one_plugin_observe::uptime::{claim, record, rounds};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::notifications::team;
use super::{App, app_with, unique};

/// A fixture that answers 200 while `up` holds and 503 otherwise.
async fn fixture(up: Arc<AtomicBool>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let up = up.clone();
            tokio::spawn(async move {
                let mut ask = [0u8; 2048];
                let _ = stream.read(&mut ask).await;
                let (status, body) = if up.load(Ordering::SeqCst) {
                    ("200 OK", "healthy")
                } else {
                    ("503 Service Unavailable", "")
                };
                let text = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(text.as_bytes()).await;
            });
        }
    });
    port
}

/// Claims `ws`'s checks due at `at`, runs them from One and records the rounds, as one step of
/// `observe.uptime_probe` does; the events' types, in order.
async fn step(app: &App, ws: WorkspaceId, at: OffsetDateTime) -> Vec<String> {
    let pool = app.inspect();
    let checks = claim(pool, ws, at, true).await.unwrap();
    let probe = Probe {
        loopback: true,
        sealer: None,
        nodes: None,
    };
    let rounds = rounds(&probe, &checks, at).await;
    let mut tx = pool.begin().await.unwrap();
    let mut events = Vec::new();
    for (check, round) in checks.iter().zip(&rounds) {
        for e in record::record(&mut tx, check, round, at).await.unwrap() {
            ever_one_db::OutboxWriter::append(&mut tx, &e)
                .await
                .unwrap();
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
#[allow(
    clippy::too_many_lines,
    reason = "one check's whole life, and its neighbours"
)]
async fn a_check_goes_down_after_its_threshold_and_comes_back_with_its_incident() {
    let Some(app) = app_with("http://localhost:8970", json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("uptime")).await;
    let workspace = team(&mut owner).await;
    let ws: WorkspaceId = workspace.parse().unwrap();
    let healthy = Arc::new(AtomicBool::new(true));
    let steady = fixture(healthy.clone()).await;
    let flaky_up = Arc::new(AtomicBool::new(false));
    let flaky = fixture(flaky_up.clone()).await;

    let body = |name: &str, kind: &str, config: Value| {
        json!({
            "name": name, "kind": kind, "config": config,
            "interval_s": 30, "timeout_s": 5, "failure_threshold": 2,
        })
    };
    for (name, port) in [("steady", steady), ("flaky", flaky)] {
        let (status, made) = owner
            .call(
                Method::POST,
                "/v1/observe/uptime",
                Some(body(
                    name,
                    "http",
                    json!({ "url": format!("http://127.0.0.1:{port}/health"), "contains": "healthy" }),
                )),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        assert_eq!(made["state"], "unknown");
    }
    // Checks from One reach public addresses only.
    let (status, refused) = owner
        .call(
            Method::POST,
            "/v1/observe/uptime",
            Some(body(
                "private",
                "http",
                json!({ "url": "https://10.20.30.40/" }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, beat) = owner
        .call(
            Method::POST,
            "/v1/observe/uptime",
            Some(body("cron", "heartbeat", json!({}))),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{beat}");
    let path = beat["heartbeat_path"].as_str().unwrap().to_owned();
    // The token is the only credential, and it is shown once.
    let mut anyone = app.client();
    let (status, _) = anyone.call(Method::POST, &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = anyone
        .call(Method::POST, "/v1/observe/heartbeat/not-a-token", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, read) = owner
        .call(
            Method::GET,
            &format!("/v1/observe/uptime/{}", beat["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert!(read.get("heartbeat_token").is_none(), "{read}");
    assert!(read["last_beat_at"].is_string(), "{read}");

    // The rounds run five minutes back, so the incident sits inside the uptime windows read now.
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(5);
    sqlx::query(
        "UPDATE p_observe.uptime_checks SET next_run_at = $2, created_at = $2 - interval '1 minute'
          WHERE workspace_id = $1",
    )
    .bind(&workspace)
    .bind(t0)
    .execute(app.inspect())
    .await
    .unwrap();

    // Round 1: steady and the heartbeat come up quietly; flaky fails once (below its threshold).
    assert_eq!(step(&app, ws, t0).await, [] as [String; 0]);
    let (_, list) = owner.call(Method::GET, "/v1/observe/uptime", None).await;
    assert_eq!(by_name(&list, "steady")["state"], "up", "{list}");
    assert_eq!(by_name(&list, "cron")["state"], "up", "{list}");
    assert_eq!(by_name(&list, "flaky")["state"], "unknown", "{list}");
    assert_eq!(by_name(&list, "flaky")["failures"], 1);
    // Nothing is due before its interval.
    assert_eq!(
        step(&app, ws, t0 + Duration::seconds(10)).await,
        [] as [String; 0]
    );
    assert_eq!(
        claim(app.inspect(), ws, t0 + Duration::seconds(10), true)
            .await
            .unwrap()
            .len(),
        0
    );

    // Round 2: flaky fails again, goes down and opens an incident.
    let t1 = t0 + Duration::seconds(30);
    assert_eq!(step(&app, ws, t1).await, ["uptime.down"]);
    let (_, list) = owner.call(Method::GET, "/v1/observe/uptime", None).await;
    let down = by_name(&list, "flaky");
    assert_eq!(down["state"], "down", "{list}");
    assert_eq!(
        down["last_result"]["vantages"]["one"]["error"],
        "status 503, not 200-399"
    );
    let flaky_id = down["id"].as_str().unwrap().to_owned();

    // Round 3: it answers again; the incident closes with `uptime.up`.
    flaky_up.store(true, Ordering::SeqCst);
    let t2 = t1 + Duration::seconds(30);
    assert_eq!(step(&app, ws, t2).await, ["uptime.up"]);
    let (status, incidents) = owner
        .call(
            Method::GET,
            &format!("/v1/observe/uptime/{flaky_id}/incidents"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{incidents}");
    let items = incidents["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{incidents}");
    assert!(items[0]["ended_at"].is_string());
    assert!(
        items[0]["cause"]
            .as_str()
            .unwrap()
            .starts_with("one: status 503"),
        "{incidents}"
    );
    // The outbox has both, on the workspace's topic, with the allow-listed fields.
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM one_outbox WHERE topic = $1 AND event_type LIKE 'uptime.%'
          ORDER BY seq",
    )
    .bind(format!("observe:{workspace}"))
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(kinds, ["uptime.down", "uptime.up"]);

    // Its uptime is below 100 % for the minute it was down; steady's is whole.
    let (_, list) = owner.call(Method::GET, "/v1/observe/uptime", None).await;
    assert_eq!(by_name(&list, "steady")["uptime"]["24h"], 100.0, "{list}");
    let flaky_24h = by_name(&list, "flaky")["uptime"]["24h"].as_f64().unwrap();
    assert!(flaky_24h < 100.0, "{list}");

    // A run now answers its round and writes nothing.
    let (status, now) = owner
        .call(
            Method::POST,
            &format!("/v1/observe/uptime/{flaky_id}/run"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{now}");
    assert_eq!(now["ok"], true);
    healthy.store(false, Ordering::SeqCst);
}

/// An `uptime` alert rule fires while its check is down and resolves once it is up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uptime_rule_fires_while_its_check_is_down() {
    let Some(app) = app_with("http://localhost:8970", json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("uptimerule")).await;
    let workspace = team(&mut owner).await;
    let ws: WorkspaceId = workspace.parse().unwrap();
    let up = Arc::new(AtomicBool::new(false));
    let port = fixture(up.clone()).await;
    let (status, check) = owner
        .call(
            Method::POST,
            "/v1/observe/uptime",
            Some(json!({
                "name": "api", "kind": "http", "failure_threshold": 1, "interval_s": 30,
                "timeout_s": 5, "config": { "url": format!("http://127.0.0.1:{port}/") },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{check}");
    let check_id = check["id"].as_str().unwrap().to_owned();
    let (status, rule) = owner
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(json!({
                "name": "api down", "kind": "uptime", "severity": "critical",
                "expr": { "check": check_id }, "for_s": 0, "resolve_for_s": 0,
                "summary": "{check} is down",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{rule}");

    let t0 = OffsetDateTime::now_utc();
    assert_eq!(step(&app, ws, t0).await, ["uptime.down"]);
    let fired = super::observe_alerts::step(&app, ws, t0).await;
    assert!(fired.contains(&"alert.firing".to_owned()), "{fired:?}");
    let (_, alerts) = owner.call(Method::GET, "/v1/observe/alerts", None).await;
    let first = &alerts["items"][0];
    assert_eq!(first["rule"], "api down", "{alerts}");
    assert_eq!(first["labels"]["check"], "api");
    assert_eq!(first["labels"]["check_id"], check_id.as_str());

    up.store(true, Ordering::SeqCst);
    let t1 = t0 + Duration::seconds(30);
    assert_eq!(step(&app, ws, t1).await, ["uptime.up"]);
    let resolved = super::observe_alerts::step(&app, ws, t1).await;
    assert!(
        resolved.contains(&"alert.resolved".to_owned()),
        "{resolved:?}"
    );
}
