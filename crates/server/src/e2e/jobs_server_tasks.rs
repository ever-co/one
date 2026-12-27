//! A server's built-in maintenance tasks end to end (spec 040 / H19, decision 26, A-H19-13): a
//! workspace's server (the fake target) lists its two tasks; each runs now with a history in the
//! task's runs; a failure sends `job.failed` and the next success `job.recovered`; a task's
//! schedule, zone and suspension change; the minute pass fires a task whose occurrence has come
//! once; `jobs.watch` leaves the tasks alone; another team sees none.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::jobs_scheduled::placed;
use super::{App, app, run_job, unique};

/// The job events sent for `job`, in order.
async fn job_events(app: &App, job: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event_type FROM one_outbox
          WHERE data->>'job_id' = $1 AND event_type NOT LIKE 'job.run.%' ORDER BY seq",
    )
    .bind(job)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// The task named `name` in a listing.
fn task<'a>(listed: &'a Value, name: &str) -> &'a Value {
    listed["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["name"] == name)
        .unwrap_or_else(|| panic!("no task {name} in {listed}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story: list, run now, fail and recover, change, the pass, another team"
)]
async fn a_servers_tasks_run_now_and_on_schedule_with_their_history_and_events() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("server-tasks")).await;
    let (_team, _project, server) = placed(&mut alice).await;
    let base = format!("/v1/jobs/servers/{server}/tasks");

    // ── the server's tasks, with their default schedules ───────────────────────────────────
    let (status, listed) = alice.call(Method::GET, &base, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let prune = task(&listed, "engine.prune");
    let updates = task(&listed, "os.updates_check");
    assert_eq!(
        (&prune["schedule"], &prune["scope"], &updates["schedule"]),
        (
            &json!("30 3 * * *"),
            &json!("server-task"),
            &json!("0 5 * * 1")
        )
    );
    let (prune_id, updates_id) = (
        prune["id"].as_str().unwrap().to_owned(),
        updates["id"].as_str().unwrap().to_owned(),
    );

    // ── run now: a run of the task, in its history ──────────────────────────────────────────
    let (status, ran) = alice
        .call(Method::POST, &format!("{base}/engine.prune/trigger"), None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{ran}");
    assert_eq!(
        (
            &ran["status"],
            &ran["trigger"],
            &ran["job_id"],
            &ran["tail"]
        ),
        (
            &json!("succeeded"),
            &json!("manual"),
            &json!(prune_id),
            &json!("removed 0 images")
        ),
        "{ran}"
    );
    let fake = ever_one_plugin_deploy_fake::workload::shared();
    assert_eq!(fake.server_tasks(&server), ["engine.prune"]);
    let (_, history) = alice
        .call(Method::GET, &format!("/v1/jobs/{prune_id}/runs"), None)
        .await;
    assert_eq!(history["runs"][0]["id"], ran["id"], "{history}");

    // ── a failure, then a success: job.failed, then job.recovered ──────────────────────────
    fake.fail_server_task(&server, "os.updates_check", Some("apt's lists are broken"));
    let (_, failed) = alice
        .call(
            Method::POST,
            &format!("{base}/os.updates_check/trigger"),
            None,
        )
        .await;
    assert_eq!(
        (&failed["status"], &failed["tail"]),
        (&json!("failed"), &json!("apt's lists are broken")),
        "{failed}"
    );
    fake.fail_server_task(&server, "os.updates_check", None);
    let (_, recovered) = alice
        .call(
            Method::POST,
            &format!("{base}/os.updates_check/trigger"),
            None,
        )
        .await;
    assert_eq!(recovered["status"], "succeeded", "{recovered}");
    assert_eq!(
        job_events(&app, &updates_id).await,
        ["job.failed", "job.recovered"]
    );

    // ── a task's schedule, zone and suspension change ──────────────────────────────────────
    let (status, refused) = alice
        .call(
            Method::POST,
            &format!("{base}/engine.prune"),
            Some(json!({ "schedule": "61 * * * *" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, changed) = alice
        .call(
            Method::POST,
            &format!("{base}/engine.prune"),
            Some(json!({ "schedule": "15 4 * * *", "timezone": "Europe/Berlin" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        (&changed["schedule"], &changed["timezone"]),
        (&json!("15 4 * * *"), &json!("Europe/Berlin"))
    );
    assert_eq!(changed["next"].as_array().map(Vec::len), Some(5));
    let (_, paused) = alice
        .call(
            Method::POST,
            &format!("{base}/os.updates_check"),
            Some(json!({ "suspended": true })),
        )
        .await;
    assert_eq!(
        (&paused["suspended"], &paused["suspend_reason"]),
        (&json!(true), &json!("manual"))
    );

    // ── the minute pass: a due task fires once; a suspended one does not ───────────────────
    sqlx::query(
        "UPDATE p_jobs.jobs SET next_occurrence = now() - interval '1 minute'
          WHERE id = ANY($1)",
    )
    .bind(vec![prune_id.clone(), updates_id.clone()])
    .execute(app.inspect())
    .await
    .unwrap();
    run_job(&app, "jobs.server_tasks").await;
    run_job(&app, "jobs.server_tasks").await;
    let scheduled = |job: String| {
        let pool = app.inspect().clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM p_jobs.runs WHERE job_id = $1 AND trigger = 'schedule'",
            )
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(scheduled(prune_id.clone()).await, 1, "fired once");
    assert_eq!(
        scheduled(updates_id.clone()).await,
        0,
        "a suspended task fires nothing"
    );

    // ── the watch reports none of them missed ──────────────────────────────────────────────
    run_job(&app, "jobs.watch").await;
    let missed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_jobs.runs WHERE resource_id = $1 AND status IN ('missed', 'unknown')",
    )
    .bind(&server)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(missed, 0);

    // ── another team sees none of it ───────────────────────────────────────────────────────
    let mut bob = app.sign_in(&unique("server-tasks-other")).await;
    for (method, path) in [
        (Method::GET, base.clone()),
        (Method::POST, format!("{base}/engine.prune/trigger")),
    ] {
        let (status, _) = bob.call(method, &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}
