//! The watch, the job events and retention end to end (spec 040 / H19; A-H19-4's event part,
//! A-H19-10): `jobs.watch` records the occurrences of a scheduled job no report came for, `unknown`
//! while the target cannot be reached and `missed` once it can; a report corrects either; each end
//! moves the job's failure count and sends its events; and `jobs.prune` keeps the job's history to
//! its retention.
//!
//! The passes run as of a fixed "now" (the worker's occurrence in the payload); the test moves
//! only its own job's `watched_until` back, so other tests' jobs sharing the database see nothing.

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::job_reports::{JobReports, JobRunReport};
use ever_one_schedule_api::{Cron, Zone};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use super::jobs_scheduled::released;
use super::{App, app, unique};

fn ms(t: OffsetDateTime) -> i64 {
    i64::try_from(t.unix_timestamp_nanos() / 1_000_000).unwrap()
}

/// Runs one handler as of `now`.
async fn pass(app: &App, kind: &str, now: OffsetDateTime) {
    let outcome = app
        .jobs
        .handler(kind)
        .unwrap()
        .run(json!({ "occurrence": now.format(&Rfc3339).unwrap() }))
        .await;
    assert!(
        matches!(outcome, ever_one_plugin_api::JobOutcome::Done),
        "{kind}: {outcome:?}"
    );
}

