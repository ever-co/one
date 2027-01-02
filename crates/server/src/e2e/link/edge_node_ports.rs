//! Spec 027 / H06 decision 16 (One's side): a workload's layer-4 routes reach its node on node
//! ports One allocates. A node whose agent reports no `layer4` edge module refuses them by name.
//! Otherwise each route gets the port it asks for, or the lowest free one of the server's range,
//! and keeps it across rollouts. TLS routes share an asked port with other TLS routes only; a route
//! that goes gives its port back, and so does a destroyed workload.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, Subject, TargetCx, TargetDirectory, TargetError, TargetKind, TargetRow,
    WorkloadTarget, WorkloadTargets,
};
use ever_one_node_proto::{Command, Outcome};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{CommandHandler, Handlers, Transport};
use serde_json::{Value, json};

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

/// The node's edge: takes every scope and keeps what it was sent, by scope.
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
    /// The layer-4 routes of the last scope sent for `resource`, by the route's name.
    fn l4(&self, resource: &str) -> Vec<(String, Value)> {
        let all = self.0.lock().unwrap();
        let last = all
            .iter()
            .rev()
            .find(|p| p["scope"].as_str().is_some_and(|s| s.contains(resource)))
            .unwrap();
        last["state"]["l4_routes"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                let name = r["id"]
                    .as_str()
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_owned();
                (name, r)
            })
            .collect()
    }
}

fn workload(routes: &Value) -> Workload {
    let image = json!({
        "registry": "ghcr.io", "repository": "acme/db",
        "digest": format!("sha256:{}", "b".repeat(64)),
    });
    serde_json::from_value(json!({
        "processes": [{
            "name": "db",
            "image": image,
            "ports": [
                { "name": "pg", "port": 5432, "expose": "public" },
                { "name": "stats", "port": 8125, "protocol": "udp", "expose": "public" },
            ],
            "replicas": 1,
        }],
        "l4_routes": routes,
    }))
    .unwrap()
}

/// Plans and applies `workload` for `subject`, retrying while the node is busy: the apply's error.
async fn roll_out(
    adapter: &Arc<dyn WorkloadTarget>,
    target: &TargetRow,
    subject: &Subject,
    workload: &Workload,
    key: &str,
) -> Result<(), TargetError> {
    let cx = TargetCx::new();
    let observed = adapter.observe(&cx, target, subject).await?;
    let plan = adapter.plan(&cx, target, workload, &observed).await?;
    for _ in 0..crate::e2e::looks(200) {
        match adapter
            .apply(&cx, target, &plan, IdempotencyKey::derived(key))
            .await
        {
            Ok(_) => return Ok(()),
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => return Err(e),
        }
    }
    panic!("the apply never finished");
}

