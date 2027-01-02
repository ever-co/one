//! Spec 037 / H16 (A-H16-11): an alert rule pends, fires after its `for`, reaches a channel through
//! H17, is acknowledged and resolves after its `resolve_for`; a silence keeps the state and quiets
//! the notice; the default rules are made once and are disabled, not deleted. A `log` rule counts a
//! workspace's stored lines per group, and words only where bodies are kept.
//!
//! The rules are evaluated here at chosen instants (the e2e app has no program worker), over
//! minutes written half an hour back, so no other test's minutes are in their windows.

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_logs_api::count::LogCounts;
use ever_one_logs_api::{Hosting, Level, LogEntry, LogSinks, Provenance, Source, Stream};
use ever_one_metrics_api::batch::minute_of;
use ever_one_metrics_api::{Aggregate, MetricBatch, MetricSample, MetricsStores, Unlimited};
use ever_one_plugin_notify_fake::FakeChannel;
use ever_one_plugin_observe::alerts::evaluate::{evaluate, rules};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::notifications::{channel, rule, settle, team};
use super::{App, app_with, logs_project, unique};

pub(super) fn store(app: &App) -> MetricsStores {
    app.assembled
        .composition
        .host
        .resources()
        .get::<MetricsStores>()
        .unwrap()
}

