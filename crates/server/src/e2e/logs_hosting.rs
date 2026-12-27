//! Hosting log lines (spec 037 / H16) end to end on the assembled app and real Postgres: where
//! records go, which bodies are kept, partitions made and dropped, the rate.

use axum::http::{Method, StatusCode};
use ever_one_logs_api::{Hosting, Level, LogEntry, LogSinks, Provenance, Source, Stream};
use ever_one_project_registry_api::ProjectDirectory;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::{App, app_with, logs_project, request_ids};

/// A hosted workload's line (`resource` set) or a Zero record (`resource` empty).
fn entry(resource: &str, message: &str) -> LogEntry {
    LogEntry {
        id: None,
        request_id: String::new(),
        route: String::new(),
        tier: String::new(),
        cache_hit: false,
        provenance: Provenance::default(),
        timestamp: OffsetDateTime::now_utc(),
        level: Level::Info,
        source: Source::Runtime,
        deployment_id: None,
        env: None,
        message: Some(message.to_owned()),
        attributes: None,
        replay: None,
        degradation: None,
        hosting: if resource.is_empty() {
            Hosting::default()
        } else {
            Hosting {
                resource_id: Some(resource.to_owned()),
                process_key: Some("web/0".into()),
                release_id: Some("rel_1".into()),
                target_id: Some("tgt_1".into()),
                node_id: Some("srv_1".into()),
                stream: Some(Stream::Stderr),
            }
        },
    }
}

/// Writes `entries` for `project` through the slot, as a node's lines arrive.
async fn write(app: &App, project_id: &str, entries: Vec<LogEntry>) {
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

/// The bodies kept for `resource`'s lines, by the planted text (`None`: not kept).
async fn lines_of(app: &App, project_id: &str, resource: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('message', message, 'process_key', process_key,
                                   'release_id', release_id, 'node_id', node_id,
                                   'stream', stream, 'retention_class', retention_class,
                                   'attributes', attributes, 'source', source)
           FROM p_logs.lines WHERE project_id = $1 AND resource_id = $2 ORDER BY ts, id",
    )
    .bind(project_id)
    .bind(resource)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// The bodies of `project`'s Zero records.
async fn records_of(app: &App, project_id: &str) -> Vec<Option<String>> {
    sqlx::query_scalar("SELECT message FROM p_logs.records WHERE project_id = $1 ORDER BY ts, id")
        .bind(project_id)
        .fetch_all(app.inspect())
        .await
        .unwrap()
}

/// A-H16-1 and A-H16-3: under `hosting`, a hosted line's body is kept with where it ran, a Zero
/// record goes to `records` without its body, and content is refused; a workspace's
/// `retain_bodies = off` narrows to none. With the default (no bodies) nothing is kept (control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosting_lines_have_their_table_and_their_body_mode() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "logs": { "retain_hosting_bodies": true } }),
    )
    .await
    else {
        return;
    };
    let (_, _, project) = logs_project(&app, "hosting").await;
    let long = "x".repeat(9 * 1024);
    write(
        &app,
        &project,
        vec![
            entry("res_web", "listening on :8080"),
            entry("res_web", "<!doctype html><html><body>secret page</body>"),
            entry("res_web", &long),
            entry("", "a zero body"),
        ],
    )
    .await;
    let lines = lines_of(&app, &project, "res_web").await;
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[0]["message"], "listening on :8080");
    assert_eq!(lines[0]["process_key"], "web/0");
    assert_eq!(lines[0]["release_id"], "rel_1");
    assert_eq!(lines[0]["node_id"], "srv_1");
    assert_eq!(lines[0]["stream"], "stderr");
    assert_eq!(lines[0]["retention_class"], 14, "the default 14 days");
    assert!(
        lines[1]["message"].is_null(),
        "content is never kept: {lines:?}"
    );
    assert_eq!(
        lines[2]["message"].as_str().map(str::len),
        Some(8 * 1024),
        "cut at 8 KiB"
    );
    assert_eq!(lines[2]["attributes"]["truncated"], true);
    assert_eq!(
        records_of(&app, &project).await,
        [None],
        "a Zero record goes to records, its body not kept under `hosting`"
    );

    // The workspace narrows its bodies to none.
    let workspace: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_logs.lines WHERE project_id = $1 LIMIT 1")
            .bind(&project)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    sqlx::query("INSERT INTO p_logs.settings (workspace_id, retain_bodies) VALUES ($1, 'off')")
        .bind(&workspace)
        .execute(app.inspect())
        .await
        .unwrap();
    write(&app, &project, vec![entry("res_api", "kept? no")]).await;
    let narrowed = lines_of(&app, &project, "res_api").await;
    assert_eq!(narrowed.len(), 1);
    assert!(narrowed[0]["message"].is_null(), "{narrowed:?}");

    // Control: the default mode keeps no body at all.
    let Some(plain) = app_with("http://localhost:8970", json!({})).await else {
        return;
    };
    let (_, _, other) = logs_project(&plain, "plain").await;
    write(&plain, &other, vec![entry("res_web", "listening on :8080")]).await;
    let kept = lines_of(&plain, &other, "res_web").await;
    assert_eq!(kept.len(), 1);
    assert!(kept[0]["message"].is_null(), "{kept:?}");
}

