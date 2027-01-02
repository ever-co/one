//! Host tasks end to end, One's side (spec 040 / H19, decision 27, A-H19-12): on a workspace's
//! server (the fake target), host tasks need `jobs:host-tasks` and the server's flag on (off by
//! default). With it on they run as the flag's host user, with their timeout, and their failures
//! send the job events; every change is audited. Control: a container run on the same server goes
//! on whatever the flag says.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::jobs_scheduled::{placed, rolled_out};
use super::{App, Client, app, unique};

/// Drives the run `run`'s program until it ended; its row.
async fn ended(app: &App, client: &mut Client, run: &str) -> Value {
    let program: String = sqlx::query_scalar("SELECT program_id FROM p_jobs.runs WHERE id = $1")
        .bind(run)
        .fetch_one(app.inspect())
        .await
        .unwrap();
    for _ in 0..super::looks(100) {
        app.drive_program(&program).await;
        let (_, row) = client
            .call(Method::GET, &format!("/v1/jobs/runs/{run}"), None)
            .await;
        if !matches!(row["status"].as_str(), Some("pending" | "running")) {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the run never ended");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story: permission, flag, create, run, fail, flag off, control, delete"
)]
async fn host_tasks_need_their_permission_and_the_servers_flag_and_run_as_its_user() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("host-tasks")).await;
    let (team, project, server) = placed(&mut alice).await;
    let team = team["id"].as_str().unwrap().to_owned();
    let tasks = format!("/v1/jobs/servers/{server}/tasks");
    let flag = format!("/v1/jobs/servers/{server}/host-tasks");
    let disk = json!({ "name": "disk", "script": "df -h", "timeout_s": 120 });

    // ── a role without `jobs:host-tasks` ───────────────────────────────────────────────────
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team}/roles/operator"),
            Some(json!({ "permissions": ["jobs:read", "jobs:run", "jobs:write"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let mut carol = super::join(&app, &mut alice, &unique("carol"), "operator").await;
    let (status, _) = carol
        .call(Method::POST, &flag, Some(json!({ "enabled": true })))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = carol.call(Method::POST, &tasks, Some(disk.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // ── the flag off: no host task ─────────────────────────────────────────────────────────
    let (status, refused) = alice.call(Method::POST, &tasks, Some(disk.clone())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("host tasks are off"),
        "{refused}"
    );

    let (status, listed) = alice.call(Method::GET, &tasks, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["host_tasks"]["enabled"], json!(false), "{listed}");
    // A server (`srv_…`) that is not there is not found, as a target that is not is.
    for unknown in [
        "srv_01jc0000000000000000000000",
        "tgt_01jc0000000000000000000000",
    ] {
        let (status, body) = alice
            .call(
                Method::GET,
                &format!("/v1/jobs/servers/{unknown}/tasks"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{unknown}: {body}");
    }

    // ── the flag on: a host task runs as the flag's user ───────────────────────────────────
    let (status, on) = alice
        .call(Method::POST, &flag, Some(json!({ "enabled": true })))
        .await;
    assert_eq!(status, StatusCode::OK, "{on}");
    assert_eq!(
        (&on["enabled"], &on["run_as"]),
        (&json!(true), &json!("root"))
    );
    let (status, made) = alice.call(Method::POST, &tasks, Some(disk.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(
        (&made["scope"], &made["command"]),
        (&json!("host-task"), &json!(["sh", "-c", "df -h"]))
    );
    let (_, listed) = alice.call(Method::GET, &tasks, None).await;
    assert_eq!(listed["jobs"].as_array().map(Vec::len), Some(3), "{listed}");
    // The list says that host tasks are on, as whom they run, and the server's target.
    assert_eq!(
        (&listed["host_tasks"], &listed["server"]),
        (
            &json!({ "enabled": true, "run_as": "root" }),
            &json!(server)
        ),
        "{listed}"
    );
    let (status, _) = carol
        .call(Method::POST, &format!("{tasks}/disk/trigger"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "running one needs the permission too"
    );
    let (status, queued) = alice
        .call(Method::POST, &format!("{tasks}/disk/trigger"), None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{queued}");
    let run = queued["id"].as_str().unwrap().to_owned();
    let row = ended(&app, &mut alice, &run).await;
    assert_eq!(
        (&row["status"], &row["trigger"], &row["job_id"]),
        (&json!("succeeded"), &json!("manual"), &made["id"]),
        "{row}"
    );
    let fake = ever_one_plugin_deploy_fake::workload::shared();
    let sent = fake
        .runs(&server)
        .into_iter()
        .find(|r| r.command == ["sh", "-c", "df -h"])
        .expect("the server ran it");
    assert_eq!(sent.host_as.as_deref(), Some("root"));

    // ── a host task that fails: its code, and job.failed ───────────────────────────────────
    let (_, broken) = alice
        .call(
            Method::POST,
            &tasks,
            Some(json!({ "name": "broken", "script": "exit 3" })),
        )
        .await;
    let (_, queued) = alice
        .call(Method::POST, &format!("{tasks}/broken/trigger"), None)
        .await;
    let row = ended(&app, &mut alice, queued["id"].as_str().unwrap()).await;
    assert_eq!(
        (&row["status"], &row["exit_code"]),
        (&json!("failed"), &json!(3))
    );
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM one_outbox
          WHERE data->>'job_id' = $1 AND event_type NOT LIKE 'job.run.%' ORDER BY seq",
    )
    .bind(broken["id"].as_str().unwrap())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(events, ["job.failed"]);

    // ── the flag off again: refused; a container run on the server goes on (control) ──────
    let (_, off) = alice
        .call(Method::POST, &flag, Some(json!({ "enabled": false })))
        .await;
    assert_eq!(off["enabled"], false);
    let (status, refused) = alice
        .call(Method::POST, &format!("{tasks}/disk/trigger"), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "development", "kind": "app",
                "name": "web", "placement": { "target": server },
                "spec": { "image": "registry.ever.test/shop@sha256:7777777777777777777777777777777777777777777777777777777777777777" },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    rolled_out(&app, &mut alice, &web).await;
    let (status, container) = alice
        .call(
            Method::POST,
            &format!("/v1/jobs/resources/{web}/run"),
            Some(json!({ "command": ["echo", "unaffected"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{container}");
    let flags: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'jobs.host_tasks.flag' AND target = $1",
    )
    .bind(&server)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(flags, 2, "each change of the flag is audited");

    // ── a built-in task stays; a host task goes ────────────────────────────────────────────
    let (status, _) = alice
        .call(Method::DELETE, &format!("{tasks}/engine.prune"), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = alice
        .call(Method::DELETE, &format!("{tasks}/disk"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, listed) = alice.call(Method::GET, &tasks, None).await;
    assert!(
        !listed.to_string().contains("\"disk\""),
        "a deleted task is not listed: {listed}"
    );

    // ── another team sees none of it ───────────────────────────────────────────────────────
    let mut bob = app.sign_in(&unique("host-tasks-other")).await;
    let (status, _) = bob.call(Method::GET, &tasks, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = bob
        .call(Method::POST, &flag, Some(json!({ "enabled": true })))
        .await;
    assert!(
        matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
        "{status}"
    );
}
