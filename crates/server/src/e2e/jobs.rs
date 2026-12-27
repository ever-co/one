//! One-off runs end to end (spec 040 / H19): a resource placed on the fake target and rolled out
//! runs a command through `jobs.run` and its program `jobs.run`. A-H19-8 (non-interactive): the run
//! uses the resource's process, ends with the command's exit code and keeps its output's tail; a
//! key starts one run; a cancel stops a running one; another workspace sees nothing. A-H19-14: a
//! variable value planted in the resource's spec is in no run row, no `jobs:` event and no run
//! program's state (known-bad control: the same scan finds a value written into a run's row on
//! purpose). A-H19-9 (without interactive runs): a run in a protected environment needs
//! `jobs:run-protected` and is audited as protected.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::{App, Client, app, unique};

const DIGEST: &str = "sha256:4444444444444444444444444444444444444444444444444444444444444444";
const PLANTED: &str = "planted-job-variable-9e2b";

fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned()
}

/// A team, an app project, a fake target, and `web` placed on it and rolled out (its process is
/// on the target): `(team, resource id, project slug)`.
async fn deployed(app: &App, client: &mut Client) -> (String, String, String) {
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Jobs {}", tag()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let team = team["id"].as_str().unwrap().to_owned();
    let (status, project) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("jobs-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, target) = client
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "jobs" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target = target["id"].as_str().unwrap().to_owned();
    let (status, web) = client
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": "web",
                "spec": { "image": format!("registry.ever.test/shop@{DIGEST}"),
                          "env": { "PLANTED_VAR": PLANTED } },
                "placement": { "target": target },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let id = web["id"].as_str().unwrap().to_owned();
    let (status, started) = client
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": id })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let program = started["program"].as_str().unwrap().to_owned();
    let deployment = started["deployment"]["id"].as_str().unwrap().to_owned();
    for _ in 0..super::looks(250) {
        app.drive_program(&program).await;
        let (_, row) = client
            .call(Method::GET, &format!("/v1/deployments/{deployment}"), None)
            .await;
        if row["status"] == "ready" {
            return (team, id, slug);
        }
        assert_ne!(row["status"], "error", "{row}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the rollout never ended");
}

/// Starts a run; `(status, body)`.
async fn run(client: &mut Client, resource: &str, body: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/jobs/resources/{resource}/run"),
            Some(body),
        )
        .await
}

/// Drives a run's program until its row has ended (or `rounds` passes); the row.
async fn ended(app: &App, client: &mut Client, started: &Value, rounds: u32) -> Value {
    let id = started["id"].as_str().unwrap();
    let program = started["program"].as_str().unwrap();
    let mut row = Value::Null;
    for _ in 0..rounds {
        app.drive_program(program).await;
        let (status, body) = client
            .call(Method::GET, &format!("/v1/jobs/runs/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        row = body;
        if !matches!(row["status"].as_str(), Some("pending" | "running")) {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    row
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story: run, repeat by key, fail, cancel, list, refuse, scan"
)]
async fn a_one_off_run_ends_with_its_exit_code_and_keeps_no_variable() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("jobs")).await;
    let (team, web, _slug) = deployed(&app, &mut alice).await;

    // ── a run that succeeds: the resource's process, its exit code, its output's tail ──────
    let token = format!("ran-{}", tag());
    let (status, started) = run(
        &mut alice,
        &web,
        json!({ "command": ["echo", token], "key": "first" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let ok = ended(&app, &mut alice, &started, 40).await;
    assert_eq!(ok["status"], "succeeded", "{ok}");
    assert_eq!(ok["exit_code"], 0);
    assert_eq!(ok["reason"], "completed");
    assert_eq!(ok["tail"], token.as_str());
    assert_eq!(
        ok["process"], "web",
        "the app's process is named after its resource"
    );
    assert_eq!(ok["resource_id"], web.as_str());
    assert_eq!(ok["trigger"], "api");
    // The same key: the same run.
    let (status, again) = run(
        &mut alice,
        &web,
        json!({ "command": ["echo", token], "key": "first" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        (again["id"].clone(), again["replayed"].clone()),
        (started["id"].clone(), json!(true))
    );

    // ── a run that fails: its own code ─────────────────────────────────────────────────────
    let (_, failing) = run(
        &mut alice,
        &web,
        json!({ "command": ["sh", "-c", "exit 3"] }),
    )
    .await;
    let failed = ended(&app, &mut alice, &failing, 40).await;
    assert_eq!(
        (failed["status"].clone(), failed["exit_code"].clone()),
        (json!("failed"), json!(3))
    );

    // ── a long run, canceled ──────────────────────────────────────────────────────────────
    let (_, long) = run(
        &mut alice,
        &web,
        json!({ "command": ["sleep", "600"], "timeout_s": 900 }),
    )
    .await;
    let running = ended(&app, &mut alice, &long, 2).await;
    assert_eq!(running["status"], "running", "{running}");
    let long_id = long["id"].as_str().unwrap();
    let (status, _) = alice
        .call(
            Method::POST,
            &format!("/v1/jobs/runs/{long_id}/cancel"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let canceled = ended(&app, &mut alice, &long, 40).await;
    assert_eq!(canceled["status"], "canceled", "{canceled}");
    // An ended run stays as it ended.
    let (_, still) = alice
        .call(
            Method::POST,
            &format!("/v1/jobs/runs/{long_id}/cancel"),
            None,
        )
        .await;
    assert_eq!(still["status"], "canceled");

    // ── the list, and the same action through /v1/actions ────────────────────────────────
    let (status, list) = alice
        .call(Method::GET, &format!("/v1/jobs/runs?resource={web}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["runs"].as_array().map(Vec::len), Some(3), "{list}");
    let (status, by_action) = alice
        .call(
            Method::POST,
            "/v1/actions/jobs.runs.get",
            Some(json!({ "input": { "run": started["id"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{by_action}");
    assert_eq!(by_action["status"], "succeeded");

    // ── refusals: no command, another workspace, a resource placed nowhere ────────────────
    let (status, _) = run(&mut alice, &web, json!({ "command": [] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let mut bob = app.sign_in(&unique("jobs-other")).await;
    let (status, _) = bob
        .call(
            Method::GET,
            &format!("/v1/jobs/runs/{}", started["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = run(&mut bob, &web, json!({ "command": ["true"] })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // ── A-H19-14: the planted variable is nowhere the jobs plugin writes ─────────────────
    let pool = app.inspect();
    let programs: Vec<String> = [&started, &failing, &long]
        .iter()
        .filter_map(|s| s["program"].as_str().map(str::to_owned))
        .collect();
    let scan = || async {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT row_to_json(r)::text FROM p_jobs.runs r WHERE resource_id = $1",
        )
        .bind(&web)
        .fetch_all(pool)
        .await
        .unwrap();
        let events: Vec<String> =
            sqlx::query_scalar("SELECT data::text FROM one_outbox WHERE topic = $1")
                .bind(format!("jobs:{team}"))
                .fetch_all(pool)
                .await
                .unwrap();
        let program_states: Vec<String> =
            sqlx::query_scalar("SELECT state::text FROM one_program WHERE id = ANY($1)")
                .bind(&programs)
                .fetch_all(pool)
                .await
                .unwrap();
        assert!(!rows.is_empty() && !events.is_empty() && program_states.len() == 3);
        rows.iter()
            .chain(&events)
            .chain(&program_states)
            .filter(|t| t.contains(PLANTED))
            .count()
    };
    assert_eq!(
        scan().await,
        0,
        "a variable's value reached the jobs plugin's rows or events"
    );
    // The events tell the story: queued, started, ended, for every run.
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM one_outbox WHERE topic = $1 AND data->>'run_id' = $2 ORDER BY seq",
    )
    .bind(format!("jobs:{team}"))
    .bind(started["id"].as_str().unwrap())
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        kinds,
        ["job.run.queued", "job.run.started", "job.run.ended"]
    );
    // Known-bad control: a value written into a run's row is found by the same scan.
    sqlx::query("UPDATE p_jobs.runs SET tail = $2 WHERE id = $1")
        .bind(started["id"].as_str().unwrap())
        .bind(PLANTED)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(scan().await, 1, "the scan finds a planted value");
}

/// A-H19-9 (without interactive runs, which wait for H18): a run in a protected environment
/// (`production`, protected by default) needs `jobs:run-protected` besides `jobs:run` (spec 040
/// decision 20). A custom role holding `jobs:run` alone gets 403 there and starts nothing, while
/// its run in `development` starts (the control); an admin's run in `production` starts, and its
/// audit entry says it was protected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_in_a_protected_environment_needs_run_protected_and_is_audited() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("jobs-protected")).await;
    let (team, web, slug) = deployed(&app, &mut alice).await;
    let (status, row) = alice
        .call(Method::GET, &format!("/v1/resources/{web}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{row}");
    let target = row["placement"]["target"].as_str().unwrap().to_owned();
    let (status, dev) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "development", "kind": "app", "name": "web",
                "spec": { "image": format!("registry.ever.test/shop@{DIGEST}") },
                "placement": { "target": target },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{dev}");
    let dev = dev["id"].as_str().unwrap().to_owned();

    // ── a role that runs commands, but not in a protected environment ─────────────────────
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team}/roles/runner"),
            Some(json!({ "permissions": ["jobs:read", "jobs:run"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let mut carol = super::join(&app, &mut alice, &unique("carol"), "runner").await;
    let command = json!({ "command": ["bin/report"] });
    let (status, refused) = run(&mut carol, &web, command.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert!(
        refused.to_string().contains("jobs:run-protected"),
        "{refused}"
    );
    let started: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_jobs.runs WHERE resource_id = $1")
            .bind(&web)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(started, 0, "a refused run starts nothing");
    let (status, unprotected) = run(&mut carol, &dev, command.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{unprotected}");

    // ── an admin runs there: audited as protected ─────────────────────────────────────────
    let mut bob = super::join(&app, &mut alice, &unique("bob"), "admin").await;
    let (status, ran) = run(&mut bob, &web, command).await;
    assert_eq!(status, StatusCode::CREATED, "{ran}");
    let audited = |id: Value| {
        let pool = app.inspect().clone();
        async move {
            sqlx::query_scalar::<_, Value>(
                "SELECT data FROM one_audit WHERE action = 'jobs.run' AND target = $1",
            )
            .bind(id.as_str().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(audited(ran["id"].clone()).await["protected"], true);
    assert_eq!(audited(unprotected["id"].clone()).await["protected"], false);
}

/// On the fake target (spec 040 decision 16): `jobs.run` with `mode: exec` runs inside the ready
/// replica of `web` and ends with its command's exit code and output, and the target is told it is
/// an `exec` run; one with limits of its own is refused (400), since it counts against the
/// replica's. The audit entry names the mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_inside_a_replica_runs_there_and_takes_no_limits_of_its_own() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("jobs-exec")).await;
    let (_team, web, _slug) = deployed(&app, &mut alice).await;
    let token = format!("inside-{}", tag());
    let (status, started) = run(
        &mut alice,
        &web,
        json!({ "command": ["echo", token], "mode": "exec" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let row = ended(&app, &mut alice, &started, 40).await;
    assert_eq!(
        (
            row["status"].clone(),
            row["exit_code"].clone(),
            row["tail"].clone()
        ),
        (json!("succeeded"), json!(0), json!(token)),
        "{row}"
    );
    let (status, body) = alice
        .call(Method::GET, &format!("/v1/resources/{web}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let target = body["placement"]["target"].as_str().unwrap().to_owned();
    let fake = ever_one_plugin_deploy_fake::workload::shared();
    let inside: Vec<bool> = fake
        .runs(&target)
        .iter()
        .filter(|r| r.command.last() == Some(&token))
        .map(|r| r.exec)
        .collect();
    assert_eq!(
        inside,
        [true],
        "the target was asked for a run inside a replica"
    );

    let (status, refused) = run(
        &mut alice,
        &web,
        json!({ "command": ["echo", "x"], "mode": "exec", "cpu_millis": 500 }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("replica's limits"),
        "{refused}"
    );

    let mode: Value = sqlx::query_scalar(
        "SELECT data->'mode' FROM one_audit WHERE action = 'jobs.run' AND target = $1",
    )
    .bind(started["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(mode, "exec");
}
