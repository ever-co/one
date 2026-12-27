//! Spec 027 / H06 decision 7a (A-H06-11 on One's side): a route's maintenance flag
//! reaches the nodes without a deploy. `domains.maintenance` sets it for a resource's routes, or
//! one of them, with a line for visitors; it queues `domains.edge-refresh`, which sends the scope
//! again with the maintenance page on the route (the message as text, `Retry-After`), and
//! `domains.routes` shows it. Clearing it sends the scope without the page. Another workspace
//! cannot see or set it, and a route the resource does not declare is refused.
//!
//! Decision 7a: the release's error page reaches its route, the installation's
//! default the codes it leaves out, and both stay through the refresh.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, Subject, TargetCx, TargetDirectory, TargetKind, WorkloadTargets,
};
use ever_one_node_proto::{Command, Outcome};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{CommandHandler, Handlers, Transport};
use serde_json::{Value, json};

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

/// The node's edge: takes every scope and keeps what it was sent.
#[derive(Default)]
struct Recorded(Mutex<Vec<Value>>);

#[async_trait]
impl CommandHandler for Recorded {
    async fn handle(&self, command: &Command) -> Outcome {
        self.0.lock().unwrap().push(command.payload.clone());
        Outcome::Ok {
            value: json!({ "applied": true }),
        }
    }
}

impl Recorded {
    fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// The last scope's routes: each one's maintenance (null when none).
    fn maintenance(&self) -> Vec<Value> {
        let all = self.0.lock().unwrap();
        all.last().unwrap()["state"]["http_routes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.get("maintenance").cloned().unwrap_or(Value::Null))
            .collect()
    }

    /// The last scope's error pages of the route whose id ends with `route`.
    fn error_pages(&self, route: &str) -> Value {
        let all = self.0.lock().unwrap();
        all.last().unwrap()["state"]["http_routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| {
                r["id"]
                    .as_str()
                    .and_then(|id| id.split('~').next())
                    .is_some_and(|id| id.ends_with(route))
            })
            .map(|r| r["error_pages"].clone())
            .unwrap()
    }

