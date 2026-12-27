//! Spec 027 / H06 decision 7: `noindex` and HSTS reach only their hosts, without a deploy. The
//! generated host of a non-production environment answers `X-Robots-Tag: noindex`; a domain whose
//! HSTS is on (`domains.hsts`) answers `Strict-Transport-Security` for a year. A route serving both
//! splits into a node route per rule (`~noindex`, `~hsts`); hosts without a rule keep the route's
//! id. Turning HSTS off sends the scope again without the header. A domain's `www`/apex setting
//! (`domains.redirect`) makes its name answer only a 308 to the other one.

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

/// A node route as sent: its id's suffix after the workload route's, its hosts, `noindex` and
/// its HSTS header.
type Sent = (String, Vec<String>, bool, Option<String>);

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

    /// Where the last scope's node route serving `host` sends every request on to.
    fn redirect_of(&self, host: &str) -> Option<String> {
        let all = self.0.lock().unwrap();
        all.last().unwrap()["state"]["http_routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["hosts"].as_array().unwrap().iter().any(|h| h == host))
            .and_then(|r| r["host_redirect"].as_str().map(str::to_owned))
    }

    /// The last scope's node routes, sorted by their id's suffix.
    fn rules(&self) -> Vec<Sent> {
        let all = self.0.lock().unwrap();
        let mut out: Vec<Sent> = all.last().unwrap()["state"]["http_routes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["id"]
                        .as_str()
                        .unwrap()
                        .split_once('~')
                        .map(|(_, s)| s.to_owned())
                        .unwrap_or_default(),
                    r["hosts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|h| h.as_str().unwrap().to_owned())
                        .collect(),
                    r["noindex"].as_bool().unwrap_or(false),
                    r["hsts"]
                        .as_bool()
                        .unwrap_or(false)
                        .then(|| ever_one_edge_api::HSTS.to_owned()),
                )
            })
            .collect();
        out.sort();
        out
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn noindex_and_hsts_reach_only_their_hosts_without_a_deploy() {
    let scratch = std::env::temp_dir().join(format!("one-hostrules-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("hostrules")).await;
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
            Some(json!({ "name": format!("rules-{t}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, resource) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "development", "kind": "app",
                "name": "web",
                "spec": {
                    "image": "ghcr.io/acme/shop:1.4",
                    "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
                    "routes": [{ "name": "web", "process": "web", "port": "http" }]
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
        "routes": [{ "name": "web", "process": "web", "port": "http" }],
    }))
    .unwrap();

    // The rollout: the generated host of a development environment is not indexed.
    let cx = TargetCx::new();
    let key = IdempotencyKey::derived(&format!("e2e-hostrules-{t}"));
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
    let first = edge.rules();
    assert_eq!(first.len(), 1, "{first:?}");
    let generated = first[0].1[0].clone();
    assert_eq!(
        first[0],
        (String::new(), vec![generated.clone()], true, None)
    );

    // A verified domain bound to the route, then HSTS on for it: each host keeps its own rule.
    let domain = format!("shop-{t}.example.com");
    let (status, d) = owner
        .call(Method::POST, "/v1/domains", Some(json!({ "name": domain })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{d}");
    sqlx::query(
        "UPDATE p_domains.domains SET status = 'verified', verified_at = now() WHERE name = $1",
    )
    .bind(&domain)
    .execute(pool)
    .await
    .unwrap();
    let (status, bound) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.bind",
            Some(json!({ "input": {
                "name": domain, "resource": resource_id, "environment": environment, "route": "web"
            } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    let hsts = |on: bool| json!({ "input": { "name": domain, "on": on } });
    let (status, turned) = owner
        .call(Method::POST, "/v1/actions/domains.hsts", Some(hsts(true)))
        .await;
    assert_eq!(status, StatusCode::OK, "{turned}");
    assert_eq!(turned["hsts"], true, "{turned}");
    // Another workspace cannot change it for this domain.
    let mut stranger = app.sign_in(&unique("hostrules-stranger")).await;
    let (status, refused) = stranger
        .call(Method::POST, "/v1/actions/domains.hsts", Some(hsts(false)))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    // Run here, not by a drain: parallel tests' drains would take each other's jobs.
    let refresh = app.jobs.handler("domains.edge-refresh").unwrap();
    let payload = json!({
        "workspace": subject.workspace.to_string(), "environment": environment,
        "resource": resource_id,
    });
    refresh.run(payload.clone()).await;
    let year = Some("max-age=31536000".to_owned());
    assert_eq!(
        edge.rules(),
        vec![
            ("hsts".to_owned(), vec![domain.clone()], false, year),
            ("noindex".to_owned(), vec![generated.clone()], true, None),
        ]
    );

    // HSTS off: the domain is served under the route's own id again, without the header.
    let (status, cleared) = owner
        .call(Method::POST, "/v1/actions/domains.hsts", Some(hsts(false)))
        .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    refresh.run(payload.clone()).await;
    assert_eq!(
        edge.rules(),
        vec![
            (String::new(), vec![domain.clone()], false, None),
            ("noindex".to_owned(), vec![generated.clone()], true, None),
        ]
    );
    let sent = edge.count();
    refresh.run(payload.clone()).await;
    assert_eq!(edge.count(), sent, "nothing changed: nothing is sent");

    // `to-www` makes the domain's name answer only a 308 to `www.<name>`, under a node route of its
    // own. A mode its name cannot take is refused by name, and another workspace's ask is not
    // found.
    let redirect = |mode: &str| json!({ "input": { "name": domain, "mode": mode } });
    let (status, refused) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.redirect",
            Some(redirect("to-apex")),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("not a www. name"), "{refused}");
    let (status, refused) = stranger
        .call(
            Method::POST,
            "/v1/actions/domains.redirect",
            Some(redirect("to-www")),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    let (status, chosen) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.redirect",
            Some(redirect("to-www")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{chosen}");
    assert_eq!(chosen["redirect"], "to-www", "{chosen}");
    refresh.run(payload.clone()).await;
    let www = format!("www.{domain}");
    assert_eq!(
        edge.rules(),
        vec![
            ("noindex".to_owned(), vec![generated.clone()], true, None),
            (format!("to-{www}"), vec![domain.clone()], false, None),
        ]
    );
    assert_eq!(edge.redirect_of(&domain), Some(www));
    assert_eq!(edge.redirect_of(&generated), None);

    // `none`: the name is served as bound again.
    let (status, _) = owner
        .call(
            Method::POST,
            "/v1/actions/domains.redirect",
            Some(redirect("none")),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    refresh.run(payload).await;
    assert_eq!(
        edge.rules(),
        vec![
            (String::new(), vec![domain.clone()], false, None),
            ("noindex".to_owned(), vec![generated], true, None),
        ]
    );
    assert_eq!(edge.redirect_of(&domain), None);
}