async fn held(pool: &sqlx::PgPool, target: &str) -> Vec<(String, String, i32)> {
    sqlx::query_as(
        "SELECT route, protocol, node_port FROM p_target_node.node_ports
          WHERE target_id = $1 ORDER BY node_port, route",
    )
    .bind(target)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::too_many_lines,
    reason = "one story on one node: the refusal, the allocation, its keeping, sharing and return"
)]
async fn layer4_routes_get_node_ports_of_their_own() {
    let scratch = std::env::temp_dir().join(format!("one-node-ports-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("node-ports")).await;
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
            Some(json!({ "name": format!("ports-{t}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let mut subjects = Vec::new();
    for name in ["db", "cache"] {
        let (status, resource) = owner
            .call(
                Method::POST,
                "/v1/resources",
                Some(json!({
                    "project": project["slug"], "environment": "production", "kind": "app",
                    "name": name,
                    "spec": {
                        "image": "ghcr.io/acme/db:1",
                        "processes": [{ "name": "db", "ports": [{ "name": "pg", "port": 5432 }] }],
                    },
                    "placement": { "target": target_id },
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{resource}");
        subjects.push(resource);
    }

    let resources = app.assembled.composition.host.resources();
    let adapter = resources
        .get::<WorkloadTargets>()
        .unwrap()
        .require(TargetKind::Node)
        .unwrap();
    let mut target = resources
        .get::<TargetDirectory>()
        .unwrap()
        .resolve(&target_id)
        .await
        .unwrap()
        .unwrap();
    let subject = |r: &Value| {
        Subject::new(
            target.workspace.unwrap(),
            project["id"].as_str().unwrap(),
            r["environment_id"].as_str().unwrap(),
            r["id"].as_str().unwrap(),
        )
    };
    let (db, cache) = (subject(&subjects[0]), subject(&subjects[1]));
    let (db_id, cache_id) = (db.resource.clone(), cache.resource.clone());
    let routes = json!([
        { "name": "sql", "process": "db", "port": "pg", "node_port": 15432, "tls": "passthrough",
          "ip_allow": ["203.0.113.0/24"] },
        { "name": "plain", "process": "db", "port": "pg" },
        { "name": "stats", "process": "db", "port": "stats" },
    ]);

    // The node's agent reports no layer-4 module (the stock edge image): refused by name, and
    // nothing is allocated.
    let refused = roll_out(
        &adapter,
        &target,
        &db,
        &workload(&routes),
        &format!("ports-{t}-0"),
    )
    .await
    .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("layer-4 route `sql`: this server's edge has no layer-4 module"),
        "{refused}"
    );
    assert_eq!(
        held(pool, &target_id).await,
        [] as [(String, String, i32); 0]
    );

    // An edge with the module (as its agent reports it, `extra.edge.modules`).
    target.capabilities.edge_modules = vec!["layer4".to_owned()];
    roll_out(
        &adapter,
        &target,
        &db,
        &workload(&routes),
        &format!("ports-{t}-1"),
    )
    .await
    .unwrap();
    assert_eq!(
        held(pool, &target_id).await,
        [
            ("plain".to_owned(), "tcp".to_owned(), 10_000),
            ("stats".to_owned(), "udp".to_owned(), 10_000),
            ("sql".to_owned(), "tcp".to_owned(), 15_432),
        ],
        "the asked port, and the lowest free one per transport"
    );
    let sent = edge.l4(&db_id);
    let by = |name: &str| sent.iter().find(|(n, _)| n == name).unwrap().1.clone();
    let sql = by("sql");
    assert_eq!(sql["node_port"], 15_432, "{sql}");
    assert_eq!(sql["tls"]["kind"], "passthrough", "{sql}");
    assert_eq!(sql["ip_allow"], json!(["203.0.113.0/24"]), "{sql}");
    assert!(
        !sql["hosts"].as_array().unwrap().is_empty(),
        "its generated host: {sql}"
    );
    assert_eq!(sql["upstreams"][0]["port"], 5432, "{sql}");
    assert_eq!(
        (
            by("plain")["node_port"].clone(),
            by("stats")["protocol"].clone()
        ),
        (json!(10_000), json!("udp"))
    );

    // A second rollout keeps every port; the route that goes gives its port back.
    let fewer = json!([routes[0].clone(), routes[2].clone()]);
    roll_out(
        &adapter,
        &target,
        &db,
        &workload(&fewer),
        &format!("ports-{t}-2"),
    )
    .await
    .unwrap();
    assert_eq!(
        held(pool, &target_id).await,
        [
            ("stats".to_owned(), "udp".to_owned(), 10_000),
            ("sql".to_owned(), "tcp".to_owned(), 15_432),
        ]
    );
    assert_eq!(edge.l4(&db_id).len(), 2);

    // Another workload on the server: a plain route cannot take the TLS route's port; a TLS one
    // shares it; one asking for nothing gets the lowest free port.
    let clashing = json!([{ "name": "raw", "process": "db", "port": "pg", "node_port": 15432 }]);
    let refused = roll_out(
        &adapter,
        &target,
        &cache,
        &workload(&clashing),
        &format!("ports-{t}-3"),
    )
    .await
    .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("node port 15432 on this server is another route's"),
        "{refused}"
    );
    let shared = json!([
        { "name": "tls", "process": "db", "port": "pg", "node_port": 15432, "tls": "terminate" },
        { "name": "next", "process": "db", "port": "pg" },
    ]);
    roll_out(
        &adapter,
        &target,
        &cache,
        &workload(&shared),
        &format!("ports-{t}-4"),
    )
    .await
    .unwrap();
    let cache_sent = edge.l4(&cache_id);
    assert_eq!(cache_sent.len(), 2, "{cache_sent:?}");
    let next = cache_sent.iter().find(|(n, _)| n == "next").unwrap();
    assert_eq!(
        next.1["node_port"], 10_000,
        "the plain TCP port went back: {next:?}"
    );
    let tls = cache_sent.iter().find(|(n, _)| n == "tls").unwrap();
    assert_eq!(
        (tls.1["node_port"].clone(), tls.1["tls"]["kind"].clone()),
        (json!(15_432), json!("terminate"))
    );

    // A destroyed workload gives its ports back.
    adapter
        .destroy(
            &TargetCx::new(),
            &target,
            &cache,
            IdempotencyKey::derived(&format!("ports-{t}-5")),
        )
        .await
        .unwrap();
    assert_eq!(
        held(pool, &target_id).await,
        [
            ("stats".to_owned(), "udp".to_owned(), 10_000),
            ("sql".to_owned(), "tcp".to_owned(), 15_432),
        ]
    );
}