    /// The release's page on `api`, the installation's elsewhere.
    fn assert_error_pages(&self) {
        let api = self.error_pages("/api");
        assert_eq!(api["502"], "<p>Back soon</p>", "{api}");
        assert!(
            api["503"].as_str().unwrap().contains("Service unavailable"),
            "{api}"
        );
        let web = self.error_pages("/web");
        assert!(
            web["502"].as_str().unwrap().contains("Bad gateway"),
            "{web}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_maintenance_flag_reaches_the_nodes_without_a_deploy() {
    let scratch = std::env::temp_dir().join(format!("one-maintenance-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("maintenance")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let edge = Arc::new(Recorded::default());
    let _node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new().with(ever_one_node_proto::command::EDGE_APPLY, edge.clone()),
        Some(Arc::new(FakeEngine::new())),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
    let target_id: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(pool)
            .await
            .unwrap();

    let t = tag();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("maint-{t}"), "kind": "app" })),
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
                "spec": {
                    "image": "ghcr.io/acme/shop:1.4",
                    "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
                    "routes": [
                        { "name": "web", "process": "web", "port": "http" },
                        { "name": "api", "process": "web", "port": "http", "path": "/api",
                          "error_pages": { "502": "<p>Back soon</p>" } }
                    ]
                },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let resource_id = resource["id"].as_str().unwrap().to_owned();
    let environment = resource["environment_id"].as_str().unwrap().to_owned();

    let resources = app.assembled.composition.host.resources();
    let adapter = resources
        .get::<WorkloadTargets>()
        .unwrap()
        .require(TargetKind::Node)
        .unwrap();
    let target = resources
        .get::<TargetDirectory>()
        .unwrap()
        .resolve(&target_id)
        .await
        .unwrap()
        .unwrap();
    let subject = Subject::new(
        target.workspace.unwrap(),
        project["id"].as_str().unwrap(),
        environment.as_str(),
        resource_id.as_str(),
    );
    let workload: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": {
                "registry": "ghcr.io", "repository": "acme/shop",
                "digest": format!("sha256:{}", "a".repeat(64)),
            },
            "ports": [{ "name": "http", "port": 8080 }],
            "replicas": 1,
        }],
        "routes": [
            { "name": "web", "process": "web", "port": "http" },
            { "name": "api", "process": "web", "port": "http", "path": "/api",
              "error_pages": { "502": "<p>Back soon</p>" } }
        ],
    }))
    .unwrap();

    // The rollout: no route is in maintenance.
    let cx = TargetCx::new();
    let key = IdempotencyKey::derived(&format!("e2e-maintenance-{t}"));
    let observed = adapter.observe(&cx, &target, &subject).await.unwrap();
    let plan = adapter
        .plan(&cx, &target, &workload, &observed)
        .await
        .unwrap();
    let mut applied = false;
    for _ in 0..crate::e2e::looks(200) {
        match adapter.apply(&cx, &target, &plan, key.clone()).await {
            Ok(_) => {
                applied = true;
                break;
            }
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the apply failed: {e}"),
        }
    }
    assert!(applied, "the apply never finished");
    assert_eq!(edge.count(), 1);
    assert!(edge.maintenance().iter().all(Value::is_null));
    edge.assert_error_pages();

    let flag = |input: Value| json!({ "input": input });
    // Refused: a route the resource does not declare, and a message of two lines.
    for (input, want) in [
        (
            json!({ "resource": resource_id, "route": "admin", "on": true }),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({ "resource": resource_id, "on": true, "message": "two\nlines" }),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, refused) = owner
            .call(
                Method::POST,
                "/v1/actions/domains.maintenance",
                Some(flag(input)),
            )
            .await;
        assert_eq!(status, want, "{refused}");
    }
    // Another workspace neither sets it nor sees the resource.
    let mut stranger = app.sign_in(&unique("maintenance-stranger")).await;
    let (status, refused) = stranger
        .call(
            Method::POST,
            "/v1/actions/domains.maintenance",
            Some(flag(json!({ "resource": resource_id, "on": true }))),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");

    // On, for every route, with a line for visitors: a refresh sends the page without a deploy.
    let (status, set) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.maintenance",
            Some(flag(json!({
                "resource": resource_id, "on": true, "message": "Back at <b>5pm</b>"
            }))),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_job WHERE kind = 'domains.edge-refresh' AND payload->>'resource' = $1",
    )
    .bind(&resource_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(queued >= 1, "setting the flag queued a refresh");
    // Run here, not by a drain: parallel tests' drains would take each other's jobs.
    let refresh = app.jobs.handler("domains.edge-refresh").unwrap();
    let payload = json!({
        "workspace": subject.workspace.to_string(), "environment": environment,
        "resource": resource_id,
    });
    refresh.run(payload.clone()).await;
    assert_eq!(edge.count(), 2, "sent again");
    edge.assert_error_pages();
    let pages = edge.maintenance();
    assert_eq!(pages.len(), 2, "{pages:?}");
    for m in &pages {
        assert_eq!(m["retry_after_s"], 300, "{m}");
        let page = m["page"].as_str().unwrap();
        assert!(page.contains("Back at &lt;b&gt;5pm&lt;/b&gt;"), "{page}");
    }
    let (status, routes) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.routes",
            Some(json!({ "input": { "resource": resource_id } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{routes}");
    for r in routes.as_array().unwrap() {
        assert_eq!(r["maintenance"]["message"], "Back at <b>5pm</b>", "{r}");
    }

    // Off for `api` only: the scope goes again with the page on `web` alone.
    let (status, cleared) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.maintenance",
            Some(flag(
                json!({ "resource": resource_id, "route": "api", "on": false }),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    refresh.run(payload.clone()).await;
    assert_eq!(edge.count(), 3);
    let all = edge.0.lock().unwrap().last().unwrap()["state"]["http_routes"].clone();
    for r in all.as_array().unwrap() {
        let id = r["id"].as_str().unwrap();
        let on = !r.get("maintenance").unwrap_or(&Value::Null).is_null();
        let api = id.split('~').next().unwrap().ends_with("/api");
        assert_eq!(on, !api, "{id}: {r}");
    }
    // Nothing changed: nothing is sent.
    refresh.run(payload).await;
    assert_eq!(edge.count(), 3);
}
