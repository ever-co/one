//! Scheduled jobs' rows and history end to end (spec 040 / H19): a standalone `job` resource rolled
//! out on the fake target gets its row from its current release (`jobs.sync`), and what its target
//! reports of each attempt (through the platform's `JobReports` slot, as a node's arrive) becomes
//! one run row per run key: moved forward only, a report sent twice kept once, its events sent
//! once. A report of a job the release does not define makes that job's row. A deleted resource's
//! jobs are marked deleted; their runs stay.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::job_reports::{JobReports, JobRunReport};
use serde_json::{Value, json};

use super::{App, Client, app, unique};

const DIGEST: &str = "sha256:5555555555555555555555555555555555555555555555555555555555555555";

fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned()
}

/// A team, an app project and a fake target: `(team, project, target)`.
pub(super) async fn placed(client: &mut Client) -> (Value, Value, String) {
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Sched {}", tag()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, project) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("sched-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, target) = client
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "sched" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    (team, project, target["id"].as_str().unwrap().to_owned())
}

/// Rolls `resource` out and waits until it is ready: `(environment, current release)`.
pub(super) async fn rolled_out(app: &App, client: &mut Client, resource: &str) -> (String, String) {
    let (status, started) = client
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": resource })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let program = started["program"].as_str().unwrap().to_owned();
    let deployment = started["deployment"]["id"].as_str().unwrap().to_owned();
    let mut last = Value::Null;
    for _ in 0..super::looks(250) {
        app.drive_program(&program).await;
        let (_, row) = client
            .call(Method::GET, &format!("/v1/deployments/{deployment}"), None)
            .await;
        if row["status"] == "ready" {
            return sqlx::query_as(
                "SELECT environment_id, current_release_id FROM p_resources.resources WHERE id = $1",
            )
            .bind(resource)
            .fetch_one(app.inspect())
            .await
            .unwrap();
        }
        assert_ne!(row["status"], "error", "{row}");
        last = row;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the rollout never ended: {last}");
}

/// A team, an app project, a fake target, and the job `nightly` placed on it and rolled out:
/// `(team, project, resource, target)`.
pub(super) async fn released(app: &App, client: &mut Client) -> (String, String, Value, String) {
    let (team, project, target) = placed(client).await;
    let (status, job) = client
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "job",
                "name": "nightly",
                "spec": { "image": format!("registry.ever.test/report@{DIGEST}"),
                          "command": ["bin/report", "--yesterday"], "schedule": "0 2 * * *" },
                "placement": { "target": target },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{job}");
    let id = job["id"].as_str().unwrap().to_owned();
    let (environment, release) = rolled_out(app, client, &id).await;
    let job = json!({ "id": id, "environment_id": environment, "current_release_id": release });
    (
        team["id"].as_str().unwrap().to_owned(),
        project["id"].as_str().unwrap().to_owned(),
        job,
        target,
    )
}

/// A job's row: `(id, name, scope, schedule, release, process, command, deleted)`.
type JobRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Value,
    bool,
);

