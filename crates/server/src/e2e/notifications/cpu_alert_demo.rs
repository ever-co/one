//! Spec 038 / H17 (A-H17-11), scenario 1: an H16 CPU alert, from its rule's evaluation every 30 s,
//! reaches a Slack-shaped incoming webhook through H17 within 6 minutes of the stress, and its
//! resolution follows in green.
//!
//! Like H16's own e2e, the rule is evaluated here at chosen instants (the e2e app has no program
//! worker), over minutes written half an hour back; H17's router and delivery run as a worker
//! runs them.

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_metrics_api::batch::minute_of;
use ever_one_metrics_api::{Aggregate, MetricBatch, MetricSample, Unlimited};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::super::observe_alerts::{step, store};
use super::super::{App, E2E_SEAL_KEYS, app_with, unique};
use super::{channel, settle, team};

/// What a Slack-shaped incoming webhook received: each message's JSON body.
type Posted = Arc<Mutex<Vec<Value>>>;

/// A Slack-shaped incoming webhook (`POST /services/T…/B…/…`): records each message's JSON body
/// and answers `ok`, as Slack does.
async fn slack_fixture() -> (String, Posted) {
    let got: Posted = Arc::default();
    let shared = Arc::clone(&got);
    let app = axum::Router::new().route(
        "/services/{*hook}",
        axum::routing::post(move |Json(body): Json<Value>| {
            let shared = Arc::clone(&shared);
            async move {
                shared.lock().unwrap().push(body);
                "ok"
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://127.0.0.1:{port}/services/T0/B0/demo"), got)
}

/// One minute of a resource's `proc_cpu_percent`, labelled with its project and environment as
/// the agent labels a replica's series.
async fn cpu_of(
    app: &App,
    ws: WorkspaceId,
    scope: (&str, &str, &str),
    at: OffsetDateTime,
    percent: f64,
) {
    let (project, environment, resource) = scope;
    let batch = MetricBatch {
        node: Some("srv_m2".into()),
        at,
        samples: vec![MetricSample {
            workspace: ws,
            name: "proc_cpu_percent".into(),
            labels: [
                ("project".to_owned(), project.to_owned()),
                ("environment".to_owned(), environment.to_owned()),
                ("resource".to_owned(), resource.to_owned()),
            ]
            .into(),
            value: Aggregate {
                avg: percent,
                min: percent,
                max: percent,
                last: percent,
                count: 6,
            },
        }],
    };
    store(app)
        .get()
        .unwrap()
        .write(&batch, &Unlimited)
        .await
        .unwrap();
}

/// Routes and sends until `posted` holds `n` messages; how long it took.
async fn until_posted(app: &App, posted: &Posted, n: usize) -> std::time::Duration {
    let started = std::time::Instant::now();
    while posted.lock().unwrap().len() < n && started.elapsed() < crate::e2e::GIVE_UP {
        app.drain_consumer("notifications.router").await;
        app.drain_jobs().await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    started.elapsed()
}

/// A-H17-11, scenario 1: a team's Slack channel and its rule "alerts, warning and up, project shop,
/// production"; H16's rule `avg(proc_cpu_percent) > 80 over 5m` on the project, by resource; ten
/// quiet minutes, then a stress on the production replica and on its staging twin. Evaluated every
/// 30 s as `observe.alerts_evaluate` runs (on the test's clock, a minute read once it has ended),
/// the alert fires within 6 minutes of the stress; H17 routes it and sends it to the Slack-shaped
/// fixture (on the wall clock, with the idle waits of the worker's consumer and job loops added).
/// The message carries the resource and the value, in the severity's colour, with the button to the
/// console; the staging twin's alert stays off the channel; when the stress stops a green
/// resolution follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "the demo, from the stress to the resolution"
)]
async fn a_cpu_alert_reaches_slack_within_six_minutes() {
    let Some(app) = app_with("http://localhost:8971", json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("cpu-alert-demo")).await;
    let workspace = team(&mut owner).await;
    let ws: WorkspaceId = workspace.parse().unwrap();
    let id = |prefix: &str| format!("{prefix}_{}", ulid::Ulid::new().to_string().to_lowercase());
    let (shop, production, staging) = (id("prj"), id("env"), id("env"));
    let (web, web_staging) = (id("res"), id("res"));

    // The admin's Slack channel (its webhook URL sealed, as the channel action stores it) and
    // the rule that sends the project's production alerts to it.
    let (hook, posted) = slack_fixture().await;
    let channels = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_notify_api::NotifyChannels>()
        .unwrap();
    let slack = channels.get("slack").unwrap();
    let split =
        ever_one_plugin_notifications::secrets::split(slack.as_ref(), &json!({ "url": hook }))
            .unwrap();
    let ops = channel(&app, &workspace, "slack", split.config.clone()).await;
    let keys = ever_one_crypto::Sealer::from_spec(E2E_SEAL_KEYS).unwrap();
    let mut conn = app.inspect().acquire().await.unwrap();
    ever_one_plugin_notifications::secrets::store(&mut conn, &keys, &ops, &split.secrets)
        .await
        .unwrap();
    drop(conn);
    sqlx::query(
        "INSERT INTO p_notifications.rules (id, workspace_id, name, scope, match, channel_ids)
         VALUES ($1, $2, 'shop production alerts', $3, $4, $5)",
    )
    .bind(id("nrl"))
    .bind(&workspace)
    .bind(json!({ "projects": [shop], "environments": [production] }))
    .bind(json!({ "categories": ["alerts"], "min_severity": "warning" }))
    .bind(vec![ops])
    .execute(app.inspect())
    .await
    .unwrap();

    // H16's rule.
    let (status, made) = owner
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(json!({
                "name": "web CPU", "kind": "metric", "severity": "warning",
                "scope": { "project": shop },
                "expr": { "series": "proc_cpu_percent", "op": ">", "threshold": 80,
                          "window_s": 300, "by": ["project", "environment", "resource"] },
                "for_s": 0, "resolve_for_s": 60,
                "summary": "CPU of {resource} at {value} %",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");

    // Ten quiet minutes, half an hour back (no other test's minutes in the windows); the stress
    // starts at `stress`.
    let stress = minute_of(OffsetDateTime::now_utc()) - Duration::minutes(30);
    let replicas = [
        (shop.as_str(), production.as_str(), web.as_str()),
        (shop.as_str(), staging.as_str(), web_staging.as_str()),
    ];
    for m in 1..=10 {
        for replica in replicas {
            cpu_of(&app, ws, replica, stress - Duration::minutes(m), 10.0).await;
        }
    }
    let mut written = 0;
    let mut fired_at = None;
    for k in 0..=12 {
        let at = stress + Duration::seconds(5 + 30 * k);
        while stress + Duration::minutes(written + 1) <= at {
            for replica in replicas {
                cpu_of(&app, ws, replica, stress + Duration::minutes(written), 97.0).await;
            }
            written += 1;
        }
        let events = step(&app, ws, at).await;
        if events.iter().any(|e| e == "alert.firing") {
            fired_at = Some(at);
            break;
        }
    }
    let fired_at = fired_at.expect("the alert fires within 6 minutes of the stress");
    let h16 = fired_at - stress;

    // H17: the router's pass and the delivery's job, as a worker runs them; each loop waits up to
    // 250 ms when it finds nothing to do.
    let h17 = until_posted(&app, &posted, 1).await + std::time::Duration::from_millis(500);
    let end_to_end = h16 + h17;
    eprintln!(
        "CPU alert demo: the alert fired {h16} after the stress began (evaluated every 30 s), \
         H17 delivered it {h17:?} later: {end_to_end} end to end"
    );
    assert!(end_to_end <= Duration::minutes(6), "{end_to_end}");

    settle(&app, &workspace).await;
    let got = posted.lock().unwrap().clone();
    assert_eq!(got.len(), 1, "the staging twin stays off: {got:#?}");
    let message = &got[0]["attachments"][0];
    assert_eq!(message["color"], "#f79009", "{message}");
    let text = message["blocks"].to_string();
    assert_eq!(message["blocks"][0]["text"]["text"], "web CPU is firing");
    assert!(text.contains(&format!("CPU of {web} at 97 %")), "{text}");
    assert!(text.contains("*Value*\\n97"), "{text}");
    let button = &message["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "actions")
        .unwrap()["elements"][0];
    assert!(
        button["text"]["text"]
            .as_str()
            .unwrap()
            .starts_with("View in "),
        "{button}"
    );
    assert!(
        button["url"].as_str().unwrap().ends_with("/alerts"),
        "{button}"
    );

    // H17 groups a family's notices within a minute of each other (its decision 22), and this
    // test's events are written seconds apart: the firing's notice is moved back to the clock's.
    sqlx::query(
        "UPDATE p_notifications.notices SET occurred_at = occurred_at - interval '4 minutes'
          WHERE workspace_id = $1 AND event_type = 'alert.firing'",
    )
    .bind(&workspace)
    .execute(app.inspect())
    .await
    .unwrap();

    // The stress stops: one quiet minute takes the average under 80, and it resolves 60 s on.
    let mut resolved = false;
    for k in 1..=8 {
        let at = fired_at + Duration::seconds(30 * k);
        while stress + Duration::minutes(written + 1) <= at {
            for replica in replicas {
                cpu_of(&app, ws, replica, stress + Duration::minutes(written), 10.0).await;
            }
            written += 1;
        }
        if step(&app, ws, at)
            .await
            .iter()
            .any(|e| e == "alert.resolved")
        {
            resolved = true;
            break;
        }
    }
    assert!(resolved, "the alert resolves once the stress stops");
    until_posted(&app, &posted, 2).await;
    settle(&app, &workspace).await;
    let got = posted.lock().unwrap().clone();
    assert_eq!(got.len(), 2, "{got:#?}");
    let message = &got[1]["attachments"][0];
    assert_eq!(message["color"], "#12b76a", "green: {message}");
    assert_eq!(message["blocks"][0]["text"]["text"], "web CPU resolved");
}