/// The job's runs: `(occurrence, status, reason)`, oldest first.
async fn runs(app: &App, job: &str) -> Vec<(Option<OffsetDateTime>, String, Option<String>)> {
    sqlx::query_as(
        "SELECT occurrence, status, reason FROM p_jobs.runs WHERE job_id = $1
          ORDER BY occurrence, created_at",
    )
    .bind(job)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// The job events sent for `job`, in order: `(type, data)`.
async fn job_events(app: &App, team: &str, job: &str) -> Vec<(String, Value)> {
    sqlx::query_as(
        "SELECT event_type, data FROM one_outbox
          WHERE topic = $1 AND data->>'job_id' = $2 AND event_type NOT LIKE 'job.run.%'
          ORDER BY seq",
    )
    .bind(format!("jobs:{team}"))
    .bind(job)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

async fn set_health(app: &App, target: &str, health: &str) {
    sqlx::query("UPDATE p_compute.targets SET health = $2 WHERE id = $1")
        .bind(target)
        .bind(health)
        .execute(app.inspect())
        .await
        .unwrap();
}

async fn watch_from(app: &App, job: &str, from: OffsetDateTime) {
    sqlx::query("UPDATE p_jobs.jobs SET watched_until = $2 WHERE id = $1")
        .bind(job)
        .bind(from)
        .execute(app.inspect())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story: unknown, a report, missed, a correction, the events, retention"
)]
async fn the_watch_records_what_no_report_came_for_and_the_job_events_follow_its_runs() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("watch")).await;
    let (team, project, job, target) = released(&app, &mut alice).await;
    let resource = job["id"].as_str().unwrap().to_owned();
    let environment = job["environment_id"].as_str().unwrap().to_owned();
    let release = job["current_release_id"].as_str().unwrap().to_owned();
    app.drain_consumer("jobs.sync").await;
    let (job_id, mirrored_target, keep): (String, Option<String>, (i32, i32)) = {
        let (id, t, runs, days): (String, Option<String>, i32, i32) = sqlx::query_as(
            "SELECT id, target_id, keep_runs, keep_days FROM p_jobs.jobs WHERE resource_id = $1",
        )
        .bind(&resource)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        (id, t, (runs, days))
    };
    assert_eq!(mirrored_target.as_deref(), Some(target.as_str()));
    assert_eq!(keep, (100, 30), "the history's defaults");

    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    // `0 2 * * *` with a starting deadline of 300 s: an occurrence is looked at 420 s after it.
    let horizon = now - Duration::seconds(420);
    let nightly = Cron::parse("0 2 * * *").unwrap();
    let recent = nightly.occurrences(now - Duration::days(3), horizon, Zone::UTC, 10);
    let older = nightly.occurrences(
        now - Duration::days(6),
        now - Duration::days(3),
        Zone::UTC,
        10,
    );
    assert!(
        recent.len() >= 2 && older.len() >= 2,
        "{recent:?} {older:?}"
    );

    let reports = app
        .assembled
        .composition
        .host
        .resources()
        .get::<JobReports>()
        .unwrap();
    let workspace: WorkspaceId = team.parse().unwrap();
    let report = |occurrence: OffsetDateTime, state: &str, exit_code: Option<i32>| JobRunReport {
        workspace,
        project: project.clone(),
        environment: environment.clone(),
        resource: resource.clone(),
        job: "nightly".into(),
        target: target.clone(),
        placement: Some("srv_01watch0000000000000000000".into()),
        run_key: format!("job:{environment}/{resource}/nightly:{}:1", ms(occurrence)),
        occurrence_ms: ms(occurrence),
        attempt: 1,
        release: Some(release.clone()),
        state: state.to_owned(),
        exit_code,
        reason: Some(
            if exit_code == Some(0) {
                "completed"
            } else {
                "failed"
            }
            .into(),
        ),
        started_at_ms: Some(ms(occurrence) + 1_000),
        ended_at_ms: Some(ms(occurrence) + 5_000),
        tail: None,
        error: None,
    };

    // ── The target has not told its health: what no report came for is `unknown` ──────────
    reports
        .report(report(recent[0], "failed", Some(1)))
        .await
        .unwrap();
    watch_from(&app, &job_id, now - Duration::days(3)).await;
    pass(&app, "jobs.watch", now).await;
    let seen = runs(&app, &job_id).await;
    assert_eq!(seen.len(), recent.len(), "{seen:?}");
    assert_eq!(seen[0].1, "failed");
    for (occurrence, status, reason) in &seen[1..] {
        assert!(recent.contains(&occurrence.unwrap()));
        assert_eq!(
            (status.as_str(), reason.as_deref()),
            ("unknown", Some("not_reported"))
        );
    }
    let watched: OffsetDateTime =
        sqlx::query_scalar("SELECT watched_until FROM p_jobs.jobs WHERE id = $1")
            .bind(&job_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(watched, horizon);
    // Looked at again, nothing changes.
    pass(&app, "jobs.watch", now).await;
    assert_eq!(runs(&app, &job_id).await, seen);
    let types: Vec<String> = job_events(&app, &team, &job_id)
        .await
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert_eq!(
        types,
        ["job.failed"],
        "an unknown occurrence tells nobody yet"
    );

    // ── Reachable: an older window's occurrences with no report are `missed` ─────────────
    set_health(&app, &target, "healthy").await;
    watch_from(&app, &job_id, now - Duration::days(6)).await;
    pass(&app, "jobs.watch", now).await;
    let seen = runs(&app, &job_id).await;
    let missed: Vec<OffsetDateTime> = seen
        .iter()
        .filter(|(_, s, _)| s == "missed")
        .map(|(o, _, _)| o.unwrap())
        .collect();
    let expected_missed: Vec<OffsetDateTime> = older
        .iter()
        .copied()
        .filter(|o| !recent.contains(o))
        .collect();
    assert_eq!(missed, expected_missed);
    let events = job_events(&app, &team, &job_id).await;
    let types: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
    let mut want = vec!["job.failed"];
    want.extend(std::iter::repeat_n("job.missed", missed.len()));
    assert_eq!(types, want);
    let (_, data) = &events[1];
    let mut keys: Vec<&str> = data
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "attempt",
            "consecutive_failures",
            "environment_id",
            "exit_code",
            "job",
            "job_id",
            "occurrence",
            "project_id",
            "reason",
            "resource_id",
            "run_id",
            "status",
            "workspace_id",
        ],
        "never a variable or the output"
    );
    assert_eq!(
        (data["job"].clone(), data["consecutive_failures"].clone()),
        (json!("nightly"), json!(1)),
        "a miss is not a failure: the count stays"
    );

    // ── A report corrects the watch: the newest occurrence ran and succeeded ─────────────
    let newest = *recent.last().unwrap();
    reports
        .report(report(newest, "succeeded", Some(0)))
        .await
        .unwrap();
    let (status, reason, error): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status, reason, error FROM p_jobs.runs WHERE job_id = $1 AND occurrence = $2",
    )
    .bind(&job_id)
    .bind(newest)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        (status.as_str(), reason.as_deref(), error),
        ("succeeded", Some("completed"), None)
    );
    let (failures, failing): (i32, Option<OffsetDateTime>) =
        sqlx::query_as("SELECT consecutive_failures, failing_since FROM p_jobs.jobs WHERE id = $1")
            .bind(&job_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!((failures, failing), (0, None));
    let events = job_events(&app, &team, &job_id).await;
    assert_eq!(
        events.last().map(|(t, _)| t.as_str()),
        Some("job.recovered"),
        "the first success after a failure"
    );
    // A watch-made `missed` a report confirms tells nobody twice.
    reports
        .report(JobRunReport {
            started_at_ms: None,
            ended_at_ms: None,
            reason: None,
            ..report(missed[0], "missed", None)
        })
        .await
        .unwrap();
    assert_eq!(job_events(&app, &team, &job_id).await.len(), events.len());

    // ── Retention (decision 22) as of `now`, with the job keeping its last 3 runs ────────
    sqlx::query("UPDATE p_jobs.jobs SET keep_runs = 3 WHERE id = $1")
        .bind(&job_id)
        .execute(app.inspect())
        .await
        .unwrap();
    let old = |days: i64, status: &str| {
        (
            format!("jrn_{}", ulid::Ulid::new().to_string().to_lowercase()),
            now - Duration::days(days),
            status.to_owned(),
        )
    };
    let aged = [
        old(40, "succeeded"),
        old(40, "failed"),
        old(100, "timed_out"),
        old(20, "succeeded"),
        old(200, "unknown"),
    ];
    for (id, at, status) in &aged {
        sqlx::query(
            "INSERT INTO p_jobs.runs (id, job_id, workspace_id, resource_id, kind, trigger,
                 run_key, status, deadline_s, created_at)
             VALUES ($1, $2, $3, $4, 'user', 'schedule', $1, $5, 3600, $6)",
        )
        .bind(id)
        .bind(&job_id)
        .bind(&team)
        .bind(&resource)
        .bind(status)
        .bind(at)
        .execute(app.inspect())
        .await
        .unwrap();
    }
    let before = runs(&app, &job_id).await.len();
    pass(&app, "jobs.prune", now).await;
    let left: Vec<String> = sqlx::query_scalar("SELECT id FROM p_jobs.runs WHERE job_id = $1")
        .bind(&job_id)
        .fetch_all(app.inspect())
        .await
        .unwrap();
    let kept = |i: usize| left.contains(&aged[i].0);
    assert!(
        !kept(0),
        "a success older than 30 days, past the last 3 runs"
    );
    assert!(kept(1), "a failure stays 90 days");
    assert!(!kept(2), "and not longer");
    assert!(kept(3), "a run within 30 days");
    assert!(kept(4), "a run that has not ended is never removed");
    assert_eq!(left.len(), before - 2, "every recent run stays");

    // The run listing still answers for the resource.
    let (status, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/jobs/runs?resource={resource}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
}
