//! Spec 040 / H19: what a node reports of its scheduled jobs becomes run rows. The agent sends a
//! `job.run.*` event for each attempt; `target-node` hands it on when the resource is placed on
//! that server's node target, in the event's workspace and environment, and the `jobs` plugin keeps
//! one row per run key. A report another server sends for the resource, or one for another
//! environment, is not kept.

use axum::http::{Method, StatusCode};
use ever_one_node_proto::NodeSinks;
use ever_one_node_proto::frame::Event;
use ever_one_node_proto::job::JobReport;
use serde_json::json;

use super::{server, tag, unique};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nodes_job_reports_become_run_rows_of_its_own_resources_only() {
    let Some(app) = super::super::app().await else {
        return;
    };
    let mut owner = app.sign_in(&unique("nodejobs")).await;
    let (server_id, _token) = server(&app, &mut owner).await;
    let target_id: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("nodejobs-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, resource) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "web",
                "spec": { "image": "ghcr.io/acme/shop:1.4" },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let resource_id = resource["id"].as_str().unwrap().to_owned();
    let environment = resource["environment_id"].as_str().unwrap().to_owned();
    let workspace: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_resources.resources WHERE id = $1")
            .bind(&resource_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();

    let report = |environment: &str, run_key: &str, state: &str| Event {
        kind: if state == "running" {
            "job.run.started".into()
        } else {
            "job.run.ended".into()
        },
        at_ms: 0,
        task: None,
        data: serde_json::to_value(JobReport {
            job: format!("{environment}/{resource_id}/cleanup"),
            workspace: workspace.clone(),
            resource: resource_id.clone(),
            run_key: run_key.to_owned(),
            occurrence_ms: 1_798_772_400_000,
            attempt: 1,
            release: String::new(),
            state: state.to_owned(),
            exit_code: (state != "running").then_some(0),
            reason: (state != "running").then(|| "completed".to_owned()),
            started_at_ms: Some(1_798_772_401_000),
            ended_at_ms: (state != "running").then_some(1_798_772_402_000),
            tail: None,
            error: None,
        })
        .unwrap(),
    };
    let sinks = app
        .assembled
        .composition
        .host
        .resources()
        .get::<NodeSinks>()
        .unwrap();
    let key = format!("job:{environment}/{resource_id}/cleanup:1798772400000:1");
    // Another server, or another environment, cannot file runs under this resource.
    sinks.event(
        "srv_01notthisservers00000000",
        &report(&environment, "forged-1", "succeeded"),
    );
    sinks.event(
        &server_id,
        &report("env_01other0000000000000000", "forged-2", "succeeded"),
    );
    sinks.event(&server_id, &report(&environment, &key, "running"));
    sinks.event(&server_id, &report(&environment, &key, "succeeded"));
    // The sink hands on in a task of its own: wait for the end.
    let rows = || async {
        sqlx::query_as::<_, (String, String, Option<String>, Option<String>, String)>(
            "SELECT run_key, status, target_id, node_or_pod, trigger FROM p_jobs.runs
              WHERE resource_id = $1 ORDER BY run_key",
        )
        .bind(&resource_id)
        .fetch_all(app.inspect())
        .await
        .unwrap()
    };
    for _ in 0..crate::e2e::looks(250) {
        if rows().await.iter().any(|r| r.1 == "succeeded") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    // The forged reports went first; give their tasks time to have been dropped.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let kept = rows().await;
    assert_eq!(
        kept,
        [(
            key,
            "succeeded".to_owned(),
            Some(target_id),
            Some(server_id),
            "schedule".to_owned()
        )]
    );
    let job: (String, bool) =
        sqlx::query_as("SELECT name, deleted_at IS NULL FROM p_jobs.jobs WHERE resource_id = $1")
            .bind(&resource_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(job, ("cleanup".to_owned(), true));
}
