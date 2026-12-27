//! Suspension end to end (spec 040 / H19, A-H19-11): an `app` job with `max_consecutive_failures:
//! 3` on the fake target fails three times in a row; each failure sends `job.failed` and the third
//! suspends it (`auto_disabled`, `job.disabled`), which reaches the target. Resumed, the target
//! hears of it; the next success sends `job.recovered`. Suspended by hand while the target is cut
//! off, it is told again by `jobs.push` once the target is back.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::job_reports::{JobReports, JobRunReport};
use serde_json::{Value, json};

use super::jobs_scheduled::{placed, rolled_out};
use super::{App, app, run_job, unique};

/// The job's row: `(suspended, reason, failures, pushed)`.
async fn job_row(app: &App, job: &str) -> (bool, Option<String>, i32, bool) {
    sqlx::query_as(
        "SELECT suspended, suspend_reason, consecutive_failures, pushed_suspended
           FROM p_jobs.jobs WHERE id = $1",
    )
    .bind(job)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// The job events sent for `job`, in order.
async fn job_events(app: &App, team: &str, job: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event_type FROM one_outbox
          WHERE topic = $1 AND data->>'job_id' = $2 AND event_type NOT LIKE 'job.run.%'
          ORDER BY seq",
    )
    .bind(format!("jobs:{team}"))
    .bind(job)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// Waits until the fake target was told `want` of `resource`'s suspended jobs.
async fn told(target: &str, resource: &str, want: &[&str]) {
    let fake = ever_one_plugin_deploy_fake::workload::shared();
    for _ in 0..super::looks(25) {
        if fake.suspended(target, resource).as_deref()
            == Some(&want.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()[..])
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "the target holds {:?}, not {want:?}",
        fake.suspended(target, resource)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story: failures, the suspension, a resume, a cut-off target"
)]
async fn three_failures_suspend_a_job_its_target_hears_of_it_and_a_success_after_resume_recovers() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("suspend")).await;
    let (team, project, target) = placed(&mut alice).await;
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "shop", "placement": { "target": target },
                "spec": {
                    "image": "registry.ever.test/shop@sha256:8888888888888888888888888888888888888888888888888888888888888888",
                    "processes": [{ "name": "web" }],
                    "jobs": [{ "name": "nightly", "command": ["bin/report"],
                               "schedule": "0 2 * * *", "max_consecutive_failures": 3 }],
                },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let resource = shop["id"].as_str().unwrap().to_owned();
    let (environment, release) = rolled_out(&app, &mut alice, &resource).await;
    app.drain_consumer("jobs.sync").await;
    let (job, max): (String, i32) = sqlx::query_as(
        "SELECT id, max_consecutive_failures FROM p_jobs.jobs
          WHERE resource_id = $1 AND name = 'nightly'",
    )
    .bind(&resource)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(max, 3, "mirrored from the release");
    let team_id = team["id"].as_str().unwrap().to_owned();

    // ── three failures in a row: the third suspends the job ───────────────────────────────
    let reports = app
        .assembled
        .composition
        .host
        .resources()
        .get::<JobReports>()
        .unwrap();
    let workspace: WorkspaceId = team_id.parse().unwrap();
    let project_id = project["id"].as_str().unwrap().to_owned();
    let report = |day: i64, state: &str, exit: i32| JobRunReport {
        workspace,
        project: project_id.clone(),
        environment: environment.clone(),
        resource: resource.clone(),
        job: "nightly".into(),
        target: target.clone(),
        placement: None,
        run_key: format!("job:{environment}/{resource}/nightly:{day}:1"),
        occurrence_ms: 1_798_768_800_000 + day * 86_400_000,
        attempt: 1,
        release: Some(release.clone()),
        state: state.to_owned(),
        exit_code: Some(exit),
        reason: Some(if exit == 0 { "completed" } else { "failed" }.into()),
        started_at_ms: Some(1_798_768_801_000 + day * 86_400_000),
        ended_at_ms: Some(1_798_768_830_000 + day * 86_400_000),
        tail: None,
        error: None,
    };
    for day in 0..2 {
        reports.report(report(day, "failed", 1)).await.unwrap();
    }
    assert_eq!(
        job_row(&app, &job).await,
        (false, None, 2, false),
        "below its threshold"
    );
    reports.report(report(2, "failed", 1)).await.unwrap();
    let (suspended, reason, failures, _) = job_row(&app, &job).await;
    assert_eq!(
        (suspended, reason.as_deref(), failures),
        (true, Some("auto_disabled"), 3)
    );
    assert_eq!(
        job_events(&app, &team_id, &job).await,
        ["job.failed", "job.failed", "job.failed", "job.disabled"]
    );
    told(&target, &resource, &["nightly"]).await;

    // ── resumed: the target hears of it; the next success recovers ────────────────────────
    let (status, resumed) = alice
        .call(Method::POST, &format!("/v1/jobs/{job}/resume"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(
        (
            &resumed["suspended"],
            &resumed["suspend_reason"],
            &resumed["target"]
        ),
        (&json!(false), &Value::Null, &json!("told"))
    );
    assert_eq!(resumed["consecutive_failures"], 3, "the count stays");
    told(&target, &resource, &[]).await;
    reports.report(report(3, "succeeded", 0)).await.unwrap();
    assert_eq!(job_row(&app, &job).await, (false, None, 0, false));
    assert_eq!(
        job_events(&app, &team_id, &job).await.last().unwrap(),
        "job.recovered"
    );

    // ── suspended by hand while the target is cut off: told once it is back ───────────────
    let fake = ever_one_plugin_deploy_fake::workload::shared();
    fake.set_reachable(&target, false);
    let (status, paused) = alice
        .call(Method::POST, &format!("/v1/jobs/{job}/suspend"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(
        (
            &paused["suspended"],
            &paused["suspend_reason"],
            &paused["target"]
        ),
        (&json!(true), &json!("manual"), &json!("later"))
    );
    assert_eq!(
        job_row(&app, &job).await,
        (true, Some("manual".into()), 0, false)
    );
    fake.set_reachable(&target, true);
    run_job(&app, "jobs.push").await;
    told(&target, &resource, &["nightly"]).await;
    assert_eq!(
        job_row(&app, &job).await,
        (true, Some("manual".into()), 0, true)
    );
    assert_eq!(
        job_events(&app, &team_id, &job).await.last().unwrap(),
        "job.recovered",
        "a suspension by hand sends no job event"
    );

    // ── the job by its resource and name; one that is not there; one of another team ──────
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/actions/jobs.resume",
            Some(json!({ "input": { "resource": resource, "name": "nightly" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!job_row(&app, &job).await.0);
    let (status, _) = alice
        .call(Method::POST, "/v1/jobs/job_nobody/suspend", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let mut bob = app.sign_in(&unique("suspend-other")).await;
    let (status, _) = bob
        .call(Method::POST, &format!("/v1/jobs/{job}/suspend"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!job_row(&app, &job).await.0, "untouched by another team");
}
