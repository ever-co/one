//! Spec 027 / H06 decision 10b (A-H06-13): the installation's wildcard for its production zone is
//! issued by One by DNS-01 through the installation's own DNS connection (the local ACME directory
//! of `e2e::acme_dns01`), kept without a workspace, and sent only to a platform node (a target
//! without a workspace) for the generated hosts it serves. The team's own node serving the same
//! workload never gets its key, and no frame a node is sent holds the DNS token. The node here is
//! the team's; the same node seen as a platform target is the control.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, Subject, TargetCx, TargetDirectory, TargetKind, TargetRow, WorkloadTarget,
    WorkloadTargets,
};
use ever_one_node_proto::{Command, Outcome};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{CommandHandler, Handlers, Transport};
use serde_json::{Value, json};

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

/// The installation zone's token comes from a variable the settings name; CI sets this one.
const TOKEN_ENV: &str = "ONE_E2E_HOSTING_URL_KEY";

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

    fn all(&self) -> Vec<Value> {
        self.0.lock().unwrap().clone()
    }

    /// The last scope sent: its routes' TLS kinds and its certificates.
    fn last(&self) -> (Vec<String>, Vec<Value>) {
        let all = self.0.lock().unwrap();
        let state = &all.last().unwrap()["state"];
        let kinds = state["http_routes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["tls"]["kind"].as_str().unwrap_or_default().to_owned())
            .collect();
        let certificates = state["certificates"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        (kinds, certificates)
    }
}

/// Applies `workload` to `target` as `subject` until the node takes it.
async fn deploy(
    adapter: &Arc<dyn WorkloadTarget>,
    target: &TargetRow,
    subject: &Subject,
    workload: &Workload,
    key: &str,
) {
    let cx = TargetCx::new();
    let observed = adapter.observe(&cx, target, subject).await.unwrap();
    let plan = adapter
        .plan(&cx, target, workload, &observed)
        .await
        .unwrap();
    for _ in 0..crate::e2e::looks(200) {
        match adapter
            .apply(&cx, target, &plan, IdempotencyKey::derived(key))
            .await
        {
            Ok(_) => return,
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the apply failed: {e}"),
        }
    }
    panic!("the apply never finished");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_installations_wildcard_reaches_platform_nodes_only() {
    let Ok(token) = std::env::var(TOKEN_ENV) else {
        assert!(std::env::var_os("CI").is_none(), "CI sets {TOKEN_ENV}");
        eprintln!("{TOKEN_ENV} not set; skipping");
        return;
    };
    if token.trim().is_empty() {
        eprintln!("{TOKEN_ENV} is empty; skipping");
        return;
    }
    let (directory, ca) = crate::e2e::acme_dns01::start().await;
    let t = tag();
    // The installation's zone holds the production zone; the other environments' zone is
    // elsewhere, so there is one wildcard to issue.
    let iz = format!("i{t}.example.net");
    let prod = format!("p.{iz}");
    let wildcard = format!("*.{prod}");
    let scratch = std::env::temp_dir().join(format!("one-edgeinst-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({
            // The zones and the resolver are the fake's (a served app has no DNS plugin of its own).
            "dns-fake": { "enabled": true },
            "domains": {
                "acme_directory": directory,
                "prod_zone": prod,
                "nonprod_zone": format!("n{t}.example.org"),
                "installation_dns": [{ "provider": "fake", "zone": iz, "token_env": TOKEN_ENV }],
            },
        }),
    )
    .await
    else {
        return;
    };
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("edgeinst")).await;
    let (server_id, node_token) = server(&app, &mut owner).await;
    let edge = Arc::new(Recorded::default());
    let _node = agent_with(
        &base(&app),
        &node_token,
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

    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("inst-{t}"), "kind": "app" })),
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
    let team_node = resources
        .get::<TargetDirectory>()
        .unwrap()
        .resolve(&target_id)
        .await
        .unwrap()
        .unwrap();
    assert!(team_node.workspace.is_some(), "the team's own node");
    let subject = Subject::new(
        team_node.workspace.unwrap(),
        project["id"].as_str().unwrap(),
        environment.as_str(),
        resource_id.as_str(),
    );
    let workload: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": {
                "registry": "ghcr.io", "repository": "acme/shop",
                "digest": format!("sha256:{}", "b".repeat(64)),
            },
            "ports": [{ "name": "http", "port": 8080 }],
            "replicas": 1,
        }],
        "routes": [{ "name": "web", "process": "web", "port": "http" }],
    }))
    .unwrap();

    // The team's node serves the generated host by ACME on the node.
    deploy(
        &adapter,
        &team_node,
        &subject,
        &workload,
        &format!("e2e-edgeinst-{t}"),
    )
    .await;
    assert_eq!(edge.count(), 1);
    let (kinds, certificates) = edge.last();
    assert_eq!(kinds, ["acme"]);
    assert_eq!(certificates, [] as [serde_json::Value; 0]);
    let generated: String = sqlx::query_scalar(
        "SELECT host FROM p_domains.served_hosts WHERE target_id = $1 AND workspace_id = $2",
    )
    .bind(&target_id)
    .bind(subject.workspace.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(generated.ends_with(&format!(".{prod}")), "{generated}");

    // One issues the wildcard through the installation's zone: the challenge is written there,
    // seen, answered, and the certificate kept without a workspace. Tests that issue take turns:
    // each one's run drops the installation orders its own settings do not want.
    let turn = crate::e2e::acme_dns01::ISSUING.lock().await;
    let connection: String = sqlx::query_scalar(
        "SELECT id FROM p_domains.dns_providers WHERE zone = $1 AND workspace_id IS NULL",
    )
    .bind(&iz)
    .fetch_one(pool)
    .await
    .unwrap();
    let issue = app.jobs.handler("domains.certificates-issue").unwrap();
    let sync = app.jobs.handler("domains.dns-sync").unwrap();
    let kept = || async {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT chain_pem, key_sealed, trust_scope FROM p_domains.certificates
              WHERE workspace_id IS NULL AND host = $1 AND source = 'installation-wildcard'",
        )
        .bind(&wildcard)
        .fetch_optional(pool)
        .await
        .unwrap()
    };
    let mut found = None;
    for _ in 0..crate::e2e::looks(300) {
        issue.run(json!({})).await;
        sync.run(json!({ "connection": connection })).await;
        sqlx::query(
            "UPDATE p_domains.acme_orders SET next_at = now()
              WHERE workspace_id IS NULL AND host = $1",
        )
        .bind(&wildcard)
        .execute(pool)
        .await
        .unwrap();
        found = kept().await;
        if found.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let (chain, key_sealed, scope) = found.expect("the installation's wildcard issued by DNS-01");
    assert!(ca.lock().unwrap().valid, "the CA saw the challenge");
    assert_eq!(scope, "installation");
    assert!(
        !key_sealed.contains("PRIVATE KEY"),
        "the key is kept sealed"
    );
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_domains.acme_orders WHERE host = $1")
            .bind(&wildcard)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(left, 0, "the order is over");
    sync.run(json!({ "connection": connection })).await;
    assert!(
        crate::e2e::acme_dns01::txt(&format!("_acme-challenge.{prod}"))
            .await
            .is_empty(),
        "the challenge record went"
    );
    // A second run wants nothing more: the certificate lasts beyond the renewal window.
    issue.run(json!({})).await;
    let again: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_domains.acme_orders WHERE host = $1")
            .bind(&wildcard)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(again, 0, "no new order while the certificate is fresh");
    drop(turn);

    // The resources served in the zone are refreshed. The team's node is sent nothing new: its
    // workspace's routes are not served with the installation's key.
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_job WHERE kind = 'domains.edge-refresh' AND payload->>'resource' = $1",
    )
    .bind(&resource_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(queued >= 1, "the issued wildcard queued a refresh");
    let refresh = app.jobs.handler("domains.edge-refresh").unwrap();
    refresh
        .run(json!({
            "workspace": subject.workspace.to_string(), "environment": environment,
            "resource": resource_id,
        }))
        .await;
    assert_eq!(edge.count(), 1, "the team's node is sent nothing new");

    // The control: the same node as a platform target serves the generated host with the
    // installation's wildcard, sent with its key.
    let mut platform_node = team_node.clone();
    platform_node.workspace = None;
    deploy(
        &adapter,
        &platform_node,
        &subject,
        &workload,
        &format!("e2e-edgeinst-platform-{t}"),
    )
    .await;
    assert_eq!(edge.count(), 2);
    let (kinds, certificates) = edge.last();
    assert_eq!(kinds, ["certificate"]);
    assert_eq!(certificates.len(), 1, "{certificates:?}");
    assert_eq!(certificates[0]["hosts"], json!([generated]));
    assert_eq!(certificates[0]["chain_pem"], json!(chain));
    assert!(
        certificates[0]["key_pem"]
            .as_str()
            .is_some_and(|k| k.contains("PRIVATE KEY")),
        "the key is sent to the platform node"
    );

    // Only the platform node's scope held the key; no frame held the DNS token.
    let frames = edge.all();
    assert!(!frames[0].to_string().contains("PRIVATE KEY"));
    for frame in &frames {
        assert!(
            !frame.to_string().contains(token.trim()),
            "a DNS token in a frame"
        );
    }
}
