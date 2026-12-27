//! Spec 037 / H16 (A-H16-19 with the remote-write export): an export pushes each settled minute to
//! a remote-write receiver with the series' labels; a receiver outage resumes with the first minute
//! it missed and no minute is pushed twice once taken. The scrape endpoint answers an
//! `observe:read` key with every series' newest minute.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_metrics_api::batch::minute_of;
use ever_one_metrics_api::{Aggregate, MetricBatch, MetricSample, MetricsStores, Unlimited};
use ever_one_plugin_metrics_prom::remote_write::{Series, decode};
use serde_json::json;
use time::OffsetDateTime;

use super::{App, app_with, unique};

/// What the receiver took: each request's authorization and series.
type Seen = Arc<Mutex<Vec<(String, Vec<Series>)>>>;

/// A remote-write receiver answering 503 while `down` holds.
async fn receiver(down: Arc<AtomicBool>) -> (String, Seen) {
    let seen: Seen = Arc::default();
    let kept = seen.clone();
    let app = axum::Router::new().route(
        "/api/v1/write",
        axum::routing::post(move |headers: HeaderMap, body: Bytes| {
            let (kept, down) = (kept.clone(), down.clone());
            async move {
                if down.load(Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE;
                }
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                kept.lock()
                    .unwrap()
                    .push((auth, decode::body(&body).unwrap_or_default()));
                StatusCode::NO_CONTENT
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://{address}/api/v1/write"), seen)
}

/// Runs the export's due pushes (the e2e app has no program worker).
async fn drive(app: &App, export: &str) {
    let engine = app.jobs.programs.clone().expect("the program engine");
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM one_program
          WHERE kind = 'observe.export' AND subject = $1 AND ended_at IS NULL",
    )
    .bind(export)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    for id in ids {
        let _ = engine
            .run_program(&ever_one_programs::ProgramId::parse(&id).unwrap())
            .await;
    }
}

async fn cursor(app: &App, export: &str) -> (Option<OffsetDateTime>, Option<OffsetDateTime>) {
    sqlx::query_as("SELECT last_pushed_bucket, failing_since FROM p_observe.exports WHERE id = $1")
        .bind(export)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

fn minutes(ws: WorkspaceId, at: OffsetDateTime, i: f64) -> MetricBatch {
    let sample = |name: &str, labels: &[(&str, &str)], avg: f64| MetricSample {
        workspace: ws,
        name: name.into(),
        labels: labels
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        value: Aggregate {
            avg,
            min: avg - 1.0,
            max: avg + 1.0,
            last: avg,
            count: 6,
        },
    };
    MetricBatch {
        node: Some("srv_exports".into()),
        at,
        samples: vec![
            sample(
                "proc_cpu_percent",
                &[("resource", "res_exported")],
                10.0 + i,
            ),
            sample("node_load1", &[("node", "srv_exports")], 1.0 + i),
        ],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_export_pushes_each_minute_once_and_resumes_after_an_outage() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "metrics-prom": { "allow_private": true } }),
    )
    .await
    else {
        return;
    };
    let mut owner = app.sign_in(&unique("exports")).await;
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Exports {}", unique("t")) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let ws: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let store = app
        .assembled
        .composition
        .host
        .resources()
        .get::<MetricsStores>()
        .unwrap();
    // The newest settled minute, and three before it.
    let newest = minute_of(OffsetDateTime::now_utc()) - time::Duration::minutes(2);
    let written: Vec<OffsetDateTime> = (0..4)
        .map(|i| newest - time::Duration::minutes(3 - i))
        .collect();
    for (i, at) in written.iter().enumerate() {
        #[allow(clippy::cast_precision_loss, reason = "four minutes")]
        store
            .write(&minutes(ws, *at, i as f64), &Unlimited)
            .await
            .unwrap();
    }

    let down = Arc::new(AtomicBool::new(true));
    let (url, seen) = receiver(down.clone()).await;
    let (status, export) = owner
        .call(
            Method::POST,
            "/v1/observe/exports",
            Some(json!({
                "name": "team prometheus", "kind": "prometheus-remote-write",
                "config": { "url": url, "auth": "bearer" }, "secret": "tok-e2e",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{export}");
    assert_eq!(export["has_secret"], true);
    assert!(!export.to_string().contains("tok-e2e"), "{export}");
    let id = export["id"].as_str().unwrap().to_owned();
    // As if it had pushed up to the minute before the first written one.
    sqlx::query("UPDATE p_observe.exports SET last_pushed_bucket = $2 WHERE id = $1")
        .bind(&id)
        .bind(written[0] - time::Duration::minutes(1))
        .execute(app.inspect())
        .await
        .unwrap();

    // The receiver is down: nothing moves, the export is failing.
    super::run_job(&app, "observe.exports").await;
    drive(&app, &id).await;
    let (last, failing) = cursor(&app, &id).await;
    assert_eq!(last, Some(written[0] - time::Duration::minutes(1)));
    assert!(failing.is_some());
    assert!(seen.lock().unwrap().is_empty());

    // Back up: every missed minute arrives once, in order.
    down.store(false, Ordering::SeqCst);
    for _ in 0..super::looks(250) {
        if cursor(&app, &id).await.0 >= Some(newest) {
            break;
        }
        drive(&app, &id).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (last, failing) = cursor(&app, &id).await;
    assert!(
        last >= Some(newest) && failing.is_none(),
        "{last:?} {failing:?}"
    );
    let seen = seen.lock().unwrap().clone();
    assert!(seen.iter().all(|(auth, _)| auth == "Bearer tok-e2e"));
    let mut cpu: BTreeMap<i64, Vec<(String, f64)>> = BTreeMap::new();
    for (_, series) in &seen {
        for s in series {
            if s.labels["__name__"] == "proc_cpu_percent" {
                for (at, v) in &s.samples {
                    cpu.entry(*at)
                        .or_default()
                        .push((s.labels["resource"].clone(), *v));
                }
            }
        }
    }
    let want: BTreeMap<i64, Vec<(String, f64)>> = written
        .iter()
        .enumerate()
        .map(|(i, at)| {
            #[allow(clippy::cast_precision_loss, reason = "four minutes")]
            let v = 10.0 + i as f64;
            (
                at.unix_timestamp() * 1_000,
                vec![("res_exported".to_owned(), v)],
            )
        })
        .collect();
    assert_eq!(cpu, want, "each minute once, with its resource");
    assert!(seen.iter().any(|(_, series)| {
        series
            .iter()
            .any(|s| s.labels["__name__"] == "node_load1_max")
    }));

    // The scrape endpoint: an `observe:read` key reads every series' newest minute.
    let (status, issued) = owner
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "scrape", "scopes": ["observe:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut scraper = app.client();
    scraper.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    let (status, headers, body) = scraper
        .call_raw(Method::GET, "/v1/observe/prometheus", None)
        .await;
    let text = String::from_utf8(body).unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    let at = newest.unix_timestamp() * 1_000;
    assert!(
        text.contains(&format!(
            "proc_cpu_percent{{resource=\"res_exported\"}} 13 {at}"
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!("node_load1{{node=\"srv_exports\"}} 4 {at}")),
        "{text}"
    );
    // Without the key's permission, nothing.
    let (status, _) = app
        .client()
        .call(Method::GET, "/v1/observe/prometheus", None)
        .await;
    assert!(
        status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
        "{status}"
    );
}
