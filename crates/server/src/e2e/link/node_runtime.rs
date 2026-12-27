//! The node runtime end to end (spec 026 / H05) on the assembled app: a workload on a server runs
//! through its agent's link. The `node` adapter plans against what the node reports, applies once
//! per key (a task on the node, waited for through `task.status`), observes and destroys; the agent
//! reconciles its engine (the fake one here: the Docker provider has its own smoke on a real
//! engine).

use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, LogQuery, Observed, PlanAction, ProcessState, Subject, TargetCx,
    TargetDirectory, TargetError, TargetKind, TargetRow, WorkloadTarget, WorkloadTargets,
};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{Handlers, Transport};
use serde_json::json;

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

fn workload(digest: char, replicas: u32) -> Workload {
    serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": {
                "registry": "ghcr.io",
                "repository": "acme/web",
                "digest": format!("sha256:{}", digest.to_string().repeat(64)),
            },
            "env": [{ "name": "MODE", "value": "e2e" }],
            "ports": [{ "name": "http", "port": 8080 }],
            "replicas": replicas,
        }],
    }))
    .unwrap()
}

/// Applies `desired` under `key` the way a program does: a transient answer is asked again with
/// the same key.
async fn apply(
    adapter: &dyn WorkloadTarget,
    target: &TargetRow,
    subject: &Subject,
    desired: &Workload,
    key: &IdempotencyKey,
) -> (ever_one_deploy_api::workload_target::Applied, Observed) {
    let cx = TargetCx::new();
    let before = adapter.observe(&cx, target, subject).await.unwrap();
    let plan = adapter.plan(&cx, target, desired, &before).await.unwrap();
    for _ in 0..crate::e2e::looks(200) {
        match adapter.apply(&cx, target, &plan, key.clone()).await {
            Ok(applied) => {
                let now = adapter.observe(&cx, target, subject).await.unwrap();
                return (applied, now);
            }
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the apply failed: {e}"),
        }
    }
    panic!("the apply never finished");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workload_runs_on_a_server_through_its_agent() {
    let scratch = std::env::temp_dir().join(format!("one-noderun-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("noderun")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    // The agent's own wiring (apply, observe, logs, the supervisor and the status push), on
    // an in-process engine.
    let engine = Arc::new(FakeEngine::new());
    let node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        Some(engine.clone()),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;

    let resources = app.assembled.composition.host.resources();
    let adapter = resources
        .get::<WorkloadTargets>()
        .unwrap()
        .require(TargetKind::Node)
        .unwrap();
    let target_id: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let target = resources
        .get::<TargetDirectory>()
        .unwrap()
        .resolve(&target_id)
        .await
        .unwrap()
        .unwrap();
    assert!(target.capabilities.protocols.tcp && target.capabilities.logs);
    let subject = Subject::new(
        target.workspace.unwrap(),
        format!("prj_{}", tag()),
        "env_e2e",
        format!("res_{}", tag()),
    );
    let cx = TargetCx::new();
    assert!(
        adapter
            .observe(&cx, &target, &subject)
            .await
            .unwrap()
            .is_absent()
    );

    // Two replicas, applied once: running on the node, on the environment's network.
    let desired = workload('1', 2);
    let key = IdempotencyKey::derived(&format!("e2e-noderun-{}", tag()));
    let (applied, now) = apply(adapter.as_ref(), &target, &subject, &desired, &key).await;
    assert!(!applied.replayed);
    assert_eq!(applied.changed, ["web"]);
    assert!(now.converged(&desired), "{now:?}");
    assert_eq!(now.process("web").unwrap().state, ProcessState::Running);
    let web0 = ever_one_runner_agent::engine::Engine::containers(engine.as_ref())
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.labels.get("ever.process").is_some_and(|p| p == "web"))
        .unwrap();
    assert_eq!(
        engine.spec(&web0.name).unwrap().network,
        format!("ever-{}-env_e2e", subject.project)
    );

    // The replicas' first lines, read on the node through the link, resumable by cursor.
    let query = LogQuery {
        process: Some("web".into()),
        ..LogQuery::default()
    };
    let lines = adapter
        .logs(&cx, &target, &subject, query.clone())
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(lines.len(), 4, "two lines per replica: {lines:?}");
    let rest = adapter
        .logs(
            &cx,
            &target,
            &subject,
            LogQuery {
                after: Some(lines[1].cursor.clone()),
                ..query
            },
        )
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(rest, lines[2..]);

    // The same key again: a replay, nothing changes.
    let (again, _) = apply(adapter.as_ref(), &target, &subject, &desired, &key).await;
    assert!(again.replayed && again.changed.is_empty());

    // A new image under a new key replaces the replicas; the plan said so.
    let next = workload('2', 2);
    let plan = adapter.plan(&cx, &target, &next, &now).await.unwrap();
    assert_eq!(plan.process("web").unwrap().action, PlanAction::Replace);
    let key2 = IdempotencyKey::derived(&format!("e2e-noderun-2-{}", tag()));
    let (_, mut replaced) = apply(adapter.as_ref(), &target, &subject, &next, &key2).await;
    // A rolling replace (the default): a new replica starts, an old one is drained once a new
    // one is ready, one at a time, so it converges a few supervisor ticks and drains later.
    for _ in 0..crate::e2e::looks(250) {
        if replaced.converged(&next) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        replaced = adapter.observe(&cx, &target, &subject).await.unwrap();
    }
    assert!(replaced.converged(&next), "{replaced:?}");

    // Destroy: nothing of the workload is left.
    let gone = IdempotencyKey::derived(&format!("e2e-noderun-gone-{}", tag()));
    let mut destroyed = false;
    for _ in 0..crate::e2e::looks(200) {
        match adapter.destroy(&cx, &target, &subject, gone.clone()).await {
            Ok(()) => {
                destroyed = true;
                break;
            }
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the destroy failed: {e}"),
        }
    }
    assert!(destroyed);
    assert!(
        adapter
            .observe(&cx, &target, &subject)
            .await
            .unwrap()
            .is_absent()
    );

    // An agent that is gone is unreachable, not a failure.
    node.stop().await;
    link_mode(&mut owner, &server_id, "offline", 10).await;
    assert!(matches!(
        adapter.observe(&cx, &target, &subject).await,
        Err(TargetError::Unreachable(_))
    ));
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Decision 12a / A-H05-13: a resource placed on a server turns `running` from the node's own
/// push, with no rollout to report it; a crash turns it `degraded` within seconds; a node cannot
/// report a workload that is not placed on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resource_on_a_server_takes_its_phase_from_the_nodes_push() {
    let scratch = std::env::temp_dir().join(format!("one-nodestatus-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("nodestatus")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let engine = Arc::new(FakeEngine::new());
    let node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        Some(engine.clone()),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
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
            Some(json!({ "name": format!("status-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let digest = format!("sha256:{}", "1".repeat(64));
    let (status, resource) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "web", "spec": { "image": format!("registry.ever.test/shop@{digest}") },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let id = resource["id"].as_str().unwrap().to_owned();

    // Run the resource's workload on the node through the adapter, as a rollout would.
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
        resource["project_id"].as_str().unwrap(),
        resource["environment_id"].as_str().unwrap(),
        id.as_str(),
    );
    let desired = workload('1', 1);
    let key = IdempotencyKey::derived(&format!("e2e-status-{}", tag()));
    apply(adapter.as_ref(), &target, &subject, &desired, &key).await;

    let mut seen = String::new();
    for _ in 0..crate::e2e::looks(100) {
        seen = phase(&mut owner, &id).await;
        if seen == "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(seen, "running", "the node's push made the resource running");

    // The resource page's process list reads the node live. No release was cut here, so the process
    // is the node's, not the release's.
    let (status, list) = owner
        .call(Method::GET, &format!("/v1/resources/{id}/processes"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["target"]["kind"], "node", "{list}");
    let web = &list["processes"][0];
    assert_eq!(
        (&web["name"], &web["state"], &web["replicas"]["ready"]),
        (&json!("web"), &json!("running"), &json!(1)),
        "{list}"
    );
    assert_eq!(web["declared"], false, "{list}");

    // A-H05-17: the server page's inventory: the image the node pulled, used by the process's
    // container and kept; this agent has no host scanner, so no container lists.
    let (status, inventory) = owner
        .call(
            Method::GET,
            &format!("/v1/compute/servers/{server_id}/inventory"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{inventory}");
    assert!(inventory["containers"].is_null(), "{inventory}");
    let images = inventory["images"].as_array().unwrap();
    let ours = images
        .iter()
        .find(|i| {
            i["references"].as_array().is_some_and(|r| {
                r.iter()
                    .any(|r| r.as_str().is_some_and(|r| r.contains("acme/web")))
            })
        })
        .unwrap_or_else(|| panic!("the workload's image is listed: {inventory}"));
    assert_eq!(
        (&ours["kept"], &ours["managed"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(
        ours["used_by"].as_array().map(Vec::len),
        Some(1),
        "{inventory}"
    );

    // The replica crashes: the next push turns the resource degraded.
    let web0 = ever_one_runner_agent::engine::Engine::containers(engine.as_ref())
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.labels.get("ever.process").is_some_and(|p| p == "web"))
        .unwrap();
    engine.exit(&web0.name, 1);
    for _ in 0..crate::e2e::looks(100) {
        seen = phase(&mut owner, &id).await;
        if seen != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_ne!(seen, "running", "a crash reached the resource's status");
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The phase `GET /v1/resources/{id}` shows.
async fn phase(owner: &mut super::Client, id: &str) -> String {
    let (_, body) = owner
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    body["status"]["phase"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// Decision 19 / A-H05-9: a node pulling an image of a private registry the resource's
/// workspace holds asks One just in time; One checks that the resource runs on that server, mints
/// a pull grant from the workspace's registry and the node pulls with it. A node that does not
/// run the resource is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_image_is_pulled_with_a_credential_one_mints_for_the_node() {
    let scratch = std::env::temp_dir().join(format!("one-nodepull-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({ "registry-fake": { "enabled": true } })).await
    else {
        return;
    };
    let mut owner = app.sign_in(&unique("nodepull")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    // The registry, in the workspace the server (and so the resource) belongs to.
    let (status, registry) = owner
        .call(
            Method::POST,
            "/v1/registry/registries",
            Some(json!({
                "name": "Private", "provider": "fake", "flavour": "generic",
                "endpoint": "registry.ever.test",
                "credential": { "username": "robot", "password": "e2e-pull-secret" },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{registry}");
    let engine = Arc::new(FakeEngine::new());
    let node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        Some(engine.clone()),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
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
            Some(json!({ "name": format!("pull-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let digest = format!("sha256:{}", "7".repeat(64));
    let image = format!("registry.ever.test/shop@{digest}");
    let (status, resource) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "web", "spec": { "image": image },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    // The registry asks for the fake provider's grant (its user is `fake`).
    engine.require_auth(&image, "fake");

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
        resource["project_id"].as_str().unwrap(),
        resource["environment_id"].as_str().unwrap(),
        resource["id"].as_str().unwrap(),
    );
    // One grants the node that runs the resource a pull of its image.
    let grants = resources.get::<ever_one_node_proto::NodeAsks>().unwrap();
    let handler = grants
        .get(ever_one_node_proto::runtime::REGISTRY_PULL)
        .unwrap();
    let ask = |server: &str| {
        let (handler, server) = (handler.clone(), server.to_owned());
        let payload = json!({
            "workspace": subject.workspace.to_string(),
            "resource": resource["id"], "image": image,
        });
        async move { ever_one_node_proto::AskHandler::answer(handler.as_ref(), &server, &payload).await }
    };
    let granted = ask(&server_id).await;
    assert!(
        matches!(&granted, ever_one_node_proto::Outcome::Ok { value } if value["username"] == "fake"),
        "{granted:?}"
    );
    let mut desired = workload('7', 1);
    desired.processes[0].image.registry = "registry.ever.test".into();
    desired.processes[0].image.repository = "shop".into();
    let key = IdempotencyKey::derived(&format!("e2e-pull-{}", tag()));
    let (_, observed) = apply(adapter.as_ref(), &target, &subject, &desired, &key).await;
    assert!(
        engine
            .take_calls()
            .contains(&format!("pull {image} as fake")),
        "pulled with One's grant"
    );
    assert_eq!(observed.processes.len(), 1, "{observed:?}");

    // The next release's image is pulled ahead of its rollout, with One's grant too, in the
    // background; its rollout then pulls nothing.
    let mut next = workload('8', 1);
    next.processes[0].image.registry = "registry.ever.test".into();
    next.processes[0].image.repository = "shop".into();
    let ahead = next.processes[0].image.reference();
    engine.require_auth(&ahead, "fake");
    adapter
        .prepull(&TargetCx::new(), &target, &subject, &next)
        .await
        .unwrap();
    let pulled = format!("pull {ahead} as fake");
    let mut calls = Vec::new();
    for _ in 0..crate::e2e::looks(50) {
        calls.extend(engine.take_calls());
        if calls.contains(&pulled) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        calls.contains(&pulled),
        "pulled ahead with One's grant: {calls:?}"
    );
    let key = IdempotencyKey::derived(&format!("e2e-pull-next-{}", tag()));
    let (_, observed) = apply(adapter.as_ref(), &target, &subject, &next, &key).await;
    assert!(
        !engine
            .take_calls()
            .iter()
            .any(|c| c.starts_with(&format!("pull {ahead}"))),
        "the rollout pulled nothing"
    );
    assert_eq!(observed.processes.len(), 1, "{observed:?}");

    // Another server, which does not run the resource, gets no grant.
    let refused = ask("srv_00000000000000000000000000").await;
    assert!(
        matches!(&refused, ever_one_node_proto::Outcome::Error { code, .. } if code.as_str() == "forbidden"),
        "{refused:?}"
    );
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Spec 025 decision 12, A-H04-9: a release's secret variables reach the node's container just in
/// time. The node holds references to the release; it asks One (`secret.value`), which answers only
/// for a release of a resource that runs on that server. The planted value is in the container and
/// nowhere in the agent's state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_releases_secrets_reach_the_node_just_in_time() {
    let scratch = std::env::temp_dir().join(format!("one-nodesecret-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("nodesecret")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let engine = Arc::new(FakeEngine::new());
    let node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        Some(engine.clone()),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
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
            Some(json!({ "name": format!("secret-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let digest = format!("sha256:{}", "5".repeat(64));
    let (status, resource) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "web",
                "spec": { "image": format!("ghcr.io/acme/web@{digest}"),
                          "processes": [{ "name": "web" }] },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let web = resource["id"].as_str().unwrap().to_owned();
    let planted = format!("planted-node-secret-{}", tag());
    for body in [
        json!({ "resource": web, "name": "API_TOKEN", "kind": "secret", "value": planted }),
        json!({ "resource": web, "name": "AUTH", "value": "Bearer ${{ self.API_TOKEN }}" }),
    ] {
        let (status, out) = owner
            .call(Method::POST, "/v1/secrets/variables", Some(body.clone()))
            .await;
        assert_eq!(status, StatusCode::OK, "{body} → {out}");
    }
    let made = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap()
        .create_from_spec(ever_one_resources_api::slots::SpecRelease {
            resource_id: web.clone(),
            reason: Some("deploy".into()),
            ..ever_one_resources_api::slots::SpecRelease::default()
        })
        .await
        .unwrap();
    let workload: serde_json::Value =
        sqlx::query_scalar("SELECT workload FROM p_resources.releases WHERE id = $1")
            .bind(&made.id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let desired: Workload = serde_json::from_value(workload).unwrap();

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
        resource["project_id"].as_str().unwrap(),
        resource["environment_id"].as_str().unwrap(),
        web.as_str(),
    );
    // Outside a release a secret cannot reach a server: there is nothing to fetch it for.
    let cx = TargetCx::new();
    let before = adapter.observe(&cx, &target, &subject).await.unwrap();
    let plan = adapter.plan(&cx, &target, &desired, &before).await.unwrap();
    let outside = adapter
        .apply(
            &cx,
            &target,
            &plan,
            IdempotencyKey::derived(&format!("e2e-nosecret-{}", tag())),
        )
        .await
        .unwrap_err();
    assert!(matches!(outside, TargetError::Invalid(_)), "{outside}");

    // The rollout names its release: the node fetches the values just in time.
    let cx = TargetCx::new().with_release(made.id.clone());
    let key = IdempotencyKey::derived(&format!("e2e-secret-{}", tag()));
    let mut applied = None;
    for _ in 0..crate::e2e::looks(200) {
        match adapter.apply(&cx, &target, &plan, key.clone()).await {
            Ok(done) => {
                applied = Some(done);
                break;
            }
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the apply failed: {e}"),
        }
    }
    assert!(applied.is_some(), "the apply never finished");
    let container = ever_one_runner_agent::engine::Engine::containers(engine.as_ref())
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.labels.get("ever.process").is_some_and(|p| p == "web"))
        .unwrap();
    let spec = engine.spec(&container.name).unwrap();
    assert_eq!(spec.env["API_TOKEN"], planted);
    assert_eq!(spec.env["AUTH"], format!("Bearer {planted}"));

    // A-H04-9: the agent's state holds the references, never the value.
    let found = ever_one_runner_agent::desired::scan(&scratch, &[planted.as_bytes()], &[]);
    assert!(
        found.is_empty(),
        "a secret value on the node's disk: {found:?}"
    );

    // One answers only for a release of a resource that runs on the asking server.
    let asks = resources.get::<ever_one_node_proto::NodeAsks>().unwrap();
    let handler = asks
        .get(ever_one_node_proto::runtime::SECRET_VALUE)
        .unwrap();
    let ask = |server: &str, release: &str| {
        let (handler, server) = (handler.clone(), server.to_owned());
        let payload = json!({
            "workspace": subject.workspace.to_string(), "resource": web, "process": "web",
            "secret": "API_TOKEN", "ref": release, "kind": "env",
        });
        async move { ever_one_node_proto::AskHandler::answer(handler.as_ref(), &server, &payload).await }
    };
    let answered = ask(&server_id, &made.id).await;
    assert!(
        matches!(&answered, ever_one_node_proto::Outcome::Ok { value } if value["value"] == planted.as_str()),
        "the node that runs it is answered"
    );
    for (server, release) in [
        ("srv_00000000000000000000000000", made.id.as_str()),
        (server_id.as_str(), "rel_00000000000000000000000000"),
    ] {
        let refused = ask(server, release).await;
        assert!(
            matches!(&refused, ever_one_node_proto::Outcome::Error { code, .. } if code.as_str() == "forbidden"),
            "{server} {release}: {refused:?}"
        );
    }
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Spec 034 / H13 decision 19: an encrypted volume's key is leased over the node's `secret.value`
/// (H04's lease, kind `volume_key`) to the server the volume is placed on, and only to it: the same
/// key on every lease, sealed at rest (the row never holds it in the clear), refused for another
/// server and for a volume that is not encrypted (the controls).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_encrypted_volumes_key_is_leased_to_its_server_only() {
    let scratch = std::env::temp_dir().join(format!("one-volkey-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("volkey")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        Some(Arc::new(FakeEngine::new())),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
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
            Some(json!({ "name": format!("volkey-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let mut made = Vec::new();
    for (name, spec) in [
        // `true`, not `"required"`: no server claims `volume_encryption` before LUKS2 (3c-b).
        ("vault", json!({ "size_gib": 2, "encrypted": true })),
        ("plain", json!({ "size_gib": 1 })),
    ] {
        let body = json!({
            "project": project["slug"], "environment": "production", "kind": "volume",
            "name": name, "spec": spec, "placement": { "target": target_id },
        });
        let (status, volume) = owner.call(Method::POST, "/v1/resources", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{volume}");
        made.push(volume["id"].as_str().unwrap().to_owned());
    }
    let (vault, plain) = (made[0].clone(), made[1].clone());

    let handler = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_node_proto::NodeAsks>()
        .unwrap()
        .get(ever_one_node_proto::runtime::SECRET_VALUE)
        .unwrap();
    let ask_version = |server: &str, resource: &str, version: &str| {
        let (handler, server) = (handler.clone(), server.to_owned());
        let payload = json!({
            "workspace": "", "resource": resource, "process": "",
            "secret": resource, "ref": version, "kind": "volume_key",
        });
        async move { ever_one_node_proto::AskHandler::answer(handler.as_ref(), &server, &payload).await }
    };
    let ask = |server: &str, resource: &str| ask_version(server, resource, "");
    let value = |outcome: ever_one_node_proto::Outcome| match outcome {
        ever_one_node_proto::Outcome::Ok { value } => {
            Some(value["value"].as_str().unwrap().to_owned())
        }
        _ => None,
    };
    let key = match ask(&server_id, &vault).await {
        ever_one_node_proto::Outcome::Ok { value } => value["value"].as_str().unwrap().to_owned(),
        other => panic!("the volume's server is answered: {other:?}"),
    };
    assert!(key.len() >= 86, "512 bits, base64: {}", key.len());
    let again = ask(&server_id, &vault).await;
    assert!(
        matches!(&again, ever_one_node_proto::Outcome::Ok { value } if value["value"] == key.as_str()),
        "the same key on every lease"
    );
    let (sealed, encrypted, version): (String, bool, i32) = sqlx::query_as(
        "SELECT key_sealed, encrypted, key_version FROM p_volumes.volumes WHERE resource_id = $1",
    )
    .bind(&vault)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(encrypted && version == 1);
    assert!(!sealed.contains(&key), "sealed at rest, never in the clear");

    let elsewhere = ask("srv_00000000000000000000000000", &vault).await;
    assert!(
        matches!(&elsewhere, ever_one_node_proto::Outcome::Error { code, .. } if code.as_str() == "forbidden"),
        "another server: {elsewhere:?}"
    );
    let unencrypted = ask(&server_id, &plain).await;
    assert!(
        matches!(&unencrypted, ever_one_node_proto::Outcome::Error { message, .. } if message.contains("not encrypted")),
        "a plain volume has no key: {unencrypted:?}"
    );

    // Decision 21: a rotation leases both versions by number while it is under way, the same next
    // key if it is begun again, and only the new one once it ends.
    let store = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_deploy_api::volume_target::VolumeKeys>()
        .unwrap()
        .get()
        .expect("the volumes plugin fills the key store");
    let workspace: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_volumes.volumes WHERE resource_id = $1")
            .bind(&vault)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let workspace: ever_one_core::WorkspaceId = workspace.parse().unwrap();
    // No rotation under way: no next key.
    let no_rotation = ask_version(&server_id, &vault, "next").await;
    assert!(
        matches!(&no_rotation, ever_one_node_proto::Outcome::Error { code, .. } if code.as_str() == "not_found"),
        "no rotation, no next key: {no_rotation:?}"
    );
    assert_eq!(store.rotation(workspace, &vault).await.unwrap(), None);
    let rotation = store.begin_rotation(workspace, &vault).await.unwrap();
    assert_eq!(
        store.rotation(workspace, &vault).await.unwrap(),
        Some(rotation)
    );
    assert_eq!((rotation.from_version, rotation.to_version), (1, 2));
    assert_eq!(
        store.begin_rotation(workspace, &vault).await.unwrap(),
        rotation
    );
    let first = value(ask_version(&server_id, &vault, "1").await).unwrap();
    let next = value(ask_version(&server_id, &vault, "2").await).unwrap();
    assert_eq!(first, key);
    assert_ne!(next, key, "the next key is a new one");
    assert!(value(ask_version(&server_id, &vault, "3").await).is_none());
    // A node that opens the volume meanwhile asks for the next key without knowing its version.
    assert_eq!(
        value(ask_version(&server_id, &vault, "next").await).unwrap(),
        next
    );
    assert_eq!(
        value(ask(&server_id, &vault).await).unwrap(),
        key,
        "still the current one"
    );
    let (sealed_next, next_version): (String, i32) = sqlx::query_as(
        "SELECT key_next_sealed, key_next_version FROM p_volumes.volumes WHERE resource_id = $1",
    )
    .bind(&vault)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(
        next_version == 2 && !sealed_next.contains(&next),
        "sealed at rest"
    );
    // Another server never gets a version either.
    assert!(value(ask_version("srv_00000000000000000000000000", &vault, "2").await).is_none());
    assert!(value(ask_version("srv_00000000000000000000000000", &vault, "next").await).is_none());

    // The volume's snapshots on its node (copies and archives) were rekeyed with it there, so the
    // rotation's end moves them to the new version; one kept elsewhere keeps its own.
    for (id, kind, location) in [
        ("snap_nativeone", "native", "node"),
        ("snap_archiveone", "archive", "node"),
        ("snap_storedone", "archive", "storage"),
    ] {
        sqlx::query(
            "INSERT INTO p_volumes.snapshots \
                 (id, volume_id, kind, location, location_ref, reason, manual, state, key_version) \
             VALUES ($1, $2, $3, $4, '/p', 'manual', true, 'available', 1)",
        )
        .bind(format!("{id}{}", tag()))
        .bind(&vault)
        .bind(kind)
        .bind(location)
        .execute(app.inspect())
        .await
        .unwrap();
    }
    store.end_rotation(workspace, &vault, 2).await.unwrap();
    store.end_rotation(workspace, &vault, 2).await.unwrap();
    let versions: Vec<(String, String, Option<i32>)> = sqlx::query_as(
        "SELECT kind, location, key_version FROM p_volumes.snapshots WHERE volume_id = $1 \
         ORDER BY kind, location",
    )
    .bind(&vault)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let row = |kind: &str, location: &str, version| (kind.to_owned(), location.to_owned(), version);
    assert_eq!(
        versions,
        [
            row("archive", "node", Some(2)),
            row("archive", "storage", Some(1)),
            row("native", "node", Some(2))
        ]
    );
    assert_eq!(value(ask(&server_id, &vault).await).unwrap(), next);
    assert!(
        value(ask_version(&server_id, &vault, "1").await).is_none(),
        "the old key is gone"
    );
    assert!(
        value(ask_version(&server_id, &vault, "next").await).is_none(),
        "no rotation under way any more"
    );
    assert!(store.end_rotation(workspace, &vault, 5).await.is_err());
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}
