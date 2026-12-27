//! Builds on a server end to end (spec 032 / H11) on the assembled app: a server with the `build`
//! role whose agent links with an engine reports the build capability; the scheduler places the
//! build there (the `node` executor, the only one of this app); the agent starts buildkitd and the
//! build's client; the client's lines become the build's log and its outcome the build's; the image
//! is signed and recorded. The engine is the agent's in-process fake, and the test plays the
//! client.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_node_proto::{Answer, CommandRequest, NodeCommands};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{Handlers, Transport};
use serde_json::{Value, json};

use super::super::builds::{drive_until, ended, resource, setup, tag};
use super::super::{billing_until, pay};
use super::{agent_with, base, link_mode, served_app, slot};

/// The client image this app's `builder-node` sends.
fn client_image() -> String {
    format!("ghcr.io/ever-co/ever-one-builder@sha256:{}", "c".repeat(64))
}

/// Plays `ever-one-builder` in `engine`: waits for a build's client, reads its job from the
/// read-only job mount, prints a step, a line and the outcome, and exits. The client's name.
async fn play_client(engine: Arc<FakeEngine>) -> String {
    let mut name = None;
    for _ in 0..crate::e2e::looks(100) {
        name = engine.take_calls().iter().find_map(|c| {
            c.strip_prefix("start ")
                .filter(|n| n.starts_with("ever-build-bld_"))
                .map(str::to_owned)
        });
        if name.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let name = name.expect("the agent starts a build client");
    let spec = engine.spec(&name).unwrap();
    // Never the engine's socket; the job only as a read-only file.
    assert!(spec.mounts.iter().all(|m| !m.source.contains(".sock")));
    let mount = spec
        .mounts
        .iter()
        .find(|m| m.target == "/run/ever/build")
        .unwrap();
    assert!(mount.read_only);
    let job: Value =
        serde_json::from_slice(&std::fs::read(Path::new(&mount.source).join("job.json")).unwrap())
            .unwrap();
    let output = &job["outputs"][0];
    let repository = output["repository"].as_str().unwrap();
    let digest = format!("sha256:{:0>64x}", ulid::Ulid::new().0);
    let lines = [
        json!({ "type": "step", "id": "s1", "name": "[internal] load build definition",
                "status": "done", "duration_ms": 12 })
        .to_string(),
        "#1 [internal] load build definition from Dockerfile".to_owned(),
        json!({ "type": "pushed", "repository": repository, "digest": digest }).to_string(),
        json!({ "type": "finished", "outcome": { "status": "succeeded", "images": [{
            "repository": repository, "digest": digest, "platforms": ["linux/amd64"],
            "tags": output["tags"],
            "sbom": { "format": "spdx-json", "packages": 1, "licences": { "MIT": 1 } },
        }] } })
        .to_string(),
    ];
    for line in lines {
        engine.write_log(&name, &line, false);
    }
    engine.exit(&name, 0);
    name
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_runs_on_a_builder_server_through_its_agent() {
    let scratch = std::env::temp_dir().join(format!("one-nodebuild-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "registry-fake": { "enabled": true },
                "builder-node": { "client_image": client_image() } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let (_, checkout) = alice
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    pay(&mut alice, checkout["url"].as_str().unwrap()).await;
    billing_until(&app, &mut alice, |b| b["plan"]["key"] == "pro").await;
    let (status, server) = alice
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "builder-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    let server_id = server["id"].as_str().unwrap().to_owned();
    let (status, roles) = alice
        .call(
            Method::PUT,
            &format!("/v1/compute/servers/{server_id}/roles"),
            Some(json!({ "roles": ["run", "build"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{roles}");
    let engine = Arc::new(FakeEngine::new());
    let node = agent_with(
        &base(&app),
        server["token"].as_str().unwrap(),
        Transport::WebSocket,
        &scratch,
        Handlers::new(),
        Some(engine.clone()),
    );
    link_mode(&mut alice, &server_id, "ws", 20).await;

    // The agent's facts carry the build capability, and the role makes the node a builder.
    let target_id: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let targets = slot::<TargetDirectory>(&app);
    let mut row = None;
    for _ in 0..crate::e2e::looks(100) {
        row = targets.resolve(&target_id).await.unwrap();
        if row.as_ref().is_some_and(|r| r.capabilities.build.is_some()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = row.unwrap();
    let capability = row
        .capabilities
        .build
        .clone()
        .expect("the build capability");
    assert_eq!(
        (capability.engine.as_str(), capability.slots),
        ("buildkit", 1)
    );
    assert_eq!(
        row.labels.get("ever.role").map(String::as_str),
        Some("builder")
    );

    // A change of the host's facts keeps what the node builds and the volumes it can hold
    // (spec 025): the probe loop sends the change with them, and a `facts` command
    // answers them, as `hello` did. The new kernel is read at the next probe tick.
    let drivers = row.capabilities.volume_drivers.clone();
    assert!(!drivers.is_empty(), "the volume drivers the agent reported");
    // The target's drivers fall back to `dir` without `extra.volumes`, so the facts One keeps
    // are checked too.
    let held = sqlx::query_scalar::<_, Value>("SELECT facts FROM p_compute.servers WHERE id = $1")
        .bind(&server_id)
        .fetch_one(app.inspect())
        .await
        .unwrap()["extra"]["volumes"]
        .clone();
    assert!(held.is_object(), "the volumes the agent reported: {held}");
    std::fs::write(
        scratch.join("host/proc/sys/kernel/osrelease"),
        "6.9.0-e2e\n",
    )
    .unwrap();
    let mut facts = Value::Null;
    for _ in 0..crate::e2e::looks(100) {
        facts = sqlx::query_scalar::<_, Value>("SELECT facts FROM p_compute.servers WHERE id = $1")
            .bind(&server_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
        if facts["kernel"] == "6.9.0-e2e" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        facts["kernel"], "6.9.0-e2e",
        "the change reached One: {facts}"
    );
    let row = targets.resolve(&target_id).await.unwrap().unwrap();
    assert_eq!(
        (
            row.capabilities.build.is_some(),
            &row.capabilities.volume_drivers
        ),
        (true, &drivers),
        "(the build capability, the volume drivers) after the change"
    );
    assert_eq!(
        facts["extra"]["volumes"], held,
        "the volumes the agent holds, after the change"
    );
    let answer = slot::<NodeCommands>(&app)
        .send(
            &server_id,
            CommandRequest::new("facts", json!({}), format!("e2e:{server_id}:facts")),
        )
        .await
        .unwrap();
    let Answer::Done { value, .. } = &answer else {
        panic!("facts answers: {answer:?}");
    };
    assert_eq!(
        (value["kernel"].as_str(), &value["extra"]),
        (Some("6.9.0-e2e"), &facts["extra"]),
        "a `facts` command answers what One keeps"
    );

    let web = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "web",
        json!({ "platforms": ["linux/amd64"] }),
    )
    .await;
    let client = tokio::spawn(play_client(engine.clone()));
    let (id, program) = super::super::builds::start(&mut alice, &web).await;
    let built = drive_until(&app, &mut alice, &id, &program, ended).await;
    assert_eq!(built["status"], "succeeded", "{built}");
    let client = client.await.unwrap();
    assert_eq!(client, format!("ever-build-{id}"));

    // Run on the node by the `node` executor; signed; the client's lines kept.
    let (executor, signature): (String, Option<String>) =
        sqlx::query_as("SELECT executor, signature_ref FROM p_builds.builds WHERE id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(executor, "node");
    assert!(signature.is_some());
    let (status, logs) = alice
        .call(Method::GET, &format!("/v1/builds/{id}/logs"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    let text = logs.to_string();
    assert!(
        text.contains("#1 [internal] load build definition from Dockerfile"),
        "{logs}"
    );
    assert!(text.contains("# pushed "), "{logs}");
    // buildkitd stays for the next build; the client and its job are removed.
    let kitd = engine.spec("ever-buildkitd").unwrap();
    assert!(kitd.image.starts_with("moby/buildkit:"));
    for _ in 0..crate::e2e::looks(50) {
        if engine.spec(&client).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(engine.spec(&client).is_none());
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}