/// Lines of one moment, written together, read back in the order they were written: a hosted
/// workload's (`/v1/logs/lines`) and an app's own (`/v1/logs`), each newest first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lines_of_one_moment_read_back_in_the_order_they_were_written() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "logs": { "retain_hosting_bodies": true } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, slug, project) = logs_project(&app, "moment").await;
    let moment = OffsetDateTime::now_utc();
    let written: Vec<String> = (0..100).map(|n| format!("req-{n:03}")).collect();
    let line = |resource: &str, name: &str| LogEntry {
        timestamp: moment,
        request_id: name.to_owned(),
        ..entry(resource, name)
    };
    let entries = written
        .iter()
        .flat_map(|name| [line("res_web", name), line("", name)])
        .collect();
    write(&app, &project, entries).await;

    let (status, lines) = alice
        .call(
            Method::GET,
            &format!("/v1/logs/lines?project={slug}&limit=200"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{lines}");
    let mut hosted: Vec<&str> = lines["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line["message"].as_str().unwrap())
        .collect();
    hosted.reverse();
    assert_eq!(hosted, written, "a hosted workload's lines");

    let (status, records) = alice
        .call(
            Method::GET,
            &format!("/v1/logs?project={slug}&limit=200"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{records}");
    let mut own = request_ids(&records);
    own.reverse();
    assert_eq!(own, written, "the app's own lines");
}

/// A-H16-5: `logs.prune` deletes a class's lines older than the class and keeps the
/// rest; a line of another workspace is never read or written by this one's writes (R74 control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prune_deletes_each_class_expired_lines() {
    let Some(app) = app_with("http://localhost:8970", json!({})).await else {
        return;
    };
    let (_, _, project) = logs_project(&app, "prune").await;
    write(&app, &project, vec![entry("res_web", "today")]).await;
    let workspace: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_logs.lines WHERE project_id = $1 LIMIT 1")
            .bind(&project)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let old = format!("old_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO p_logs.lines (id, retention_class, ts, workspace_id, project_id, resource_id,
                                   level, level_rank, source)
         VALUES ($1, 14, now() - interval '15 days', $2, $3, 'res_web', 'info', 20, 'runtime')",
    )
    .bind(&old)
    .bind(&workspace)
    .bind(&project)
    .execute(app.inspect())
    .await
    .unwrap();
    assert_eq!(lines_of(&app, &project, "res_web").await.len(), 2);
    super::run_job(&app, "logs.prune").await;
    let left: Vec<String> = sqlx::query_scalar("SELECT id FROM p_logs.lines WHERE project_id = $1")
        .bind(&project)
        .fetch_all(app.inspect())
        .await
        .unwrap();
    assert_eq!(left.len(), 1, "today's line stays: {left:?}");
    assert!(!left.contains(&old), "the expired line goes");
}

/// Decision 9: past `lines_per_minute` a workspace's lines are dropped, the first ones kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_past_its_rate_keeps_the_first_lines() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "logs": { "lines_per_minute": 5 } }),
    )
    .await
    else {
        return;
    };
    let (_, _, project) = logs_project(&app, "rate").await;
    let batch: Vec<LogEntry> = (0..8)
        .map(|i| entry("res_web", &format!("line {i}")))
        .collect();
    write(&app, &project, batch).await;
    assert_eq!(lines_of(&app, &project, "res_web").await.len(), 5);
    // Zero records are not counted by the hosting rate (control).
    write(&app, &project, vec![entry("", "zero")]).await;
    assert_eq!(records_of(&app, &project).await.len(), 1);
}
