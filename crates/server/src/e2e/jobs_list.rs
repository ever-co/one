//! A workspace's jobs and a run now, end to end (spec 040 / H19, decision 28): an `app` with two
//! scheduled jobs on the fake target is listed, filtered by state, shown with its next five
//! occurrences in its zone, and run now (`jobs.trigger`): a one-off run in the job's history, with
//! the job's own variable reaching the target while no program state holds it.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::jobs_scheduled::{placed, rolled_out};
use super::{App, Client, app, unique};

/// The names of the jobs `body` lists.
fn names(body: &Value) -> Vec<String> {
    let mut out: Vec<String> = body["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|j| j["name"].as_str().map(str::to_owned))
        .collect();
    out.sort();
    out
}

/// Drives `program` until the run `run` has ended; its row.
async fn ended(app: &App, client: &mut Client, program: &str, run: &str) -> Value {
    for _ in 0..super::looks(100) {
        app.drive_program(program).await;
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
    reason = "one story: list, filter, show, run now, its history, another team"
)]
async fn a_workspaces_jobs_are_listed_shown_and_run_now() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("jobs-list")).await;
    let (_team, project, target) = placed(&mut alice).await;
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "shop", "placement": { "target": target },
                "spec": {
                    "image": "registry.ever.test/shop@sha256:6666666666666666666666666666666666666666666666666666666666666666",
                    "processes": [{ "name": "web" }],
                    "jobs": [
                        { "name": "nightly", "command": ["bin/report"], "schedule": "0 2 * * *",
                          "timezone": "Europe/Berlin", "env": { "REPORT_DAY": "planted-day-7c1e" } },
                        { "name": "flush", "command": ["bin/flush"], "schedule": "@hourly" },
                    ],
                },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let resource = shop["id"].as_str().unwrap().to_owned();
    rolled_out(&app, &mut alice, &resource).await;
    app.drain_consumer("jobs.sync").await;

    // ── the list, and its filters ──────────────────────────────────────────────────────────
    let (status, all) = alice
        .call(Method::GET, &format!("/v1/jobs?resource={resource}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(names(&all), ["flush", "nightly"]);
    let id_of = |name: &str| {
        all["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["name"] == name)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (nightly, flush) = (id_of("nightly"), id_of("flush"));
    let (status, _) = alice
        .call(Method::POST, &format!("/v1/jobs/{flush}/suspend"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, suspended) = alice
        .call(
            Method::GET,
            &format!("/v1/jobs?resource={resource}&state=suspended"),
            None,
        )
        .await;
    assert_eq!(names(&suspended), ["flush"]);
    let (_, failing) = alice
        .call(
            Method::GET,
            &format!("/v1/jobs?resource={resource}&state=failing"),
            None,
        )
        .await;
    assert!(names(&failing).is_empty(), "{failing}");
    let (status, _) = alice.call(Method::GET, "/v1/jobs?state=broken", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // ── one job: its next five occurrences, read in its zone ──────────────────────────────
    let (status, shown) = alice
        .call(Method::GET, &format!("/v1/jobs/{nightly}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        (&shown["schedule"], &shown["timezone"], &shown["process"]),
        (&json!("0 2 * * *"), &json!("Europe/Berlin"), &json!("web"))
    );
    let next: Vec<&str> = shown["next"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(next.len(), 5, "{shown}");
    assert!(
        next.iter()
            .all(|t| t.ends_with("T01:00:00Z") || t.ends_with("T00:00:00Z")),
        "02:00 in Berlin: {next:?}"
    );
    let (_, paused) = alice
        .call(Method::GET, &format!("/v1/jobs/{flush}"), None)
        .await;
    assert_eq!(paused["next"], json!([]), "a suspended job fires nothing");

    // ── run now: the job's run, its own variable on the target, none in program state ─────
    let (status, started) = alice
        .call(
            Method::POST,
            &format!("/v1/jobs/{nightly}/trigger"),
            Some(json!({ "key": "now-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let run = started["id"].as_str().unwrap().to_owned();
    let program = started["program"].as_str().unwrap().to_owned();
    let row = ended(&app, &mut alice, &program, &run).await;
    assert_eq!(
        (
            &row["job_id"],
            &row["trigger"],
            &row["command"],
            &row["process"]
        ),
        (
            &json!(nightly),
            &json!("manual"),
            &json!(["bin/report"]),
            &json!("web")
        ),
        "{row}"
    );
    let fake = ever_one_plugin_deploy_fake::workload::shared();
    let sent = fake
        .runs(&target)
        .into_iter()
        .find(|r| r.command == ["bin/report"])
        .expect("the target ran it");
    assert!(
        sent.env_names.iter().any(|n| n == "REPORT_DAY"),
        "{:?}",
        sent.env_names
    );
    let state: String = sqlx::query_scalar("SELECT state::text FROM one_program WHERE id = $1")
        .bind(&program)
        .fetch_one(app.inspect())
        .await
        .unwrap();
    assert!(
        !state.contains("planted-day-7c1e"),
        "a variable's value in {state}"
    );
    let (status, again) = alice
        .call(
            Method::POST,
            &format!("/v1/jobs/{nightly}/trigger"),
            Some(json!({ "key": "now-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        (&again["id"], &again["replayed"]),
        (&json!(run), &json!(true))
    );
    let (_, history) = alice
        .call(Method::GET, &format!("/v1/jobs/{nightly}/runs"), None)
        .await;
    let ids: Vec<&str> = history["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert_eq!(ids, [run.as_str()]);

    // ── another team sees none of it ──────────────────────────────────────────────────────
    let mut bob = app.sign_in(&unique("jobs-list-other")).await;
    for (method, path) in [
        (Method::GET, format!("/v1/jobs/{nightly}")),
        (Method::POST, format!("/v1/jobs/{nightly}/trigger")),
    ] {
        let (status, _) = bob.call(method, &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let (_, theirs) = bob.call(Method::GET, "/v1/jobs", None).await;
    assert!(names(&theirs).is_empty(), "{theirs}");
}
