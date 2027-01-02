//! Spec 037 / H16 (A-H16-7 with the fake drain): a durable drain delivers every stored line once
//! and in order, filters apply, a best-effort drain is fed from ingest, and a drain that has failed
//! for 24 h is paused with an event, then resumed where it stopped.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_logs_api::{Hosting, Level, LogEntry, LogSinks, Provenance, Source, Stream};
use ever_one_plugin_drain_fake::{Failing, FakeDrain};
use ever_one_project_registry_api::ProjectDirectory;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::{App, app_with, logs_project};

fn entry(level: Level, message: &str) -> LogEntry {
    LogEntry {
        id: None,
        request_id: String::new(),
        route: String::new(),
        tier: String::new(),
        cache_hit: false,
        provenance: Provenance::default(),
        timestamp: OffsetDateTime::now_utc(),
        level,
        source: Source::Runtime,
        deployment_id: None,
        env: None,
        message: Some(message.to_owned()),
        attributes: None,
        replay: None,
        degradation: None,
        hosting: Hosting {
            resource_id: Some("res_drained".into()),
            process_key: Some("web/0".into()),
            release_id: None,
            target_id: None,
            node_id: Some("srv_1".into()),
            stream: Some(Stream::Stdout),
        },
    }
}

/// Writes lines as one batch, all of one moment: the store keeps the order they are written in.
async fn write(app: &App, project_id: &str, mut entries: Vec<LogEntry>) {
    if let Some(first) = entries.first().map(|e| e.timestamp) {
        for e in &mut entries {
            e.timestamp = first;
        }
    }
    let resources = app.assembled.composition.host.resources();
    let project = resources
        .get::<ProjectDirectory>()
        .unwrap()
        .by_id(project_id)
        .await
        .unwrap();
    resources
        .get::<LogSinks>()
        .unwrap()
        .write(project.workspace, &project, entries)
        .await
        .unwrap();
}

/// Starts the deliveries once everything written by now can be read: a drain waits for every older
/// transaction, and the tests share the database with each other's writers.
async fn tick(app: &App) {
    super::wait_for_the_horizon(app.inspect()).await;
    super::run_job(app, "logs.drains").await;
}

/// Runs this test's due drain deliveries (the e2e app has no program worker).
async fn drive(app: &App, drains: &[String]) {
    let engine = app.jobs.programs.clone().expect("the program engine");
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM one_program
          WHERE kind = 'logs.drains.deliver' AND subject = ANY($1) AND ended_at IS NULL",
    )
    .bind(drains)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    for id in ids {
        let _ = engine
            .run_program(&ever_one_programs::ProgramId::parse(&id).unwrap())
            .await;
    }
}

