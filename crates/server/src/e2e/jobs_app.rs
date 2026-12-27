//! An app's jobs end to end (spec 040 / H19, A-H19-6): an `app` declaring jobs is rolled out on the
//! fake target; `jobs.sync` gives each its row, run from the app's process; a new release with a
//! new image moves the rows to it, so the next occurrence runs the new digest, while a run that
//! started on the first release keeps it.

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::job_reports::{JobReports, JobRunReport};
use serde_json::{Value, json};

use super::jobs_scheduled::{placed, rolled_out};
use super::{app, unique};

const FIRST: &str = "sha256:6666666666666666666666666666666666666666666666666666666666666666";
const SECOND: &str = "sha256:7777777777777777777777777777777777777777777777777777777777777777";

/// The app `shop` from `digest`, with a scheduled job and one run only when asked.
fn spec(digest: &str) -> Value {
    json!({
        "image": format!("registry.ever.test/shop@{digest}"),
        "processes": [{ "name": "web" }],
        "jobs": [
            { "name": "nightly", "command": ["bin/report"], "schedule": "0 2 * * *",
              "timezone": "Europe/Berlin", "keep": { "runs": 20 } },
            { "name": "migrate", "command": ["bin/migrate"] },
        ],
    })
}

/// A job's row: `(id, name, scope, schedule, timezone, release, process, keep_runs)`.
type JobRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i32,
);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story: two releases and a run across them"
)]
async fn an_apps_jobs_follow_its_releases_and_a_running_run_keeps_its_own() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("appjobs")).await;
    let (team, project, target) = placed(&mut alice).await;
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "shop", "spec": spec(FIRST), "placement": { "target": target },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let resource = shop["id"].as_str().unwrap().to_owned();
    let (environment, first) = rolled_out(&app, &mut alice, &resource).await;

    // ── the first release: a row per job, run from the app's process ──────────────────────
    let rows = |release: &str| {
        let pool = app.inspect().clone();
        let resource = resource.clone();
        let release = release.to_owned();
        async move {
            let rows: Vec<JobRow> = sqlx::query_as(
                "SELECT id, name, scope, schedule, timezone, release_id, process, keep_runs
                   FROM p_jobs.jobs WHERE resource_id = $1 AND deleted_at IS NULL ORDER BY name",
            )
            .bind(&resource)
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(rows.len(), 2, "{rows:?}");
            for row in &rows {
                assert_eq!(row.5.as_deref(), Some(release.as_str()), "{row:?}");
                assert_eq!(
                    (row.2.as_str(), row.6.as_deref()),
                    ("resource", Some("web"))
                );
            }
            rows
        }
    };
    app.drain_consumer("jobs.sync").await;
    let before = rows(&first).await;
    assert_eq!(
        (before[0].1.as_str(), before[0].3.as_deref()),
        ("migrate", None)
    );
    assert_eq!(
        (
            before[1].1.as_str(),
            before[1].3.as_deref(),
            before[1].4.as_deref(),
            before[1].7
        ),
        ("nightly", Some("0 2 * * *"), Some("Europe/Berlin"), 20)
    );
    let workload = |release: &str| {
        let pool = app.inspect().clone();
        let release = release.to_owned();
        async move {
            let (workload,): (Value,) =
                sqlx::query_as("SELECT workload FROM p_resources.releases WHERE id = $1")
                    .bind(&release)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            workload
        }
    };
    let w = workload(&first).await;
    assert_eq!(w["processes"][0]["image"]["digest"], FIRST, "{w}");
    assert_eq!(w["jobs"][0]["process"], "web", "{w}");

    // ── a run of the first release starts ─────────────────────────────────────────────────
    let reports = app
        .assembled
        .composition
        .host
        .resources()
        .get::<JobReports>()
        .unwrap();
    let workspace: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let project_id = project["id"].as_str().unwrap().to_owned();
    let report = |occurrence_ms: i64, release: &str, state: &str| JobRunReport {
        workspace,
        project: project_id.clone(),
        environment: environment.clone(),
        resource: resource.clone(),
        job: "nightly".into(),
        target: target.clone(),
        placement: Some("srv_01appjobs00000000000000000".into()),
        run_key: format!("job:{environment}/{resource}/nightly:{occurrence_ms}:1"),
        occurrence_ms,
        attempt: 1,
        release: Some(release.to_owned()),
        state: state.to_owned(),
        exit_code: None,
        reason: None,
        started_at_ms: Some(occurrence_ms + 1_000),
        ended_at_ms: None,
        tail: None,
        error: None,
    };
    let one = 1_798_765_200_000; // 2027-01-01 02:00 Europe/Berlin
    let two = one + 86_400_000;
    reports
        .report(report(one, &first, "running"))
        .await
        .unwrap();

    // ── the second release: a new image; the rows move to it, the same jobs ───────────────
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{resource}"),
            Some(json!({ "spec": spec(SECOND) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, second) = rolled_out(&app, &mut alice, &resource).await;
    assert_ne!(second, first);
    app.drain_consumer("jobs.sync").await;
    let after = rows(&second).await;
    assert_eq!(
        after.iter().map(|r| &r.0).collect::<Vec<_>>(),
        before.iter().map(|r| &r.0).collect::<Vec<_>>(),
        "the same jobs, not new ones"
    );
    let w = workload(&second).await;
    assert_eq!(w["processes"][0]["image"]["digest"], SECOND, "{w}");
    assert_eq!(w["jobs"][0]["process"], "web", "{w}");

    // ── the run of the first release ends on it; the next occurrence runs the second ──────
    reports
        .report(JobRunReport {
            exit_code: Some(0),
            reason: Some("completed".into()),
            ended_at_ms: Some(one + 61_000),
            ..report(one, &first, "succeeded")
        })
        .await
        .unwrap();
    reports
        .report(report(two, &second, "running"))
        .await
        .unwrap();
    let runs: Vec<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT (extract(epoch FROM occurrence) * 1000)::bigint, status, release_id
           FROM p_jobs.runs WHERE resource_id = $1 ORDER BY occurrence",
    )
    .bind(&resource)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        runs,
        [
            (one, "succeeded".to_owned(), Some(first.clone())),
            (two, "running".to_owned(), Some(second.clone())),
        ]
    );
}