/// Writes one minute of `resource`'s CPU at `percent`.
async fn cpu(app: &App, ws: WorkspaceId, resource: &str, at: OffsetDateTime, percent: f64) {
    let batch = MetricBatch {
        node: Some("srv_alerts".into()),
        at,
        samples: vec![MetricSample {
            workspace: ws,
            name: "proc_cpu_percent".into(),
            labels: [("resource".to_owned(), resource.to_owned())].into(),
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

/// Evaluates `ws`'s enabled rules at `at` and commits their states and events, as one step of
/// `observe.alerts_evaluate` does; the events' types, a silenced one as `silenced:<state>`.
pub(super) async fn step(app: &App, ws: WorkspaceId, at: OffsetDateTime) -> Vec<String> {
    let pool = app.inspect();
    let rules = rules(pool, ws).await.unwrap();
    let store = store(app).get().unwrap();
    let counts = app
        .assembled
        .composition
        .host
        .resources()
        .get::<LogCounts>()
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let events = evaluate(pool, &mut tx, (store.as_ref(), &counts), ws, &rules, at)
        .await
        .unwrap();
    for e in &events {
        ever_one_db::OutboxWriter::append(&mut tx, e).await.unwrap();
    }
    tx.commit().await.unwrap();
    events
        .iter()
        .map(|e| match e.event_type.as_str() {
            kind if e.data["silenced"] == true => {
                format!("silenced:{}", e.data["state"].as_str().unwrap_or(kind))
            }
            other => other.to_owned(),
        })
        .collect()
}

fn alerts_of(body: &Value) -> Vec<Value> {
    body["items"].as_array().cloned().unwrap_or_default()
}

/// A-H16-11: CPU above 80 % pends, fires after 60 s, reaches the fake channel, is acknowledged, and
/// resolves 60 s after it drops; the channel hears the firing and the resolution once each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one alert's whole life")]
async fn a_cpu_alert_pends_fires_reaches_the_channel_and_resolves() {
    let Some(app) = app_with("http://localhost:8970", json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("alerts")).await;
    let workspace = team(&mut owner).await;
    let ws: WorkspaceId = workspace.parse().unwrap();
    let label = format!("alerts-{}", ulid::Ulid::new().to_string().to_lowercase());
    let fake = channel(&app, &workspace, "fake", json!({ "label": label })).await;
    rule(
        &app,
        &workspace,
        json!({ "events": ["alert.firing", "alert.resolved"] }),
        &[&fake],
    )
    .await;

    let (status, made) = owner
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(json!({
                "name": "web CPU", "kind": "metric", "severity": "critical",
                "scope": { "resource": "res_web" },
                "expr": { "series": "proc_cpu_percent", "op": ">", "threshold": 80,
                          "resolve_threshold": 70, "window_s": 120, "by": ["resource"] },
                "for_s": 60, "resolve_for_s": 60, "labels": { "team": "web" },
                "summary": "CPU of {resource} at {value} %",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let rule_id = made["id"].as_str().unwrap().to_owned();
    let (status, bad) = owner
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(json!({ "name": "logs", "kind": "log", "severity": "info", "expr": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");

    // The stress: two minutes at 95 %, half an hour back.
    let base = minute_of(OffsetDateTime::now_utc()) - Duration::minutes(30);
    for m in [2, 1] {
        cpu(&app, ws, "res_web", base - Duration::minutes(m), 95.0).await;
        cpu(&app, ws, "res_other", base - Duration::minutes(m), 99.0).await;
    }
    let t0 = base + Duration::seconds(5);
    assert_eq!(step(&app, ws, t0).await, ["alert.pending"]);
    assert_eq!(
        step(&app, ws, t0 + Duration::seconds(30)).await,
        [] as [String; 0]
    );
    assert_eq!(
        step(&app, ws, t0 + Duration::seconds(60)).await,
        ["alert.firing"]
    );
    let (status, firing) = owner.call(Method::GET, "/v1/observe/alerts", None).await;
    assert_eq!(status, StatusCode::OK, "{firing}");
    let firing = alerts_of(&firing);
    assert_eq!(firing.len(), 1, "only res_web is in scope: {firing:?}");
    assert_eq!(firing[0]["state"], "firing");
    assert_eq!(firing[0]["value"], 95.0);
    assert_eq!(firing[0]["labels"], json!({ "resource": "res_web" }));
    let hash = firing[0]["labels_hash"].as_str().unwrap().to_owned();

    // H17 delivers it, once, at the rule's severity.
    app.drain_consumers().await;
    settle(&app, &workspace).await;
    let got = FakeChannel::shared().received_by(&label);
    assert_eq!(got.len(), 1, "{got:#?}");
    assert_eq!(got[0].payload.body["event_type"], "alert.firing");
    assert_eq!(got[0].payload.body["title"], "web CPU is firing");
    assert_eq!(got[0].payload.body["severity"], "critical");
    assert_eq!(got[0].payload.body["summary"], "CPU of res_web at 95 %");

    // Acknowledged: the state says by whom.
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/observe/alerts/{rule_id}/{hash}/ack"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (_, acked) = owner.call(Method::GET, "/v1/observe/alerts", None).await;
    assert!(alerts_of(&acked)[0]["acked_by"].is_string(), "{acked}");

    // The test route reads the group without touching it.
    let (status, tested) = owner
        .call(
            Method::POST,
            &format!("/v1/observe/alerts/rules/{rule_id}/test"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tested}");

    // The test's clock puts the resolution four minutes after the firing, but both events are
    // written seconds apart; H17 groups a family's notices within a minute of each other (its
    // decision 22), so the firing's notice is moved back to when this alert fired.
    sqlx::query(
        "UPDATE p_notifications.notices SET occurred_at = occurred_at - interval '4 minutes'
          WHERE workspace_id = $1 AND event_type = 'alert.firing'",
    )
    .bind(&workspace)
    .execute(app.inspect())
    .await
    .unwrap();

    // The stress stops: 75 % is under the threshold but over the resolve threshold (hysteresis),
    // then 10 %; it resolves 60 s after the clear began.
    cpu(&app, ws, "res_web", base, 75.0).await;
    cpu(&app, ws, "res_web", base + Duration::minutes(1), 75.0).await;
    let t1 = base + Duration::minutes(2) + Duration::seconds(5);
    assert!(step(&app, ws, t1).await.is_empty(), "75 % is not clear");
    cpu(&app, ws, "res_web", base + Duration::minutes(2), 10.0).await;
    cpu(&app, ws, "res_web", base + Duration::minutes(3), 10.0).await;
    let t2 = base + Duration::minutes(4) + Duration::seconds(5);
    assert_eq!(step(&app, ws, t2).await, [] as [String; 0]);
    assert_eq!(
        step(&app, ws, t2 + Duration::seconds(60)).await,
        ["alert.resolved"]
    );
    let (_, resolved) = owner.call(Method::GET, "/v1/observe/alerts", None).await;
    let resolved = alerts_of(&resolved);
    assert_eq!(resolved[0]["state"], "resolved");
    assert!(
        resolved[0]["acked_by"].is_null(),
        "an ack ends with its alert"
    );
    app.drain_consumers().await;
    settle(&app, &workspace).await;
    let got = FakeChannel::shared().received_by(&label);
    assert_eq!(got.len(), 2, "{got:#?}");
    assert_eq!(got[1].payload.body["event_type"], "alert.resolved");
}

/// A silence keeps the state and quiets the notice (and the resolution of what it quieted);
/// the default rules are made once, and are disabled rather than deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "the defaults, then one silenced alert"
)]
async fn a_silence_keeps_the_state_and_the_defaults_are_made_once() {
    let Some(app) = app_with("http://localhost:8970", json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("silences")).await;
    let workspace = team(&mut owner).await;
    let ws: WorkspaceId = workspace.parse().unwrap();
    let label = format!("silenced-{}", ulid::Ulid::new().to_string().to_lowercase());
    let fake = channel(&app, &workspace, "fake", json!({ "label": label })).await;
    rule(
        &app,
        &workspace,
        json!({ "events": ["alert.firing", "alert.resolved"] }),
        &[&fake],
    )
    .await;

    // The defaults, made by the first listing and not again.
    let (status, listed) = owner
        .call(Method::GET, "/v1/observe/alerts/rules", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let builtins: Vec<Value> = alerts_of(&listed)
        .into_iter()
        .filter(|r| r["builtin"].is_string())
        .collect();
    assert_eq!(builtins.len(), 7, "{listed}");
    let (_, again) = owner
        .call(Method::GET, "/v1/observe/alerts/rules", None)
        .await;
    assert_eq!(alerts_of(&again).len(), 7);
    let disk = builtins
        .iter()
        .find(|r| r["builtin"] == "node_disk_warning")
        .unwrap();
    let id = disk["id"].as_str().unwrap();
    let (status, body) = owner
        .call(
            Method::DELETE,
            &format!("/v1/observe/alerts/rules/{id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let mut off = disk.clone();
    for key in ["id", "builtin", "updated_at"] {
        off.as_object_mut().unwrap().remove(key);
    }
    off["enabled"] = json!(false);
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/observe/alerts/rules/{id}"),
            Some(off),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["builtin"], "node_disk_warning");

    // A heartbeat-like absence rule, silenced.
    let (status, made) = owner
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(json!({
                "name": "worker quiet", "kind": "absence", "severity": "warning",
                "scope": { "resource": "res_quiet" }, "for_s": 0,
                "expr": { "series": "proc_cpu_percent", "window_s": 120 },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let until = OffsetDateTime::now_utc() + Duration::hours(1);
    let (status, silence) = owner
        .call(
            Method::POST,
            "/v1/observe/silences",
            Some(json!({
                "matchers": [{ "label": "rule", "value": "worker quiet" }],
                "starts_at": (OffsetDateTime::now_utc() - Duration::hours(2))
                    .format(&time::format_description::well_known::Rfc3339).unwrap(),
                "ends_at": until.format(&time::format_description::well_known::Rfc3339).unwrap(),
                "reason": "maintenance",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{silence}");
    let (status, refused) = owner
        .call(
            Method::POST,
            "/v1/observe/silences",
            Some(json!({ "matchers": [], "ends_at": "2020-01-01T00:00:00Z", "reason": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    // No minute of res_quiet: it fires at once, silenced, and the state shows it.
    let base = minute_of(OffsetDateTime::now_utc()) - Duration::minutes(30);
    assert_eq!(
        step(&app, ws, base + Duration::seconds(5)).await,
        ["silenced:firing"]
    );
    let (_, listed) = owner.call(Method::GET, "/v1/observe/alerts", None).await;
    let shown = alerts_of(&listed);
    assert_eq!(shown.len(), 1, "{listed}");
    assert_eq!(shown[0]["state"], "firing");

    // The silence ends; a minute arrives; the resolution of an untold firing is not told either.
    let sid = silence["id"].as_str().unwrap();
    let (status, _) = owner
        .call(Method::DELETE, &format!("/v1/observe/silences/{sid}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    cpu(&app, ws, "res_quiet", base, 5.0).await;
    let t1 = base + Duration::minutes(1) + Duration::seconds(5);
    assert_eq!(step(&app, ws, t1).await, [] as [String; 0]);
    assert_eq!(
        step(&app, ws, t1 + Duration::seconds(60)).await,
        ["silenced:resolved"]
    );
    app.drain_consumers().await;
    settle(&app, &workspace).await;
    assert_eq!(
        FakeChannel::shared().received_by(&label),
        [] as [ever_one_plugin_notify_fake::Received; 0]
    );
}

/// A stored hosting line of `resource` at `level`, `ago_s` seconds back.
fn line(resource: &str, level: Level, message: &str, ago_s: i64) -> LogEntry {
    LogEntry {
        id: None,
        request_id: String::new(),
        route: String::new(),
        tier: String::new(),
        cache_hit: false,
        provenance: Provenance::default(),
        timestamp: OffsetDateTime::now_utc() - Duration::seconds(ago_s),
        level,
        source: Source::Runtime,
        deployment_id: None,
        env: None,
        message: Some(message.to_owned()),
        attributes: None,
        replay: None,
        degradation: None,
        hosting: Hosting {
            resource_id: Some(resource.to_owned()),
            process_key: Some("web/0".into()),
            release_id: None,
            target_id: Some("tgt_1".into()),
            node_id: Some("srv_1".into()),
            stream: Some(Stream::Stderr),
        },
    }
}

/// A `log` rule body named `name` over `scope`.
fn log_rule(name: &str, scope: Value, expr: Value) -> Value {
    let mut body = json!({
        "name": name, "kind": "log", "severity": "warning", "for_s": 0,
        "summary": "{value} errors on {resource}",
    });
    body["scope"] = scope;
    body["expr"] = expr;
    body
}

/// A `log` rule counts the workspace's matching lines over its window per group and fires for the
/// group past its threshold; a rule's words are refused once the workspace keeps no bodies, its
/// fields are not, and its scope has no other labels.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one rule kind's whole contract")]
async fn a_log_rule_counts_lines_per_group_and_words_only_where_bodies_are_kept() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "logs": { "retain_hosting_bodies": true } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, _, project_id) = logs_project(&app, "logrule").await;
    let resources = app.assembled.composition.host.resources();
    let project = resources
        .get::<ever_one_project_registry_api::ProjectDirectory>()
        .unwrap()
        .by_id(&project_id)
        .await
        .unwrap();
    let ws = project.workspace;
    let entries = vec![
        line("res_a", Level::Error, "upstream timeout", 90),
        line("res_a", Level::Error, "upstream timeout", 60),
        line("res_a", Level::Error, "upstream timeout", 30),
        line("res_a", Level::Info, "served", 20),
        line("res_b", Level::Error, "disk full", 30),
        // Outside the window: not counted.
        line("res_b", Level::Error, "disk full", 900),
        line("res_b", Level::Error, "disk full", 901),
    ];
    resources
        .get::<LogSinks>()
        .unwrap()
        .write(ws, &project, entries)
        .await
        .unwrap();

    let (status, errors) = alice
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(log_rule(
                "errors",
                json!({ "project": project_id }),
                json!({ "q": "level>=error", "op": ">=", "threshold": 3, "by": ["resource"] }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{errors}");
    let (status, words) = alice
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(log_rule(
                "timeouts",
                json!({ "project": project_id, "resource": "res_a" }),
                json!({ "q": "timeout", "op": ">", "threshold": 10 }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{words}");
    let (status, bad) = alice
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(log_rule(
                "bad",
                json!({}),
                json!({ "q": "level:loud", "op": ">", "threshold": 1 }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");

    // The words rule counts the three timeouts and holds under its threshold.
    let (status, tested) = alice
        .call(
            Method::POST,
            &format!(
                "/v1/observe/alerts/rules/{}/test",
                words["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tested}");
    assert_eq!(
        tested["groups"],
        json!([{ "labels": {}, "value": 3.0, "holds": false }])
    );

    let events = step(&app, ws, OffsetDateTime::now_utc()).await;
    assert!(events.contains(&"alert.firing".to_owned()), "{events:?}");
    let (status, alerts) = alice.call(Method::GET, "/v1/observe/alerts", None).await;
    assert_eq!(status, StatusCode::OK, "{alerts}");
    let alerts = alerts_of(&alerts);
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0]["rule"], "errors");
    assert_eq!(alerts[0]["state"], "firing");
    assert_eq!(alerts[0]["labels"]["resource"], "res_a");
    assert_eq!(alerts[0]["value"], 3.0);

    // Once the workspace keeps no bodies, words are refused and fields are not.
    sqlx::query(
        "INSERT INTO p_logs.settings (workspace_id, retain_bodies) VALUES ($1, 'off')
         ON CONFLICT (workspace_id) DO UPDATE SET retain_bodies = 'off'",
    )
    .bind(ws.to_string())
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(log_rule(
                "words",
                json!({}),
                json!({ "q": "timeout", "op": ">", "threshold": 1 }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("keeps no log bodies"),
        "{refused}"
    );
    let (status, fields) = alice
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(log_rule(
                "fields",
                json!({}),
                json!({ "q": "level:error process:web", "op": ">", "threshold": 100 }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{fields}");
    let (status, labelled) = alice
        .call(
            Method::POST,
            "/v1/observe/alerts/rules",
            Some(log_rule(
                "labelled",
                json!({ "labels": { "mount": "/" } }),
                json!({ "q": "level:error", "op": ">", "threshold": 1 }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{labelled}");
}
