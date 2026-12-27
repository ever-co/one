//! Rollouts end to end (spec 024 / H03): a resource placed on a target is planned (a dry run that
//! changes nothing), rolled out by the durable program `deployments.rollout`, moved to another
//! target (created there before it leaves the old one) and a rollout is canceled with the previous
//! release still serving. On the assembled app, real Postgres and the fake target.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload_target::{
    Subject, TargetCx, TargetKind, TargetRow, WorkloadTarget as _,
};
use serde_json::{Value, json};

use super::{App, Client, app, unique};

const DIGEST: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned()
}

fn fake() -> ever_one_plugin_deploy_fake::workload::WorkloadFake {
    ever_one_plugin_deploy_fake::workload::shared()
}

async fn team(client: &mut Client, name: &str) -> String {
    let (status, team) = client
        .call(Method::POST, "/v1/teams", Some(json!({ "name": name })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    team["id"].as_str().unwrap().to_owned()
}

async fn target(client: &mut Client, name: &str) -> String {
    let (status, target) = client
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    target["id"].as_str().unwrap().to_owned()
}

async fn resource(client: &mut Client, id: &str) -> Value {
    let (status, body) = client
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn deployment(client: &mut Client, id: &str) -> Value {
    let (status, body) = client
        .call(Method::GET, &format!("/v1/deployments/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Starts a rollout; the response body (`deployment`, `program`, `queued`).
async fn start(client: &mut Client, body: Value) -> Value {
    let (status, started) = client
        .call(Method::POST, "/v1/deployments/rollouts", Some(body))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    started
}

/// Drives a rollout's program until its deployment row has ended; the row.
async fn finish(app: &App, client: &mut Client, started: &Value) -> Value {
    let id = started["deployment"]["id"].as_str().unwrap();
    let program = started["program"].as_str().unwrap();
    for _ in 0..super::looks(250) {
        app.drive_program(program).await;
        let row = deployment(client, id).await;
        if matches!(row["status"].as_str(), Some("ready" | "error" | "canceled")) {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the rollout never ended: {}", deployment(client, id).await);
}

/// A-H03-7, A-H03-8, and A-H03-4 for plans and rollouts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resource_is_planned_rolled_out_moved_and_a_rollout_canceled() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("roll")).await;
    let team_id = team(&mut alice, &format!("Rollouts {}", tag())).await;
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("roll-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let a = target(&mut alice, "a").await;

    let image = |digest: &str| format!("registry.ever.test/shop@{digest}");
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": "web",
                "spec": { "image": image(DIGEST) }, "placement": { "target": a },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let id = web["id"].as_str().unwrap().to_owned();
    let subject = Subject::new(
        team_id.parse().unwrap(),
        web["project_id"].as_str().unwrap(),
        web["environment_id"].as_str().unwrap(),
        id.clone(),
    );
    let process = |plan: &Value| {
        plan["plan"]["processes"][0]["name"]
            .as_str()
            .map(str::to_owned)
    };

    // ── the dry run, on every surface: a plan, and nothing changed ──────────────────────────
    let plan_path = format!("/v1/resources/{id}/plan");
    let (status, plan) = alice.call(Method::POST, &plan_path, None).await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["target"]["id"], a.as_str());
    assert_eq!(plan["noop"], false, "{plan}");
    assert_eq!(plan["plan"]["processes"][0]["action"], "create", "{plan}");
    let name = process(&plan).expect("a process in the plan");
    let (status, by_action) = alice
        .call(
            Method::POST,
            "/v1/actions/resources.plan",
            Some(json!({ "input": { "resource": id } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{by_action}");
    assert_eq!(by_action["plan"]["processes"][0]["action"], "create");
    let rpc = |n: u32, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": n, "method": method, "params": params });
    alice
        .call(
            Method::POST,
            "/mcp",
            Some(rpc(
                1,
                "initialize",
                json!({ "protocolVersion": "2025-06-18", "capabilities": {},
                        "clientInfo": { "name": "e2e", "version": "0" } }),
            )),
        )
        .await;
    alice
        .call(
            Method::POST,
            "/mcp",
            Some(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
        )
        .await;
    let (_, by_mcp) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(rpc(
                2,
                "tools/call",
                json!({ "name": "resources__plan", "arguments": { "resource": id } }),
            )),
        )
        .await;
    assert_eq!(by_mcp["result"]["isError"], false, "{by_mcp}");
    let effects = fake().effects(&a);
    assert_eq!(
        effects.writes(),
        0,
        "three dry runs changed nothing: {effects:?}"
    );
    assert_eq!((effects.applies, effects.destroys), (0, 0), "{effects:?}");
    assert!(effects.plans >= 3, "{effects:?}");
    let (_, releases) = alice
        .call(Method::GET, &format!("/v1/resources/{id}/releases"), None)
        .await;
    assert_eq!(
        releases.as_array().map(Vec::len),
        Some(0),
        "a dry run cuts no release"
    );
    assert_ne!(
        resource(&mut alice, &id).await["status"]["phase"],
        "running"
    );

    // Another workspace: no plan, no rollout, and the answer of a resource that does not exist.
    let mut bob = app.sign_in(&unique("rollb")).await;
    team(&mut bob, &format!("Elsewhere {}", tag())).await;
    let (status, hidden) = bob.call(Method::POST, &plan_path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{hidden}");
    let (status, hidden) = bob
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": id })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{hidden}");
    assert_eq!(fake().effects(&a).applies, 0);

    // ── the rollout ─────────────────────────────────────────────────────────────────────────
    let started = start(&mut alice, json!({ "resource": id })).await;
    assert_eq!(started["queued"], false, "{started}");
    assert_eq!(started["deployment"]["status"], "queued");
    assert_eq!(
        started["deployment"]["provisioning"]["status"], "not-applicable",
        "a rollout publishes no URL of its own"
    );
    assert_eq!(started["deployment"]["resourceId"], id.as_str());
    assert_eq!(started["deployment"]["target"], a.as_str());
    let release = started["deployment"]["releaseId"]
        .as_str()
        .unwrap()
        .to_owned();
    // A second one that arrives meanwhile queues; canceled while queued it never runs.
    let second = start(&mut alice, json!({ "resource": id })).await;
    assert_eq!(second["queued"], true, "{second}");
    let second_id = second["deployment"]["id"].as_str().unwrap().to_owned();
    let (status, canceled) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/{second_id}/cancel"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{canceled}");
    assert_eq!(canceled["status"], "canceled", "{canceled}");

    let row = finish(&app, &mut alice, &started).await;
    assert_eq!(row["status"], "ready", "{row}");
    assert_eq!(fake().serving(&a, &subject, &name).as_deref(), Some(DIGEST));
    let now = resource(&mut alice, &id).await;
    assert_eq!(now["status"]["phase"], "running", "{now}");
    assert_eq!(now["observed_generation"], now["generation"], "{now}");
    assert_eq!(now["current_release_id"], release.as_str(), "{now}");
    assert_eq!(
        fake().effects(&a).applies,
        1,
        "the canceled one never applied"
    );
    // The site's pointers never list a rollout.
    let (status, pointers) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments/current?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pointers}");
    assert!(
        !pointers.to_string().contains(row["id"].as_str().unwrap()),
        "{pointers}"
    );
    let (_, listed) = alice
        .call(Method::GET, &format!("/v1/deployments?resource={id}"), None)
        .await;
    assert_eq!(
        listed["items"].as_array().map(Vec::len),
        Some(2),
        "{listed}"
    );
    // Rolling the live release out again would change nothing.
    let (status, same) = alice
        .call(
            Method::POST,
            &plan_path,
            Some(json!({ "release": release })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["noop"], true, "{same}");

    // A target is not removed from under what is placed on it.
    let (status, refused) = alice
        .call(Method::DELETE, &format!("/v1/compute/targets/{a}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(refused.to_string().contains("target-in-use"), "{refused}");

    // ── a cancel: the previous release keeps serving ────────────────────────────────────────
    let other = "sha256:3333333333333333333333333333333333333333333333333333333333333333";
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": { "image": image(other) } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let started = start(&mut alice, json!({ "resource": id })).await;
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    // Applied, waiting for readiness: the old definition still answers.
    app.drive_program(started["program"].as_str().unwrap())
        .await;
    assert_eq!(deployment(&mut alice, &dpl).await["status"], "building");
    assert_eq!(
        resource(&mut alice, &id).await["status"]["phase"],
        "deploying"
    );
    assert_eq!(fake().serving(&a, &subject, &name).as_deref(), Some(DIGEST));
    let (status, asked) = alice
        .call(
            Method::POST,
            "/v1/actions/deployments.cancel",
            Some(json!({ "input": { "deployment": dpl } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let row = finish(&app, &mut alice, &started).await;
    assert_eq!(row["status"], "canceled", "{row}");
    // The cancel may have raced the new definition's readiness; either way something answers
    // at every moment, and the target ends on the previous release.
    let on_a = TargetRow::new(a.clone(), TargetKind::Fake, "a");
    for _ in 0..10 {
        assert!(fake().serving(&a, &subject, &name).is_some());
        if fake().serving(&a, &subject, &name).as_deref() == Some(DIGEST) {
            break;
        }
        fake()
            .observe(&TargetCx::new(), &on_a, &subject)
            .await
            .unwrap();
    }
    assert_eq!(fake().serving(&a, &subject, &name).as_deref(), Some(DIGEST));
    let now = resource(&mut alice, &id).await;
    assert_eq!(now["status"]["phase"], "running", "{now}");
    assert_eq!(now["current_release_id"], release.as_str(), "{now}");
    assert_ne!(now["observed_generation"], now["generation"], "{now}");

    // ── a move: created on the new target before the old one lets go ────────────────────────
    let b = target(&mut alice, "b").await;
    let (status, moved) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{id}/move"),
            Some(json!({ "placement": { "target": b } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let started = start(&mut alice, json!({ "resource": id, "release": release })).await;
    assert_eq!(started["deployment"]["target"], b.as_str());
    app.drive_program(started["program"].as_str().unwrap())
        .await;
    assert_eq!(
        fake().serving(&a, &subject, &name).as_deref(),
        Some(DIGEST),
        "the old target answers while the new one is not ready"
    );
    let row = finish(&app, &mut alice, &started).await;
    assert_eq!(row["status"], "ready", "{row}");
    assert_eq!(fake().serving(&b, &subject, &name).as_deref(), Some(DIGEST));
    assert_eq!(
        fake().serving(&a, &subject, &name),
        None,
        "the old target let go"
    );
    // The release that moved is from before the spec changed: it runs, and the resource has
    // still not converged to its newest spec.
    let now = resource(&mut alice, &id).await;
    assert_eq!(now["status"]["phase"], "running", "{now}");
    assert_ne!(now["observed_generation"], now["generation"], "{now}");
    // A release cut from the spec as it stands converges it.
    let started = start(&mut alice, json!({ "resource": id })).await;
    let row = finish(&app, &mut alice, &started).await;
    assert_eq!(row["status"], "ready", "{row}");
    assert_eq!(fake().serving(&b, &subject, &name).as_deref(), Some(other));
    let now = resource(&mut alice, &id).await;
    assert_eq!(now["observed_generation"], now["generation"], "{now}");
    // Nothing is placed on `a` any more: it can go.
    let (status, gone) = alice
        .call(Method::DELETE, &format!("/v1/compute/targets/{a}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{gone}");
}

/// A rollout needs a placement, a release of the resource itself, and a sane timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollout_refuses_what_it_cannot_carry_out() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("rollr")).await;
    team(&mut alice, &format!("Refusals {}", tag())).await;
    let (_, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("refuse-{}", tag()), "kind": "app" })),
        )
        .await;
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, loose) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": "loose",
                "spec": { "image": format!("registry.ever.test/shop@{DIGEST}") },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{loose}");
    let id = loose["id"].as_str().unwrap().to_owned();

    for path in [
        format!("/v1/resources/{id}/plan"),
        "/v1/deployments/rollouts".to_owned(),
    ] {
        let (status, refused) = alice
            .call(Method::POST, &path, Some(json!({ "resource": id })))
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {refused}");
        assert!(refused.to_string().contains("not-placed"), "{refused}");
    }
    let t = target(&mut alice, "t").await;
    let (status, moved) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{id}/move"),
            Some(json!({ "placement": { "target": t } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    for (body, expected) in [
        (
            json!({ "resource": id, "release": "rel_01jc0000000000000000000000" }),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({ "resource": id, "timeout_seconds": 5 }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "resource": "res_01jc0000000000000000000000" }),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (status, refused) = alice
            .call(Method::POST, "/v1/deployments/rollouts", Some(body.clone()))
            .await;
        assert_eq!(status, expected, "{body}: {refused}");
    }
    assert_eq!(fake().effects(&t).applies, 0);
    let (_, listed) = alice
        .call(Method::GET, &format!("/v1/deployments?resource={id}"), None)
        .await;
    assert_eq!(
        listed["items"].as_array().map(Vec::len),
        Some(0),
        "{listed}"
    );
}