/// Drives the deliveries until `name` holds `n` records (30 s at most).
async fn received(app: &App, drains: &[String], name: &str, n: usize) -> Vec<String> {
    let fake = FakeDrain::installed();
    for _ in 0..super::looks(250) {
        if fake.records(name).len() >= n {
            break;
        }
        drive(app, drains).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    fake.records(name)
        .into_iter()
        .map(|r| r.message.unwrap_or_default())
        .collect()
}

async fn drain_view(app: &App, id: &str) -> (Option<String>, Option<String>) {
    sqlx::query_as::<_, (Option<OffsetDateTime>, Option<OffsetDateTime>)>(
        "SELECT failing_since, paused_at FROM p_logs.drains WHERE id = $1",
    )
    .bind(id)
    .fetch_one(app.inspect())
    .await
    .map(|(f, p)| (f.map(|t| t.to_string()), p.map(|t| t.to_string())))
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_durable_drain_delivers_every_line_once_and_pauses_after_a_day_of_failures() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "logs": { "retain_hosting_bodies": true }, "drain-fake": { "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, _, project) = logs_project(&app, "drains").await;
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let (all, errors, live) = (
        format!("all-{tag}"),
        format!("errors-{tag}"),
        format!("live-{tag}"),
    );
    let mut create = async |body: Value| {
        let (status, drain) = alice
            .call(Method::POST, "/v1/logs/drains", Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{drain}");
        drain["id"].as_str().unwrap().to_owned()
    };
    let all_id = create(
        json!({ "name": "all", "kind": "fake", "config": { "name": all },
        "labels": ["project", "resource", "process"] }),
    )
    .await;
    let errors_id = create(
        json!({ "name": "errors", "kind": "fake", "config": { "name": errors },
        "filters": { "min_level": "error" } }),
    )
    .await;
    create(
        json!({ "name": "live", "kind": "fake", "config": { "name": live },
        "mode": "best_effort" }),
    )
    .await;
    let ids = vec![all_id.clone(), errors_id];
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/logs/drains",
            Some(json!({ "name": "all", "kind": "fake", "config": { "name": "x" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "a name is taken once");
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/logs/drains",
            Some(json!({ "name": "nowhere", "kind": "carrier-pigeon", "config": {} })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown kind is refused"
    );

    let levels = [
        Level::Info,
        Level::Error,
        Level::Info,
        Level::Error,
        Level::Info,
    ];
    write(
        &app,
        &project,
        levels
            .iter()
            .enumerate()
            .map(|(n, l)| entry(*l, &format!("line {n}")))
            .collect(),
    )
    .await;
    tick(&app).await;
    let got = received(&app, &ids, &all, 5).await;
    assert_eq!(
        got,
        ["line 0", "line 1", "line 2", "line 3", "line 4"],
        "in order, once"
    );
    assert_eq!(
        received(&app, &ids, &errors, 2).await,
        ["line 1", "line 3"],
        "the filter applies"
    );
    assert_eq!(
        received(&app, &ids, &live, 5).await.len(),
        5,
        "fed from ingest"
    );
    let first = &FakeDrain::installed().records(&all)[0];
    assert_eq!(first.labels["project"], project);
    assert_eq!(first.labels["resource"], "res_drained");
    assert_eq!(first.labels["process"], "web");
    assert!(
        !first.labels.contains_key("node"),
        "only the labels asked for"
    );

    // A failing destination is retried, then paused after a day of failures.
    let fake = FakeDrain::installed();
    fake.fail(&all, Some(Failing::Transient));
    write(&app, &project, vec![entry(Level::Info, "line 5")]).await;
    tick(&app).await;
    for _ in 0..super::looks(250) {
        if drain_view(&app, &all_id).await.0.is_some() {
            break;
        }
        drive(&app, &ids).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        drain_view(&app, &all_id).await.0.is_some(),
        "the failure is recorded"
    );
    sqlx::query(
        "UPDATE p_logs.drains SET failing_since = now() - interval '25 hours' WHERE id = $1",
    )
    .bind(&all_id)
    .execute(app.inspect())
    .await
    .unwrap();
    for _ in 0..super::looks(250) {
        if drain_view(&app, &all_id).await.1.is_some() {
            break;
        }
        drive(&app, &ids).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(drain_view(&app, &all_id).await.1.is_some(), "paused");
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox
          WHERE event_type = 'logs.drain_paused' AND data->>'drain' = $1",
    )
    .bind(&all_id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(events, 1);

    // Resumed, it delivers what it missed, from where it stopped.
    fake.fail(&all, None);
    let (status, _) = alice
        .call(
            Method::POST,
            &format!("/v1/logs/drains/{all_id}/resume"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    tick(&app).await;
    let got = received(&app, &ids, &all, 6).await;
    assert_eq!(got.len(), 6, "{got:?}");
    assert_eq!(got[5], "line 5");
    let (status, list) = alice.call(Method::GET, "/v1/logs/drains", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let listed = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == all_id.as_str())
        .unwrap();
    assert_eq!(listed["delivered"], 6);
    assert!(listed["paused_at"].is_null());
}

/// An HTTP drain keeps its signing secret sealed (never in `config`), delivers NDJSON to the
/// endpoint, and signs it so a Standard Webhooks library verifies it; its test answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_http_drain_keeps_its_secret_sealed_and_signs_what_it_sends() {
    use std::sync::{Arc, Mutex};

    use axum::http::HeaderMap;

    type Seen = Arc<Mutex<Vec<(HeaderMap, String)>>>;

    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "logs": { "retain_hosting_bodies": true }, "drain-http": { "allow_private": true } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, _, project) = logs_project(&app, "httpdrain").await;
    let seen: Seen = Arc::default();
    let kept = seen.clone();
    let receiver = axum::Router::new().route(
        "/in",
        axum::routing::post(move |headers: HeaderMap, body: String| {
            let kept = kept.clone();
            async move {
                kept.lock().unwrap().push((headers, body));
                StatusCode::NO_CONTENT
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/in", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, receiver).await.unwrap() });
    let secret = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
    let (status, drain) = alice
        .call(
            Method::POST,
            "/v1/logs/drains",
            Some(json!({ "name": "http", "kind": "http",
                "config": { "url": url, "secret": secret, "gzip": false } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{drain}");
    let id = drain["id"].as_str().unwrap().to_owned();
    assert!(
        !drain.to_string().contains("whsec_"),
        "never shown: {drain}"
    );
    let (config, sealed): (String, Option<String>) =
        sqlx::query_as("SELECT config::text, secrets_sealed FROM p_logs.drains WHERE id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(!config.contains("whsec_"), "not in config: {config}");
    assert!(
        sealed.is_some_and(|s| !s.contains("whsec_")),
        "sealed apart"
    );

    write(
        &app,
        &project,
        vec![entry(Level::Info, "first"), entry(Level::Error, "second")],
    )
    .await;
    tick(&app).await;
    let ids = vec![id.clone()];
    for _ in 0..super::looks(250) {
        if !seen.lock().unwrap().is_empty() {
            break;
        }
        drive(&app, &ids).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (headers, body) = seen.lock().unwrap().first().cloned().expect("a delivery");
    let messages: Vec<String> = body
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["message"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(messages, ["first", "second"]);
    let webhook_id = headers["webhook-id"].to_str().unwrap();
    let timestamp: i64 = headers["webhook-timestamp"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        headers["webhook-signature"].to_str().unwrap(),
        ever_one_plugin_drain_http::signature(secret, webhook_id, timestamp, &body).unwrap()
    );
    let (status, test) = alice
        .call(Method::POST, &format!("/v1/logs/drains/{id}/test"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{test}");
    assert_eq!(test["ok"], true, "{test}");
}

/// A line of `at`, as a batch of its own.
async fn write_at(app: &App, project_id: &str, at: OffsetDateTime, message: &str) {
    let mut line = entry(Level::Info, message);
    line.timestamp = at;
    write(app, project_id, vec![line]).await;
}

/// An app, its project and a durable drain of it: the drain's id and its destination.
async fn drained(team: &str) -> Option<(App, String, String, String)> {
    let app = app_with(
        "http://localhost:8970",
        json!({ "logs": { "retain_hosting_bodies": true }, "drain-fake": { "enabled": true } }),
    )
    .await?;
    let (mut alice, _, project) = logs_project(&app, team).await;
    let to = format!("{team}-{}", ulid::Ulid::new().to_string().to_lowercase());
    let (status, drain) = alice
        .call(
            Method::POST,
            "/v1/logs/drains",
            Some(json!({ "name": team, "kind": "fake", "config": { "name": to } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{drain}");
    let id = drain["id"].as_str().unwrap().to_owned();
    Some((app, project, id, to))
}

/// Two servers rarely send their output in step: a line may be stored after a later one was
/// delivered. The drain still delivers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_durable_drain_delivers_a_line_stored_after_a_later_one() {
    let Some((app, project, id, to)) = drained("drainlate").await else {
        return;
    };
    let ids = vec![id];
    let now = OffsetDateTime::now_utc();
    write_at(&app, &project, now, "first").await;
    tick(&app).await;
    assert_eq!(received(&app, &ids, &to, 1).await, ["first"]);

    write_at(&app, &project, now - Duration::from_secs(2), "older").await;
    write_at(&app, &project, OffsetDateTime::now_utc(), "newer").await;
    tick(&app).await;
    assert_eq!(
        received(&app, &ids, &to, 3).await,
        ["first", "older", "newer"],
        "each once, in the order they were stored"
    );
}

/// A server whose clock is an hour ahead does not silence the others for that hour.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_durable_drain_delivers_past_a_line_from_a_clock_an_hour_ahead() {
    let Some((app, project, id, to)) = drained("drainahead").await else {
        return;
    };
    let ids = vec![id];
    let ahead = OffsetDateTime::now_utc() + Duration::from_hours(1);
    write_at(&app, &project, ahead, "ahead").await;
    tick(&app).await;
    assert_eq!(received(&app, &ids, &to, 1).await, ["ahead"]);

    write_at(&app, &project, OffsetDateTime::now_utc(), "second").await;
    write_at(&app, &project, OffsetDateTime::now_utc(), "third").await;
    tick(&app).await;
    assert_eq!(
        received(&app, &ids, &to, 3).await,
        ["ahead", "second", "third"],
        "the lines of now are not behind the one ahead"
    );
}

/// Servers store lines at the same time, each in a transaction of its own, and the first to start
/// may be the last to commit. The drain waits for it instead of moving past its lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_durable_drain_delivers_a_line_whose_transaction_commits_last() {
    let Some((app, project, id, to)) = drained("drainslow").await else {
        return;
    };
    let ids = vec![id.clone()];
    let mut slow = app.inspect().begin().await.unwrap();
    sqlx::query(
        "INSERT INTO p_logs.lines (id, retention_class, ts, workspace_id, project_id, resource_id,
                                   level, level_rank, source, message)
         SELECT $1, 14, now(), workspace_id, $2, 'res_drained', 'info', 20, 'runtime', 'slow'
           FROM p_logs.drains WHERE id = $3",
    )
    .bind(ulid::Ulid::new().to_string().to_lowercase())
    .bind(&project)
    .bind(&id)
    .execute(&mut *slow)
    .await
    .unwrap();
    write_at(&app, &project, OffsetDateTime::now_utc(), "quick").await;
    super::run_job(&app, "logs.drains").await;
    drive(&app, &ids).await;
    slow.commit().await.unwrap();

    tick(&app).await;
    assert_eq!(
        received(&app, &ids, &to, 2).await,
        ["slow", "quick"],
        "each once, in the order they were stored"
    );
}

/// A send may end inside a stored batch, whose lines share a transaction: the next one goes on
/// from that line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_durable_drain_splits_a_stored_batch_without_losing_its_place() {
    let Some((app, project, id, to)) = drained("drainsplit").await else {
        return;
    };
    let messages: Vec<String> = (0..1_001).map(|n| format!("line {n}")).collect();
    let (first, batches) = messages.split_first().unwrap();
    write_at(&app, &project, OffsetDateTime::now_utc(), first).await;
    for batch in batches.chunks(500) {
        let lines = batch.iter().map(|m| entry(Level::Info, m)).collect();
        write(&app, &project, lines).await;
    }
    tick(&app).await;
    assert_eq!(
        received(&app, &[id], &to, messages.len()).await,
        messages,
        "every line once, in order"
    );
    let sends: Vec<usize> = FakeDrain::installed()
        .batches(&to)
        .iter()
        .map(Vec::len)
        .collect();
    assert_eq!(sends, [500, 500, 1]);
}

/// A drain from before lines kept their storing order goes on from the time it had reached: what
/// it sent is not sent again, what waited is sent, and so is what was stored since, late or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_from_before_the_storing_order_carries_on_where_it_was() {
    let Some((app, project, id, to)) = drained("drainold").await else {
        return;
    };
    let start = OffsetDateTime::now_utc() - Duration::from_mins(1);
    let after = |s: u64| start + Duration::from_secs(s);
    write_at(&app, &project, start, "sent").await;
    write_at(&app, &project, after(10), "last sent").await;
    write_at(&app, &project, after(20), "waiting").await;
    sqlx::query("UPDATE p_logs.lines SET xid = NULL WHERE project_id = $1")
        .bind(&project)
        .execute(app.inspect())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE p_logs.drains d SET last_xid = NULL, cursor_ts = l.ts, cursor_id = l.id
           FROM p_logs.lines l
          WHERE d.id = $1 AND l.project_id = $2 AND l.message = 'last sent'",
    )
    .bind(&id)
    .bind(&project)
    .execute(app.inspect())
    .await
    .unwrap();

    write_at(&app, &project, after(5), "late").await;
    write_at(&app, &project, after(30), "new").await;
    tick(&app).await;
    let ids = vec![id.clone()];
    assert_eq!(
        received(&app, &ids, &to, 3).await,
        ["waiting", "late", "new"]
    );
    write_at(&app, &project, after(1), "later still").await;
    tick(&app).await;
    assert_eq!(
        received(&app, &ids, &to, 4).await,
        ["waiting", "late", "new", "later still"]
    );

    // An earlier version of the server reads only this: the latest time sent, never an earlier one.
    let reached: String = sqlx::query_scalar(
        "SELECT l.message FROM p_logs.drains d JOIN p_logs.lines l
                ON l.project_id = $2 AND (l.ts, l.id) = (d.cursor_ts, d.cursor_id)
          WHERE d.id = $1",
    )
    .bind(&id)
    .bind(&project)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(reached, "new");
}

/// In a database restored from a dump new transactions sort behind a drain's position, so no new
/// line would ever reach it: the drain says so instead of looking caught up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_ahead_of_its_database_says_so() {
    let Some((app, project, id, to)) = drained("drainahead2").await else {
        return;
    };
    sqlx::query("UPDATE p_logs.drains SET last_xid = '9000000000000000000' WHERE id = $1")
        .bind(&id)
        .execute(app.inspect())
        .await
        .unwrap();
    write_at(&app, &project, OffsetDateTime::now_utc(), "unseen").await;
    tick(&app).await;
    let ids = vec![id.clone()];
    for _ in 0..super::looks(250) {
        if drain_view(&app, &id).await.0.is_some() {
            break;
        }
        drive(&app, &ids).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let error: Option<String> =
        sqlx::query_scalar("SELECT last_error FROM p_logs.drains WHERE id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(
        error.is_some_and(|e| e.contains("ahead of the database")),
        "the failure is recorded"
    );
    assert_eq!(
        FakeDrain::installed().records(&to),
        [] as [ever_one_logs_api::drain::DrainRecord; 0]
    );
}