async fn job_rows(app: &App, resource: &str) -> Vec<JobRow> {
    sqlx::query_as(
        "SELECT id, name, scope, schedule, release_id, process, command, deleted_at IS NOT NULL
           FROM p_jobs.jobs WHERE resource_id = $1 ORDER BY name",
    )
    .bind(resource)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story: sync, report, replay, out of order, unknown job, delete"
)]
async fn a_jobs_row_follows_its_release_and_its_reports_become_its_runs() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("sched")).await;
    let (team, project, job, target) = released(&app, &mut alice).await;
    let resource = job["id"].as_str().unwrap().to_owned();
    let environment = job["environment_id"].as_str().unwrap().to_owned();
    let release = job["current_release_id"].as_str().unwrap().to_owned();

    // ── jobs.sync: the row as the current release defines the job ──────────────────────────
    app.drain_consumer("jobs.sync").await;
    let rows = job_rows(&app, &resource).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (job_id, name, scope, schedule, row_release, process, command, deleted) = rows[0].clone();
    assert_eq!(
        (name.as_str(), scope.as_str(), schedule.as_deref()),
        ("nightly", "standalone", Some("0 2 * * *"))
    );
    assert_eq!(row_release.as_deref(), Some(release.as_str()));
    assert_eq!(process.as_deref(), Some("nightly"));
    assert_eq!(command, json!(["bin/report", "--yesterday"]));
    assert!(!deleted);

    // ── reports: one row per run key, moved forward only ──────────────────────────────────
    let reports = app
        .assembled
        .composition
        .host
        .resources()
        .get::<JobReports>()
        .unwrap();
    let workspace: WorkspaceId = team.parse().unwrap();
    let occurrence_ms = 1_798_768_800_000; // 2027-01-01 02:00 UTC
    let run_key = format!("job:{environment}/{resource}/nightly:{occurrence_ms}:1");
    let report = |job: &str, run_key: &str, state: &str| JobRunReport {
        workspace,
        project: project.clone(),
        environment: environment.clone(),
        resource: resource.clone(),
        job: job.to_owned(),
        target: target.clone(),
        placement: Some("srv_01sched000000000000000000".into()),
        run_key: run_key.to_owned(),
        occurrence_ms,
        attempt: 1,
        release: Some(release.clone()),
        state: state.to_owned(),
        exit_code: None,
        reason: None,
        started_at_ms: Some(occurrence_ms + 1_000),
        ended_at_ms: None,
        tail: None,
        error: None,
    };
    let running = report("nightly", &run_key, "running");
    let succeeded = JobRunReport {
        exit_code: Some(0),
        reason: Some("completed".into()),
        ended_at_ms: Some(occurrence_ms + 61_000),
        tail: Some("42 rows".into()),
        ..report("nightly", &run_key, "succeeded")
    };
    reports.report(running.clone()).await.unwrap();
    reports.report(succeeded.clone()).await.unwrap();
    // Sent again (a node not sure it was sent), and out of order: nothing changes.
    reports.report(running.clone()).await.unwrap();
    reports.report(succeeded.clone()).await.unwrap();
    let (status, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/jobs/runs?resource={resource}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let runs = listed["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "one row per run key: {listed}");
    let run = &runs[0];
    assert_eq!(
        (
            run["status"].clone(),
            run["exit_code"].clone(),
            run["reason"].clone()
        ),
        (json!("succeeded"), json!(0), json!("completed"))
    );
    assert_eq!(
        (run["trigger"].clone(), run["job_id"].clone()),
        (json!("schedule"), json!(job_id))
    );
    assert_eq!(
        (run["process"].clone(), run["command"].clone()),
        (json!("nightly"), json!(["bin/report", "--yesterday"]))
    );
    assert_eq!(run["tail"], "42 rows");
    assert_eq!(run["placement"], "srv_01sched000000000000000000");
    assert_eq!(run["release_id"], release.as_str());
    assert_eq!(run["deadline_s"], 3600);
    assert_eq!(run["started_at"], "2027-01-01T02:00:01Z");
    assert_eq!(run["ended_at"], "2027-01-01T02:01:01Z");
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM one_outbox WHERE topic = $1 AND data->>'run_id' = $2 ORDER BY seq",
    )
    .bind(format!("jobs:{team}"))
    .bind(run["id"].as_str().unwrap())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(kinds, ["job.run.started", "job.run.ended"], "each once");
    let last: Option<String> =
        sqlx::query_scalar("SELECT last_run_id FROM p_jobs.jobs WHERE id = $1")
            .bind(&job_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(last.as_deref(), run["id"].as_str());

    // An end that arrives first is kept; the start after it changes nothing. A missed
    // occurrence never started.
    let late = format!(
        "job:{environment}/{resource}/nightly:{}:1",
        occurrence_ms + 86_400_000
    );
    let mut failed = JobRunReport {
        exit_code: Some(3),
        reason: Some("failed".into()),
        occurrence_ms: occurrence_ms + 86_400_000,
        ..report("nightly", &late, "failed")
    };
    failed.started_at_ms = Some(occurrence_ms + 86_401_000);
    reports.report(failed.clone()).await.unwrap();
    reports
        .report(JobRunReport {
            state: "running".into(),
            ..failed.clone()
        })
        .await
        .unwrap();
    let missed_key = format!(
        "job:{environment}/{resource}/nightly:{}:1",
        occurrence_ms - 86_400_000
    );
    reports
        .report(JobRunReport {
            occurrence_ms: occurrence_ms - 86_400_000,
            started_at_ms: None,
            error: Some("the agent was not running".into()),
            ..report("nightly", &missed_key, "missed")
        })
        .await
        .unwrap();
    let outcomes: Vec<(String, String, Option<i32>, bool)> = sqlx::query_as(
        "SELECT run_key, status, exit_code, started_at IS NOT NULL FROM p_jobs.runs
          WHERE resource_id = $1 ORDER BY occurrence",
    )
    .bind(&resource)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        outcomes,
        [
            (missed_key, "missed".to_owned(), None, false),
            (run_key.clone(), "succeeded".to_owned(), Some(0), true),
            (late.clone(), "failed".to_owned(), Some(3), true),
        ]
    );
    let last: Option<String> = sqlx::query_scalar(
        "SELECT r.run_key FROM p_jobs.jobs j JOIN p_jobs.runs r ON r.id = j.last_run_id
          WHERE j.id = $1",
    )
    .bind(&job_id)
    .fetch_optional(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        last.as_deref(),
        Some(late.as_str()),
        "the newest occurrence"
    );

    // A report of a job the release does not define makes that job's row.
    let adhoc_key = format!("job:{environment}/{resource}/adhoc:{occurrence_ms}:1");
    reports
        .report(report("adhoc", &adhoc_key, "running"))
        .await
        .unwrap();
    let rows = job_rows(&app, &resource).await;
    assert_eq!(
        rows.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(),
        ["adhoc", "nightly"]
    );
    // The next sync does not keep a job its release does not define.
    let changed = ever_one_core::Event::new(
        ulid::Ulid::new(),
        0,
        format!("resources:{team}"),
        "resource.release_changed",
        time::OffsetDateTime::now_utc(),
        json!({ "id": resource }),
    );
    let sync = app.consumer("jobs.sync");
    assert!(sync.wants(&changed.event_type));
    sync.handle(&changed).await.unwrap();
    let rows = job_rows(&app, &resource).await;
    assert_eq!(
        rows.iter().map(|r| (r.1.as_str(), r.7)).collect::<Vec<_>>(),
        [("adhoc", true), ("nightly", false)]
    );

    // ── a deleted resource's jobs are marked deleted; their runs stay ──────────────────────
    let (status, gone) = alice
        .call(Method::DELETE, &format!("/v1/resources/{resource}"), None)
        .await;
    assert!(status.is_success(), "{status} {gone}");
    app.drain_consumer("jobs.sync").await;
    let rows = job_rows(&app, &resource).await;
    assert!(rows.iter().all(|r| r.7), "{rows:?}");
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM p_jobs.runs WHERE resource_id = $1")
        .bind(&resource)
        .fetch_one(app.inspect())
        .await
        .unwrap();
    assert_eq!(kept, 4);
}
