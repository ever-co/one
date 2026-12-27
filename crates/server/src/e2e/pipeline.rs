//! The deployment pipeline end to end (spec 031 / H10): a resource placed on the fake target is
//! deployed from a commit (the fake builder makes the image), from an image by digest (no build)
//! and back to an earlier release (no build, no new release). On the assembled app, real Postgres,
//! the fake target and the fake builder.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::{App, Client, app, unique};

pub(super) fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned()
}

async fn deployment(client: &mut Client, id: &str) -> Value {
    let (status, body) = client
        .call(Method::GET, &format!("/v1/deployments/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Drives every active program of `resource` (the pipeline and its rollout) until the
/// deployment `id` has ended; the row.
pub(super) async fn settle(app: &App, client: &mut Client, resource: &str, id: &str) -> Value {
    for _ in 0..super::looks(250) {
        let (_, programs) = client
            .call(
                Method::GET,
                &format!("/v1/programs?subject={resource}&status=active"),
                None,
            )
            .await;
        for p in programs.as_array().cloned().unwrap_or_default() {
            if let Some(pid) = p["id"].as_str() {
                app.drive_program(pid).await;
            }
        }
        let row = deployment(client, id).await;
        if matches!(
            row["status"].as_str(),
            Some("ready" | "error" | "canceled" | "skipped" | "rolled_back" | "superseded")
        ) {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!(
        "the deployment never ended: {}",
        deployment(client, id).await
    );
}

async fn deploy(client: &mut Client, resource: &str, body: Value) -> Value {
    let (status, started) = client
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{resource}"),
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    started
}

/// A-H10-2 over the real plugins: commit → build → release → rollout → ready; an image by digest
/// skips the build; a release deploys back with no build and no new release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resource_is_built_released_and_rolled_out_by_its_pipeline() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("pipe")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Pipelines {}", tag()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("pipe-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target = target["id"].as_str().unwrap().to_owned();
    // An image named by tag: only a build makes it a release.
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": "web",
                "spec": { "image": "registry.ever.test/shop:1",
                          "deploy": { "rollout": { "verify_seconds": 0 } } },
                "placement": { "target": target },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let id = web["id"].as_str().unwrap().to_owned();

    // From a commit: the fake builder makes the image.
    let started = deploy(&mut alice, &id, json!({ "commit": "abc123" })).await;
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    assert_eq!(started["deployment"]["trigger"], "manual", "{started}");
    let row = settle(&app, &mut alice, &id, &dpl).await;
    assert_eq!(row["status"], "ready", "{row}");
    let phases: Vec<&str> = row["phases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["label"].as_str())
        .collect();
    assert_eq!(phases, ["build", "release", "rollout", "finish"], "{row}");
    assert!(
        row["buildId"]
            .as_str()
            .is_some_and(|b| b.starts_with("bld_")),
        "{row}"
    );
    let first = row["releaseId"].as_str().unwrap().to_owned();
    let built = ever_one_plugin_deploy_fake::build::digest_of(&id, "abc123");
    let (_, release) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/releases/{first}"),
            None,
        )
        .await;
    assert_eq!(
        release["workload"]["processes"][0]["image"]["digest"],
        built.split_once('@').unwrap().1,
        "{release}"
    );
    let (_, now) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(now["current_release_id"], first.as_str(), "{now}");
    assert_eq!(now["status"]["phase"], "running", "{now}");

    // An image by digest: no build.
    let builds = ever_one_plugin_deploy_fake::build::shared_builder().counts(&id);
    let image = format!("registry.ever.test/shop@sha256:{}", "4".repeat(64));
    let started = deploy(&mut alice, &id, json!({ "image": image })).await;
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    let row = settle(&app, &mut alice, &id, &dpl).await;
    assert_eq!(row["status"], "ready", "{row}");
    assert_eq!(
        ever_one_plugin_deploy_fake::build::shared_builder().counts(&id),
        builds,
        "an image by digest builds nothing"
    );
    let second = row["releaseId"].as_str().unwrap().to_owned();
    assert_ne!(second, first);

    // Back to the first release: no build, no new release.
    let (_, before) = alice
        .call(Method::GET, &format!("/v1/resources/{id}/releases"), None)
        .await;
    let started = deploy(&mut alice, &id, json!({ "release": first })).await;
    assert_eq!(started["deployment"]["trigger"], "rollback", "{started}");
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    let row = settle(&app, &mut alice, &id, &dpl).await;
    assert_eq!(row["status"], "ready", "{row}");
    assert_eq!(row["releaseId"], first.as_str());
    let (_, after) = alice
        .call(Method::GET, &format!("/v1/resources/{id}/releases"), None)
        .await;
    assert_eq!(
        before.as_array().map(Vec::len),
        after.as_array().map(Vec::len),
        "a rollback cuts no release"
    );
    let (_, now) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(now["current_release_id"], first.as_str(), "{now}");

    // A failed build ends the deployment `error`, and what runs keeps running.
    let started = deploy(&mut alice, &id, json!({ "commit": "fail-1" })).await;
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    let row = settle(&app, &mut alice, &id, &dpl).await;
    assert_eq!(row["status"], "error", "{row}");
    assert!(
        row["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("build-failed")),
        "{row}"
    );
    let (_, now) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(now["current_release_id"], first.as_str(), "{now}");

    // Another workspace cannot deploy it, and two sources at once are refused.
    let mut bob = app.sign_in(&unique("pipeb")).await;
    bob.call(
        Method::POST,
        "/v1/teams",
        Some(json!({ "name": format!("Other {}", tag()) })),
    )
    .await;
    let (status, refused) = bob
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{id}"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    let (status, refused) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{id}"),
            Some(json!({ "commit": "a", "release": first })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
}

/// A resource whose spec holds a build block (spec 032 / H11: the app kind takes one through
/// `.with_build()`) is released and rolled out. A compile that refused the block as an unknown
/// field would fail each of its releases with `spec-does-not-compile`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resource_whose_spec_holds_a_build_block_is_released() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "pipe-build").await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": "registry.ever.test/shop:1",
                "build": { "strategy": "dockerfile", "dockerfile_path": "Dockerfile" } }),
        &target,
    )
    .await;
    let id = web["id"].as_str().unwrap().to_owned();
    let digest = format!("sha256:{}", "6".repeat(64));
    let started = deploy(
        &mut alice,
        &id,
        json!({ "image": format!("registry.ever.test/shop@{digest}") }),
    )
    .await;
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    let row = settle(&app, &mut alice, &id, &dpl).await;
    assert_eq!(row["status"], "ready", "{row}");
    let release = row["releaseId"].as_str().unwrap().to_owned();
    let (status, release) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/releases/{release}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{release}");
    assert_eq!(
        release["workload"]["processes"][0]["image"]["digest"],
        digest.as_str(),
        "{release}"
    );
    let (_, now) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(now["spec"]["build"]["strategy"], "dockerfile", "{now}");
    assert_eq!(now["status"]["phase"], "running", "{now}");
}

// ── Triggers, group deploys, windows ────────────────────────────────────────────────────────

/// A signed-in owner with a team, an app project and a fake target; `(client, slug, target)`.
pub(super) async fn owner_project_target(app: &App, name: &str) -> (Client, String, String) {
    let mut alice = app.sign_in(&unique(name)).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Pipelines {}", tag()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("{name}-{}", tag()), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    (alice, slug, target["id"].as_str().unwrap().to_owned())
}

/// A placed app resource in production; its row. Its pipelines skip the verification window
/// unless the spec sets one (60 s by default; the harness tests it under a fake clock).
pub(super) async fn placed(
    client: &mut Client,
    slug: &str,
    name: &str,
    spec: Value,
    target: &str,
) -> Value {
    let spec = without_verification(spec);
    let (status, r) = client
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app",
                         "name": name, "spec": spec, "placement": { "target": target } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{r}");
    r
}

/// The deployments of a resource, newest first.
pub(super) async fn deployments_of(client: &mut Client, resource: &str) -> Vec<Value> {
    let (status, body) = client
        .call(
            Method::GET,
            &format!("/v1/deployments?resource={resource}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["items"].as_array().cloned().unwrap_or_default()
}

pub(super) async fn connect_fake(client: &mut Client) -> String {
    let (status, con) = client
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    con["id"].as_str().unwrap().to_owned()
}

pub(super) async fn push(client: &mut Client, repo: &str, files: Value, message: &str) -> String {
    let (status, out) = client
        .call(
            Method::POST,
            "/v1/vcs-fake/push",
            Some(
                json!({ "owner": "fake-org", "repo": repo, "branch": "main", "files": files,
                         "message": message }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    out["head"].as_str().unwrap().to_owned()
}

/// Hands the last `source.changed` of `resource` to `deployments.on_source` once more, as a
/// redelivery would.
async fn redeliver(app: &App, resource: &str) {
    let row: (String, i64, String, String, time::OffsetDateTime, Value) = sqlx::query_as(
        "SELECT id, seq, topic, event_type, created_at, data FROM one_outbox
          WHERE event_type = 'source.changed' AND data->>'resource_id' = $1
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(resource)
    .fetch_one(app.inspect())
    .await
    .expect("a source.changed event");
    let event = ever_one_core::Event::new(
        row.0.parse().expect("an event id"),
        u64::try_from(row.1).unwrap_or_default(),
        row.2,
        row.3,
        row.4,
        row.5,
    );
    let consumer = app
        .jobs
        .consumers
        .iter()
        .find(|c| c.name() == "deployments.on_source")
        .expect("the deployments trigger consumer");
    consumer
        .handle(&event)
        .await
        .expect("a redelivery is handled");
}

/// A-H10-13: a push to the bound branch starts exactly one pipeline with what changed in
/// `trigger_detail`, and it deploys; a redelivered event starts no second pipeline; a resource
/// whose `deploy.auto` is off is not deployed by the same push (the first is the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_deploys_its_resource_once() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "push").await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("pipe-{}", tag());
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with("fake-org", &repo, &[("a.txt", "a")])
        .expect("a fresh repository");
    let source = json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                         "ref": { "branch": "main" } });
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "source": source }),
        &target,
    )
    .await;
    let quiet = placed(
        &mut alice,
        &slug,
        "quiet",
        json!({ "source": source, "deploy": { "auto": false } }),
        &target,
    )
    .await;
    let (web, quiet) = (
        web["id"].as_str().unwrap().to_owned(),
        quiet["id"].as_str().unwrap().to_owned(),
    );
    app.drain_consumers().await;

    let head = push(&mut alice, &repo, json!({ "b.txt": "b" }), "feat: b").await;
    // The source's event, then the trigger that consumes it.
    app.drain_consumers().await;
    app.drain_consumers().await;
    let rows = deployments_of(&mut alice, &web).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(row["trigger"], "push", "{row}");
    assert_eq!(row["commit"], head.as_str(), "{row}");
    assert_eq!(row["triggerDetail"]["commit"], head.as_str(), "{row}");
    assert_eq!(row["triggerDetail"]["ref"], "refs/heads/main", "{row}");
    assert_eq!(row["triggerDetail"]["message_head"], "feat: b", "{row}");
    let dpl = row["id"].as_str().unwrap().to_owned();
    let row = settle(&app, &mut alice, &web, &dpl).await;
    assert_eq!(row["status"], "ready", "{row}");

    redeliver(&app, &web).await;
    assert_eq!(
        deployments_of(&mut alice, &web).await.len(),
        1,
        "a redelivery starts no second pipeline"
    );
    assert!(
        deployments_of(&mut alice, &quiet).await.is_empty(),
        "deploy.auto off"
    );
}

/// A group deploy of an environment deploys a dependency before what depends on it, and does not
/// deploy a dependent whose dependency failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_deploy_follows_depends_on() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "group").await;
    // Images by digest: a group deploys each resource's head, which for these is the spec as it
    // stands (no build).
    let image = format!("registry.ever.test/shop@sha256:{}", "5".repeat(64));
    let db = placed(&mut alice, &slug, "db", json!({ "image": image }), &target).await;
    let api = placed(
        &mut alice,
        &slug,
        "api",
        json!({ "image": image, "depends_on": ["db"] }),
        &target,
    )
    .await;
    let env = db["environment_id"].as_str().unwrap().to_owned();
    let (db, api) = (
        db["id"].as_str().unwrap().to_owned(),
        api["id"].as_str().unwrap().to_owned(),
    );
    let (status, started) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/environments/{env}/deploy"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["waves"], json!([["db"], ["api"]]), "{started}");
    assert_eq!(started["ordered_by"], "depends_on", "{started}");
    let group = started["program"].as_str().unwrap().to_owned();
    for _ in 0..super::looks(250) {
        app.drive_program(&group).await;
        for r in [&db, &api] {
            let (_, programs) = alice
                .call(
                    Method::GET,
                    &format!("/v1/programs?subject={r}&status=active"),
                    None,
                )
                .await;
            for p in programs.as_array().cloned().unwrap_or_default() {
                if let Some(pid) = p["id"].as_str() {
                    app.drive_program(pid).await;
                }
            }
        }
        let (_, g) = alice
            .call(Method::GET, &format!("/v1/programs/{group}"), None)
            .await;
        if g["status"] == "succeeded" {
            let (first, second) = (
                deployments_of(&mut alice, &db).await,
                deployments_of(&mut alice, &api).await,
            );
            let (Some(first), Some(second)) = (first.first(), second.first()) else {
                panic!("the group deployed nothing: {g}");
            };
            assert_eq!(first["status"], "ready", "{first}");
            assert_eq!(second["status"], "ready", "{second}");
            assert!(
                first["readyAt"].as_str() <= second["createdAt"].as_str(),
                "db was ready before api's pipeline began: {first} {second}"
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the group deploy never ended");
}

/// In a group where no resource declares `depends_on`, a group deploy orders the resources by their
/// `refs` (a resource after the resources whose outputs it references), and lists a cycle of
/// references, whose resources deploy in parallel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_with_no_depends_on_follows_its_refs() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "group-refs").await;
    let image = format!("registry.ever.test/shop@sha256:{}", "6".repeat(64));
    let db = placed(&mut alice, &slug, "db", json!({ "image": image }), &target).await;
    for (name, refs) in [
        ("api", json!({ "DATABASE_URL": "db.url" })),
        ("ping", json!({ "PONG": "pong.url" })),
        ("pong", json!({ "PING": "ping.url" })),
    ] {
        placed(
            &mut alice,
            &slug,
            name,
            json!({ "image": image, "refs": refs }),
            &target,
        )
        .await;
    }
    let env = db["environment_id"].as_str().unwrap().to_owned();
    let (status, started) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/environments/{env}/deploy"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["ordered_by"], "refs", "{started}");
    assert_eq!(started["cycles"], json!([["ping", "pong"]]), "{started}");
    let waves: Vec<Vec<String>> = serde_json::from_value(started["waves"].clone()).unwrap();
    let waves: Vec<Vec<String>> = waves
        .into_iter()
        .map(|mut w| {
            w.sort();
            w
        })
        .collect();
    assert_eq!(
        waves,
        [vec!["db", "ping", "pong"], vec!["api"]],
        "{started}"
    );
}

/// A-H10-9 over HTTP; the fake clock half is in the harness: an environment's deploy windows refuse
/// a manual deploy outside them unless it says `outside_window` (audited), and never hold a
/// rollback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deploy_windows_refuse_an_unasked_manual_deploy() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "window").await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": "registry.ever.test/shop:1" }),
        &target,
    )
    .await;
    let (id, env) = (
        web["id"].as_str().unwrap().to_owned(),
        web["environment_id"].as_str().unwrap().to_owned(),
    );
    // First a release to roll back to, before any window.
    let started = deploy(&mut alice, &id, json!({ "commit": "abc123" })).await;
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    let first = settle(&app, &mut alice, &id, &dpl).await;
    assert_eq!(first["status"], "ready", "{first}");
    let release = first["releaseId"].as_str().unwrap().to_owned();

    // A window two days from now: closed today and tomorrow, whatever the hour.
    let day = (time::OffsetDateTime::now_utc() + time::Duration::days(2))
        .weekday()
        .to_string()[..3]
        .to_lowercase();
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/environments/{env}"),
            Some(json!({ "deploy": { "windows": [{ "days": [day], "start_utc": "00:00", "minutes": 60 }] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(
        updated["settings"]["deploy"]["windows"][0]["minutes"], 60,
        "{updated}"
    );

    let (status, refused) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{id}"),
            Some(json!({ "commit": "def456" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(refused.to_string().contains("outside-window"), "{refused}");
    let started = deploy(
        &mut alice,
        &id,
        json!({ "commit": "def456", "outside_window": true }),
    )
    .await;
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    let row = settle(&app, &mut alice, &id, &dpl).await;
    assert_eq!(row["status"], "ready", "{row}");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'deployment.outside_window'
          AND target = $1",
    )
    .bind(format!("deployment:{dpl}"))
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited, 1, "an outside-window deploy is audited");

    // A rollback is never held.
    let started = deploy(&mut alice, &id, json!({ "release": release })).await;
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    let row = settle(&app, &mut alice, &id, &dpl).await;
    assert_eq!(row["status"], "ready", "{row}");
}

/// Over the real plugins, a newer deploy of a resource ends the older one that has not claimed its
/// rollout (`superseded`, with the newer one's id in its reason), and the newer one deploys.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_deploy_supersedes_an_older_one() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "queue").await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": "registry.ever.test/shop:1" }),
        &target,
    )
    .await;
    let id = web["id"].as_str().unwrap().to_owned();
    let older = deploy(&mut alice, &id, json!({ "commit": "abc123" })).await;
    let newer = deploy(&mut alice, &id, json!({ "commit": "def456" })).await;
    let (older, newer) = (
        older["deployment"]["id"].as_str().unwrap().to_owned(),
        newer["deployment"]["id"].as_str().unwrap().to_owned(),
    );
    let row = settle(&app, &mut alice, &id, &newer).await;
    assert_eq!(row["status"], "ready", "{row}");
    let old = deployment(&mut alice, &older).await;
    assert_eq!(old["status"], "superseded", "{old}");
    assert!(
        old["message"].as_str().is_some_and(|m| m.contains(&newer)),
        "{old}"
    );
}

// ── Release commands and pre-deploy snapshots ───────────────────────────────────────────────

/// A-H10-3 over the real plugins: a failing `pre` command ends the deployment `error` with its
/// log's tail and nothing of the new release running; a passing one lets it go on, and the row's
/// phases name it. A deployment that asks for a snapshot takes one (the fake provider counts it)
/// and says so in its notes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_commands_and_snapshots_run_before_the_switch() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "commands").await;
    let image = format!("registry.ever.test/shop@sha256:{}", "6".repeat(64));
    let failing = json!({ "image": image, "deploy": { "release_commands": [
        { "name": "migrate", "phase": "pre", "command": ["shop", "migrate"],
          "env": { "EVER_CONFORMANCE_BEHAVIOR": "crash-loop" } }
    ] } });
    let web = placed(&mut alice, &slug, "web", failing, &target).await;
    let id = web["id"].as_str().unwrap().to_owned();

    let started = deploy(&mut alice, &id, json!({})).await;
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    let row = settle(&app, &mut alice, &id, &dpl).await;
    assert_eq!(row["status"], "error", "{row}");
    let message = row["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("release_command_failed: migrate (exit 1)"),
        "{row}"
    );
    assert!(
        message.contains("exited with code 1"),
        "the log's tail: {row}"
    );
    let (_, now) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert!(
        now["current_release_id"].is_null(),
        "nothing went live: {now}"
    );

    // A passing command and a snapshot.
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": { "image": image, "deploy": {
                "rollout": { "verify_seconds": 0 },
                "snapshot": { "before": true },
                "release_commands": [
                    { "name": "migrate", "phase": "pre", "command": ["shop", "migrate"] },
                    { "name": "warm", "phase": "post", "command": ["shop", "warm"] }
                ] } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let before = ever_one_plugin_deploy_fake::snapshot::shared().taken(&id);
    let started = deploy(&mut alice, &id, json!({})).await;
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    let row = settle(&app, &mut alice, &id, &dpl).await;
    assert_eq!(row["status"], "ready", "{row}");
    let phases: Vec<&str> = row["phases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["label"].as_str())
        .collect();
    assert_eq!(
        phases,
        [
            "release",
            "snapshot",
            "pre:migrate",
            "rollout",
            "post:warm",
            "finish"
        ],
        "{row}"
    );
    assert_eq!(
        ever_one_plugin_deploy_fake::snapshot::shared().taken(&id),
        before + 1
    );
    assert!(
        row["notes"].as_array().is_some_and(|n| n.iter().any(|n| n
            .as_str()
            .is_some_and(|n| n.starts_with("snapshots before the deployment")))),
        "{row}"
    );
}

// ── State-change alerts ─────────────────────────────────────────────────────────────────────

/// The `deployment.failing` / `deployment.recovered` events of `resource`, oldest first.
async fn state_events(app: &App, resource: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event_type FROM one_outbox
          WHERE event_type IN ('deployment.failing', 'deployment.recovered')
            AND data->>'resource_id' = $1 ORDER BY created_at, id",
    )
    .bind(resource)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// An alert follows a change of state, not every failure: the first failure after a ready
/// deployment says `deployment.failing`, a second one says nothing more, and the next ready
/// deployment says `deployment.recovered`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deployments_alert_on_a_change_of_state() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "alerts").await;
    let image = format!("registry.ever.test/shop@sha256:{}", "7".repeat(64));
    let web = placed(&mut alice, &slug, "web", json!({ "image": image }), &target).await;
    let id = web["id"].as_str().unwrap().to_owned();
    let spec = |failing: bool| {
        let behavior = if failing { "crash-loop" } else { "healthy" };
        json!({ "spec": { "image": image, "deploy": { "rollout": { "verify_seconds": 0 },
                                                      "release_commands": [
            { "name": "migrate", "phase": "pre", "command": ["shop", "migrate"],
              "env": { "EVER_CONFORMANCE_BEHAVIOR": behavior } }
        ] } } })
    };
    let mut run = async |failing: bool| {
        let (status, body) = alice
            .call(
                Method::PATCH,
                &format!("/v1/resources/{id}"),
                Some(spec(failing)),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let started = deploy(&mut alice, &id, json!({})).await;
        let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
        settle(&app, &mut alice, &id, &dpl).await["status"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(run(false).await, "ready");
    assert!(
        state_events(&app, &id).await.is_empty(),
        "a first ready says nothing"
    );
    assert_eq!(run(true).await, "error");
    assert_eq!(state_events(&app, &id).await, ["deployment.failing"]);
    assert_eq!(run(true).await, "error");
    assert_eq!(
        state_events(&app, &id).await,
        ["deployment.failing"],
        "a second failure says nothing more"
    );
    assert_eq!(run(false).await, "ready");
    assert_eq!(
        state_events(&app, &id).await,
        ["deployment.failing", "deployment.recovered"]
    );
}

/// `spec` with `deploy.rollout.verify_seconds: 0` unless it states a rollout policy.
fn without_verification(mut spec: Value) -> Value {
    if spec.pointer("/deploy/rollout").is_none() {
        spec["deploy"]["rollout"] = json!({ "verify_seconds": 0 });
    }
    spec
}

// ── Rollback, promote, diff ─────────────────────────────────────────────────────────────────

/// A placed app resource in `env`; its row (no verification window, as [`placed`]).
async fn placed_in(
    client: &mut Client,
    slug: &str,
    env: &str,
    name: &str,
    spec: Value,
    target: &str,
) -> Value {
    let (status, r) = client
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": env, "kind": "app", "name": name,
                         "spec": without_verification(spec), "placement": { "target": target } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{r}");
    r
}

fn digest(c: char) -> String {
    format!(
        "registry.ever.test/shop@sha256:{}",
        c.to_string().repeat(64)
    )
}

/// The image digest of a release's one process.
async fn release_digest(client: &mut Client, release: &str) -> String {
    let (status, r) = client
        .call(
            Method::GET,
            &format!("/v1/resources/releases/{release}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{r}");
    r["workload"]["processes"][0]["image"]["digest"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn ready(app: &App, client: &mut Client, resource: &str, started: &Value) -> Value {
    let dpl = started["deployment"]
        .as_str()
        .or_else(|| started["deployment"]["id"].as_str())
        .unwrap()
        .to_owned();
    let row = settle(app, client, resource, &dpl).await;
    assert_eq!(row["status"], "ready", "{row}");
    row
}

/// A-H10-5 and A-H10-11 (over HTTP): a rollback puts the release that served before back with no
/// build and no new release; `keep_config` makes a new release of the old digests; the diff between
/// two releases names the image that changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resource_is_rolled_back_and_its_releases_compared() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "rollback").await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": digest('a') }),
        &target,
    )
    .await;
    let id = web["id"].as_str().unwrap().to_owned();
    let started = deploy(&mut alice, &id, json!({})).await;
    let first = ready(&app, &mut alice, &id, &started).await["releaseId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": without_verification(json!({ "image": digest('b') })) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let started = deploy(&mut alice, &id, json!({})).await;
    let second = ready(&app, &mut alice, &id, &started).await["releaseId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(first, second);

    let (status, diff) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments/releases/{first}/diff?to={second}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    assert!(
        diff["processes"][0]["image"]["to"]["digest"]
            .as_str()
            .is_some_and(|d| d.ends_with(&"b".repeat(64))),
        "{diff}"
    );

    let (_, before) = alice
        .call(Method::GET, &format!("/v1/resources/{id}/releases"), None)
        .await;
    let (status, started) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{id}/rollback"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let row = ready(&app, &mut alice, &id, &started).await;
    assert_eq!(row["trigger"], "rollback", "{row}");
    assert_eq!(
        row["releaseId"],
        first.as_str(),
        "the release that served before"
    );
    let (_, after) = alice
        .call(Method::GET, &format!("/v1/resources/{id}/releases"), None)
        .await;
    assert_eq!(
        before.as_array().map(Vec::len),
        after.as_array().map(Vec::len),
        "a rollback cuts no release"
    );

    // Today's configuration gains a variable; `keep_config` keeps it with the old digests (an
    // unchanged configuration would cut the very release it goes back to: H01 reuses it).
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": without_verification(json!({
                "image": digest('b'), "env": { "MODE": "kept" } })) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, started) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{id}/rollback"),
            Some(json!({ "to": first, "keep_config": true })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let row = ready(&app, &mut alice, &id, &started).await;
    let kept = row["releaseId"].as_str().unwrap().to_owned();
    assert_ne!(kept, first, "keep_config cuts a new release");
    assert!(
        release_digest(&mut alice, &kept)
            .await
            .ends_with(&"a".repeat(64)),
        "of the old digests"
    );
    let (_, release) = alice
        .call(Method::GET, &format!("/v1/resources/releases/{kept}"), None)
        .await;
    assert!(
        release["workload"]["processes"][0]["env"]
            .as_array()
            .is_some_and(|env| env
                .iter()
                .any(|e| e["name"] == "MODE" && e["value"] == "kept")),
        "with today's configuration: {release}"
    );
}

/// A-H10-6: a promotion copies the source release's digests into the same-named resource of the
/// target environment and deploys it there; it is refused for a missing target resource and for a
/// source the target environment does not accept (the accepted one is the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_is_promoted_where_the_target_accepts_it() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "promote").await;
    let dev = placed_in(
        &mut alice,
        &slug,
        "development",
        "web",
        json!({ "image": digest('c') }),
        &target,
    )
    .await;
    let dev = dev["id"].as_str().unwrap().to_owned();
    let started = deploy(&mut alice, &dev, json!({})).await;
    ready(&app, &mut alice, &dev, &started).await;

    let (path, body) = (dev.clone(), json!({ "to_environment": "production" }));
    let (status, refused) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{path}/promote"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "no `web` in production: {refused}"
    );

    let prod = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": digest('d') }),
        &target,
    )
    .await;
    let (prod, prod_env) = (
        prod["id"].as_str().unwrap().to_owned(),
        prod["environment_id"].as_str().unwrap().to_owned(),
    );
    let (status, body_env) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/environments/{prod_env}"),
            Some(json!({ "deploy": { "allowed_sources": ["preview"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body_env}");
    let (status, refused) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{path}/promote"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused.to_string().contains("not-an-allowed-source"),
        "{refused}"
    );

    let (status, _) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/environments/{prod_env}"),
            Some(json!({ "deploy": { "allowed_sources": ["development"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, started) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{path}/promote"),
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let row = ready(&app, &mut alice, &prod, &started).await;
    assert_eq!(row["trigger"], "promote", "{row}");
    assert_eq!(row["resourceId"], prod.as_str());
    let release = row["releaseId"].as_str().unwrap().to_owned();
    assert!(
        release_digest(&mut alice, &release)
            .await
            .ends_with(&"c".repeat(64)),
        "the source's digest"
    );
}

// ── Deploy hooks, lifecycle ─────────────────────────────────────────────────────────────────

/// `body`'s signature for a hook's secret at `ts`.
fn signed(secret: &str, ts: i64, body: &Value) -> String {
    let text = format!("{ts}.{body}");
    format!(
        "sha256={}",
        ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), text.as_bytes())
    )
}

/// A-H10-8: a hook's token is shown once and never listed; a token in the URL or the query is never
/// accepted; a stale signature or one over another body is refused (a fresh one passes); an image
/// of another repository is refused; ten failed proofs a minute answer 429; a revoked hook answers
/// 404 at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deploy_hooks_take_only_their_own_proof() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "hooks").await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": digest('e') }),
        &target,
    )
    .await;
    let id = web["id"].as_str().unwrap().to_owned();
    let (status, hook) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/deploy-hooks?project={slug}"),
            Some(json!({ "label": "ci", "resources": [id] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{hook}");
    let hook_id = hook["id"].as_str().unwrap().to_owned();
    let token = hook["token"].as_str().unwrap().to_owned();
    let secret = hook["secret"].as_str().unwrap().to_owned();
    assert!(token.starts_with("odh_"), "{hook}");
    // Spec 081: the signing secret carries its prefix too, so typed into the chat it is kept as a
    // label (the token already was).
    assert!(secret.starts_with("odhs_"), "{hook}");
    #[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
    {
        super::say(&mut alice, &format!("token {token}, secret {secret}")).await;
        assert_eq!(super::assistant_rows_with(&app, &secret).await, 0);
        assert_eq!(super::assistant_rows_with(&app, &token).await, 0);
        // Nor in any other table, as itself or as hex (the token rests as its hash, the secret
        // sealed).
        let found = super::proofs::stored(app.inspect(), &[token.clone(), secret.clone()]).await;
        assert!(found.is_empty(), "{found:?}");
    }
    let (_, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments/deploy-hooks?project={slug}"),
            None,
        )
        .await;
    assert!(
        !listed.to_string().contains(&token),
        "never listed: {listed}"
    );
    assert!(
        !listed.to_string().contains(&secret),
        "never listed: {listed}"
    );

    let url = format!("/v1/hooks/deploy/{hook_id}");
    let mut ci = app.client();
    let body = json!({});
    let (status, _) = ci
        .call(
            Method::POST,
            &format!("{url}?token={token}"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a token in the query");
    let (status, _) = ci
        .call(
            Method::POST,
            &format!("/v1/hooks/deploy/{token}"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a token in the path");
    let bearer = format!("Bearer {token}");
    let (status, started) = ci
        .call_with(
            Method::POST,
            &url,
            Some(body.clone()),
            &[("authorization", bearer.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["deployments"].as_array().map(Vec::len), Some(1));

    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let sig = signed(&secret, now, &body);
    let ts = now.to_string();
    let (status, _) = ci
        .call_with(
            Method::POST,
            &url,
            Some(body.clone()),
            &[
                ("x-ever-timestamp", ts.as_str()),
                ("x-ever-signature-256", sig.as_str()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "a fresh signature");
    let stale = signed(&secret, now - 600, &body);
    let stale_ts = (now - 600).to_string();
    let (status, _) = ci
        .call_with(
            Method::POST,
            &url,
            Some(body.clone()),
            &[
                ("x-ever-timestamp", stale_ts.as_str()),
                ("x-ever-signature-256", stale.as_str()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a stale signature");
    let (status, _) = ci
        .call_with(
            Method::POST,
            &url,
            Some(json!({ "commit": "abc123" })),
            &[
                ("x-ever-timestamp", ts.as_str()),
                ("x-ever-signature-256", sig.as_str()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "another body");

    let foreign = format!("registry.ever.test/other@sha256:{}", "f".repeat(64));
    let (status, refused) = ci
        .call_with(
            Method::POST,
            &url,
            Some(json!({ "image": foreign })),
            &[("authorization", bearer.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    let mut prober = app.client();
    for _ in 0..10 {
        prober
            .call_with(
                Method::POST,
                &url,
                Some(body.clone()),
                &[("authorization", "Bearer odh_wrong")],
            )
            .await;
    }
    let (status, _) = prober
        .call_with(
            Method::POST,
            &url,
            Some(body.clone()),
            &[("authorization", bearer.as_str())],
        )
        .await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "a blocked address, even with the token"
    );

    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/deployments/deploy-hooks/{hook_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = ci
        .call_with(
            Method::POST,
            &url,
            Some(body),
            &[("authorization", bearer.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "revoked");
}

/// A-H10-14 over HTTP: restart, stop and start keep the release and cut none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resource_is_restarted_stopped_and_started() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "lifecycle").await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": digest('9') }),
        &target,
    )
    .await;
    let id = web["id"].as_str().unwrap().to_owned();
    let started = deploy(&mut alice, &id, json!({})).await;
    let release = ready(&app, &mut alice, &id, &started).await["releaseId"]
        .as_str()
        .unwrap()
        .to_owned();
    for action in ["restart", "stop", "start"] {
        let (status, started) = alice
            .call(
                Method::POST,
                &format!("/v1/deployments/resources/{id}/{action}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{action}: {started}");
        let row = ready(&app, &mut alice, &id, &started).await;
        assert_eq!(row["trigger"], "restart", "{row}");
        assert_eq!(row["triggerDetail"]["action"], action, "{row}");
        assert_eq!(
            row["releaseId"],
            release.as_str(),
            "{action} keeps the release"
        );
    }
    let (status, refused) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{id}/explode"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
}

/// Drives every active program of `resource` once.
async fn drive(app: &App, client: &mut Client, resource: &str) {
    let (_, programs) = client
        .call(
            Method::GET,
            &format!("/v1/programs?subject={resource}&status=active"),
            None,
        )
        .await;
    for p in programs.as_array().cloned().unwrap_or_default() {
        if let Some(pid) = p["id"].as_str() {
            app.drive_program(pid).await;
        }
    }
}

/// `release-lock` refuses a pipeline that is working; one whose program has not moved for 30
/// minutes is ended (its running command stopped), audited, and the deployment queued behind it
/// runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stuck_pipeline_releases_the_queue() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "lock").await;
    let spec = json!({ "image": digest('7'), "deploy": { "queue": "all", "release_commands": [
        { "name": "migrate", "phase": "pre", "command": ["shop", "migrate"],
          "timeout_seconds": 3600, "env": { "EVER_CONFORMANCE_BEHAVIOR": "runs-forever" } }
    ] } });
    let web = placed(&mut alice, &slug, "web", spec, &target).await;
    let id = web["id"].as_str().unwrap().to_owned();
    let started = deploy(&mut alice, &id, json!({})).await;
    let stuck = started["deployment"]["id"].as_str().unwrap().to_owned();
    let program: String =
        sqlx::query_scalar("SELECT program_id FROM p_deployments.deployments WHERE id = $1")
            .bind(&stuck)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let mut running = 0_i64;
    for _ in 0..super::looks(250) {
        drive(&app, &mut alice, &id).await;
        running = sqlx::query_scalar(
            "SELECT count(*) FROM one_program
              WHERE parent_id = $1 AND kind = 'deployments.release_command'
                AND status IN ('running', 'waiting')",
        )
        .bind(&program)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        if running > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(running, 1, "the command runs");

    let url = format!("/v1/deployments/resources/{id}/release-lock");
    let (status, refused) = alice.call(Method::POST, &url, None).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a working pipeline: {refused}"
    );

    // The next deployment, of a spec without the command, queues behind the first.
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": { "image": digest('8'), "deploy": {
                "queue": "all", "rollout": { "verify_seconds": 0 } } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let next = deploy(&mut alice, &id, json!({})).await;

    sqlx::query("UPDATE one_program SET updated_at = now() - interval '31 minutes' WHERE id = $1")
        .bind(&program)
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, released) = alice.call(Method::POST, &url, None).await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(released["released"], stuck.as_str(), "{released}");
    let row = settle(&app, &mut alice, &id, &stuck).await;
    assert_eq!(row["status"], "canceled", "{row}");
    assert!(
        row["notes"].as_array().is_some_and(|n| n.iter().any(|n| n
            .as_str()
            .is_some_and(|n| n == "the release command `migrate` was stopped by a cancel"))),
        "{row}"
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'deployment.lock_released' AND target = $1",
    )
    .bind(format!("deployment:{stuck}"))
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited, 1);
    let row = ready(&app, &mut alice, &id, &next).await;
    assert!(
        release_digest(&mut alice, row["releaseId"].as_str().unwrap())
            .await
            .ends_with(&"8".repeat(64)),
        "the new spec's image: {row}"
    );
}

// ── Lifecycle events and the surfaces of decision 26 ────────────────────────────────────────────

/// Decision 24's fields, in order.
const LIFECYCLE_FIELDS: [&str; 10] = [
    "at",
    "commit_short",
    "environment_id",
    "id",
    "phase",
    "project_id",
    "release_id",
    "resource_id",
    "status",
    "trigger",
];

/// A deployment's lifecycle events, oldest first, with the fields each carries (sorted).
async fn lifecycle_events(app: &App, deployment: &str) -> Vec<(String, Vec<String>)> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT event_type, data FROM one_outbox
          WHERE data->>'id' = $1
            AND event_type NOT IN ('deployment.created', 'deployment.updated',
                                   'deployment.released')
          ORDER BY created_at, id",
    )
    .bind(deployment)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    rows.into_iter()
        .map(|(event, data)| {
            let mut keys: Vec<String> = data.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            (event, keys)
        })
        .collect()
}

/// A-H10-12: a deployment asked for through the action registry (as the CLI and MCP ask) says
/// `queued`, `started` and `succeeded` with decision 24's fields only; `deployments.list`,
/// `deployments.get` and `GET /v1/deployments/resources/{id}` answer it; the `OpenAPI` document
/// describes the routes and the deploy hook URL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_events_and_the_surfaces_of_decision_26() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "surfaces").await;
    let image = format!("registry.ever.test/shop@sha256:{}", "6".repeat(64));
    let web = placed(&mut alice, &slug, "web", json!({ "image": image }), &target).await;
    let id = web["id"].as_str().unwrap().to_owned();

    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/actions/deployments.deploy",
            Some(json!({ "input": { "resource": id } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let dpl = started["deployment"].as_str().unwrap().to_owned();
    assert_eq!(settle(&app, &mut alice, &id, &dpl).await["status"], "ready");

    let events = lifecycle_events(&app, &dpl).await;
    let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(
        names,
        [
            "deployment.queued",
            "deployment.started",
            "deployment.succeeded"
        ]
    );
    for (event, fields) in &events {
        assert_eq!(fields, &LIFECYCLE_FIELDS, "{event}");
    }
    let (succeeded,): (Value,) = sqlx::query_as(
        "SELECT data FROM one_outbox WHERE data->>'id' = $1
            AND event_type = 'deployment.succeeded'",
    )
    .bind(&dpl)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(succeeded["status"], "ready");
    assert_eq!(succeeded["resource_id"], id.as_str());
    assert_eq!(succeeded["phase"], "finish");
    assert_eq!(succeeded["environment_id"], web["environment_id"], "{web}");
    assert!(
        succeeded["release_id"]
            .as_str()
            .is_some_and(|r| r.starts_with("rel_"))
    );

    // The list and the row, through the registry and the resource's route.
    let (status, list) = alice
        .call(
            Method::POST,
            "/v1/actions/deployments.list",
            Some(json!({ "input": { "resource": id } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"][0]["id"], dpl.as_str(), "{list}");
    let (status, row) = alice
        .call(
            Method::POST,
            "/v1/actions/deployments.get",
            Some(json!({ "input": { "deployment": dpl } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_eq!(row["status"], "ready");
    let (status, by_resource) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments/resources/{id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{by_resource}");
    assert_eq!(by_resource["items"][0]["id"], dpl.as_str());

    // The document.
    let (status, doc) = alice.call(Method::GET, "/v1/openapi.json", None).await;
    assert_eq!(status, StatusCode::OK);
    for path in [
        "/v1/deployments/resources/{id}/rollback",
        "/v1/deployments/{id}/approve",
        "/v1/deployments/deploy-hooks/{id}/rotate",
        "/v1/hooks/deploy/{hook}",
    ] {
        assert!(doc["paths"].get(path).is_some(), "{path} is not documented");
    }
    assert_eq!(
        doc["paths"]["/v1/deployments/{id}"]["get"]["operationId"],
        "deployments.get"
    );
}

/// What a deploy hook answers a CI job that proves itself with `token`.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn hook_answers(app: &App, hook: &str, token: &str) -> StatusCode {
    let bearer = format!("Bearer {token}");
    app.client()
        .call_with(
            Method::POST,
            &format!("/v1/hooks/deploy/{hook}"),
            Some(json!({})),
            &[("authorization", bearer.as_str())],
        )
        .await
        .0
}

/// The actions whose answer shows a value once (`Action::shown_once`), by name.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
fn shown_once_actions(app: &App) -> Vec<String> {
    let mut names: Vec<String> = app
        .assembled
        .state
        .actions
        .all()
        .iter()
        .filter(|a| !a.shown_once().is_empty())
        .map(|a| a.name().to_owned())
        .collect();
    names.sort_unstable();
    names
}

/// What confirming (or declining) `message` of conversation `id` answers `client`: the status,
/// the answer's `Cache-Control` and its body.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn confirmed(
    client: &mut Client,
    id: &str,
    message: &str,
    approve: bool,
) -> (StatusCode, String, Value) {
    let (status, headers, bytes) = client
        .call_raw(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/confirm"),
            Some(json!({ "approve": approve, "message": message })),
        )
        .await;
    let cache = headers
        .get(axum::http::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    (
        status,
        cache,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Conversation `id` once its turn has settled (the queue drained, no longer thinking).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn settled(app: &App, client: &mut Client, id: &str) -> Value {
    for _ in 0..super::looks(50) {
        app.drain_jobs().await;
        let (status, convo) = client
            .call(
                Method::GET,
                &format!("/v1/assistant/conversations/{id}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{convo}");
        if convo["state"] != "thinking" {
            return convo;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("conversation {id} never settled");
}

/// The deploy hooks of `slug` labelled `label`.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn hooks_labelled(client: &mut Client, slug: &str, label: &str) -> usize {
    let (status, listed) = client
        .call(
            Method::GET,
            &format!("/v1/deployments/deploy-hooks?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    listed
        .as_array()
        .or_else(|| listed["items"].as_array())
        .map_or(0, |hooks| {
            hooks.iter().filter(|h| h["label"] == label).count()
        })
}

/// Spec 081: an action whose answer shows a value once (a hook's token or secret, an access token's
/// key) is offered to the assistant again, and a call to it waits for the person's confirmation. It
/// runs in the confirmation's request, whose answer shows the person the values once
/// (`Cache-Control: no-store`); the conversation keeps `[issued, not kept here]` in their place,
/// which is all the model is sent.
///
/// A deploy hook rotated through the assistant, in one message with a second rotate that fails
/// after the first ran (an unknown hook): before the confirmation nothing ran (the old token
/// deploys); the confirmation answers the new token and secret once, for the call that ran; the
/// old token is refused and the new one deploys. Neither value is in any table (the stored
/// conversation, the outbox and the audit log among them), any request the model was sent, or
/// any log line; the audit records the rotate (who: the assistant on the person's behalf; when;
/// which hook) without them. Controls: the model was sent the rotate's answer, with the label;
/// a line this test logs reaches the log capture, which must be the process's subscriber; a
/// second view of the conversation shows the label; the same confirmation sent again issues
/// nothing (409).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_shown_once_is_shown_to_the_person_once() {
    // The log check below proves something only when the capture is the process's subscriber:
    // no test sets another one (the security proofs scope theirs to a future), so this holds.
    assert!(
        super::logs::install(),
        "another subscriber was installed first: the log check would see nothing"
    );
    // A deploy hook's token and secret are told by their prefixes: no log line of this process
    // may hold one, whichever test issued it.
    super::logs::watch("odh_");
    super::logs::watch("odhs_");
    // Control: a line logged here reaches the capture.
    let control = unique("log-capture-control");
    super::logs::watch(&control);
    tracing::info!("{control}");
    assert!(
        super::logs::seen(&control) > 0,
        "control: the capture sees this process's log lines"
    );
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "hooks-ai").await;
    let shown_once = shown_once_actions(&app);
    assert_eq!(
        shown_once,
        [
            "access.tokens.create",
            "access.tokens.roll",
            "accounts.adopt_server",
            "compute.node_tokens.create",
            "compute.servers.create",
            "compute.servers.token.rotate",
            "databases.ephemeral_credential",
            "deployments.hooks_create",
            "deployments.hooks_rotate",
            "sources.hook_create",
            "sources.hook_rotate",
            "sources.image_hook_create",
        ]
    );
    for name in &shown_once {
        let shown = super::shown_schema(&app, &mut alice, name).await;
        assert!(shown.starts_with("offered: "), "{name}: {shown}");
    }

    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": digest('e') }),
        &target,
    )
    .await;
    let resource = web["id"].as_str().unwrap().to_owned();
    let (status, hook) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/deploy-hooks?project={slug}"),
            Some(json!({ "label": "ci", "resources": [resource] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{hook}");
    let hook_id = hook["id"].as_str().unwrap().to_owned();
    let token = hook["token"].as_str().unwrap().to_owned();
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::ACCEPTED
    );

    // Asked through the assistant, with a second rotate that will fail: it waits for alice.
    let calls = json!([
        { "name": "deployments.hooks_rotate", "arguments": { "hook": hook_id } },
        { "name": "deployments.hooks_rotate", "arguments": { "hook": "dhk_000000000000" } },
    ]);
    let convo = super::ask(&app, &mut alice, &format!("calls {calls}")).await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::ACCEPTED,
        "nothing ran before the confirmation"
    );
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);

    // The confirmation answers the new values, once, for the call that ran.
    let (status, cache, answer) = confirmed(&mut alice, &id, &message, true).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(cache, "no-store", "{answer}");
    let shown = answer["shown_once"].as_array().unwrap();
    assert_eq!(shown.len(), 1, "only the call that ran: {answer}");
    assert_eq!(shown[0]["action"], "deployments.hooks_rotate", "{answer}");
    assert!(shown[0]["tool_call_id"].as_str().is_some(), "{answer}");
    let fresh = shown[0]["values"]["/token"].as_str().unwrap().to_owned();
    let secret = shown[0]["values"]["/secret"].as_str().unwrap().to_owned();
    assert!(fresh.starts_with("odh_") && fresh != token, "{answer}");
    assert!(secret.starts_with("odhs_"), "{answer}");
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::UNAUTHORIZED,
        "the old token is refused"
    );
    assert_eq!(
        hook_answers(&app, &hook_id, &fresh).await,
        StatusCode::ACCEPTED,
        "the new one deploys"
    );

    // Sent again, the same confirmation issues nothing.
    let (status, _, again) = confirmed(&mut alice, &id, &message, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert!(!again.to_string().contains("odh"), "{again}");

    // A second view: the label where the values were; the second rotate's error after it.
    let convo = settled(&app, &mut alice, &id).await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let seen = convo.to_string();
    assert!(
        seen.contains(ever_one_plugin_api::actions::SHOWN_ONCE),
        "{convo}"
    );
    assert!(seen.contains("error:"), "the second call failed: {convo}");
    assert!(!seen.contains(&fresh) && !seen.contains(&secret), "{convo}");

    // Nowhere else: no table, no request to the model, no log line.
    for needle in [&fresh, &secret] {
        assert_eq!(
            super::tables_holding(&app, needle).await,
            Vec::<String>::new()
        );
        assert_eq!(ever_one_plugin_model_fake::requests_holding(needle), 0);
    }
    assert!(
        ever_one_plugin_model_fake::requests_holding(&format!("\"id\":\"{hook_id}\"")) > 0,
        "control: the model was sent the rotate's answer"
    );
    assert_eq!(
        super::logs::seen("odh_"),
        0,
        "a log line held a hook's token"
    );
    assert_eq!(
        super::logs::seen("odhs_"),
        0,
        "a log line held a hook's secret"
    );

    // The audit: who, when and which hook, without the values.
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    let alice_id = me["account"]["id"].as_str().unwrap().to_owned();
    let rows: Vec<(Value, Value, String)> = sqlx::query_as(
        "SELECT actor, data, to_char(at, 'YYYY') FROM one_audit
          WHERE action = 'deployment.hook_rotated' AND target = $1",
    )
    .bind(format!("hook:{hook_id}"))
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (actor, data, year) = &rows[0];
    let actor = actor.to_string();
    assert!(
        actor.to_lowercase().contains("assistant") && actor.contains(&alice_id),
        "the assistant on alice's behalf: {actor}"
    );
    assert!(year.starts_with("20"), "when: {year}");
    assert!(
        !data.to_string().contains("odh"),
        "no value in the audit: {data}"
    );
}

/// Spec 081: a call whose answer shows a value once waits for the person even when it is not
/// destructive (a hook's creation), and nothing is issued without that confirmation, by anyone but
/// that person, or twice. Declined, no hook is made; two confirmations sent at the same time make
/// one hook and answer its values once (the other is refused, 409); a person who lost the action's
/// permission between asking and confirming is refused when the call runs, as that person, and
/// nothing is issued (the hook's token still deploys). A confirmation that names another message,
/// or none, is refused.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_shown_once_waits_for_the_person_who_may_have_it() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "hooks-ai-wait").await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": digest('f') }),
        &target,
    )
    .await;
    let resource = web["id"].as_str().unwrap().to_owned();
    let create = |label: &str| {
        format!(
            "call deployments.hooks_create {}",
            json!({ "project": slug, "label": label, "resources": [resource] })
        )
    };

    // Declined: no hook.
    let convo = super::ask(&app, &mut alice, &create("ci-declined")).await;
    assert_eq!(
        convo["state"], "awaiting_confirmation",
        "a create waits: {convo}"
    );
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);
    let (status, _, refused) = confirmed(&mut alice, &id, "msg_not_the_one", true).await;
    assert_eq!(status, StatusCode::CONFLICT, "another message: {refused}");
    // A caller that names no message is refused, and the call still waits.
    let (status, _, _) = alice
        .call_raw(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/confirm"),
            Some(json!({ "approve": true })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "no message named");
    let (_, still) = alice
        .call(
            Method::GET,
            &format!("/v1/assistant/conversations/{id}"),
            None,
        )
        .await;
    assert_eq!(still["state"], "awaiting_confirmation", "{still}");
    let (status, _, answer) = confirmed(&mut alice, &id, &message, false).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(answer["shown_once"], json!([]), "{answer}");
    assert_eq!(hooks_labelled(&mut alice, &slug, "ci-declined").await, 0);

    // Two confirmations at once: one hook, its values answered once.
    let convo = super::ask(&app, &mut alice, &create("ci-twice")).await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);
    let mut twin = alice.twin();
    let (first, second) = tokio::join!(
        confirmed(&mut alice, &id, &message, true),
        confirmed(&mut twin, &id, &message, true)
    );
    let mut statuses = [first.0, second.0];
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        [StatusCode::ACCEPTED, StatusCode::CONFLICT],
        "{first:?} {second:?}"
    );
    let issued: Vec<&Value> = [&first.2, &second.2]
        .into_iter()
        .filter_map(|a| a["shown_once"].as_array())
        .flatten()
        .collect();
    assert_eq!(issued.len(), 1, "{first:?} {second:?}");
    let mut pointers: Vec<&String> = issued[0]["values"].as_object().unwrap().keys().collect();
    pointers.sort_unstable();
    assert_eq!(
        pointers,
        ["/secret", "/token"],
        "only the values shown once"
    );
    let token = issued[0]["values"]["/token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("odh_"), "{issued:?}");
    assert_eq!(hooks_labelled(&mut alice, &slug, "ci-twice").await, 1);
    settled(&app, &mut alice, &id).await;
    let (_, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments/deploy-hooks?project={slug}"),
            None,
        )
        .await;
    let hook_id = listed
        .as_array()
        .or_else(|| listed["items"].as_array())
        .and_then(|hooks| hooks.iter().find(|h| h["label"] == "ci-twice"))
        .and_then(|h| h["id"].as_str())
        .unwrap()
        .to_owned();
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::ACCEPTED
    );

    // An admin asks for the rotate, is made a member (no `deployments:manage`), then confirms:
    // refused as that person when it runs; nothing is issued, the token still deploys.
    let bob_email = unique("bob");
    let mut bob = super::join(&app, &mut alice, &bob_email, "admin").await;
    let convo = super::ask(
        &app,
        &mut bob,
        &format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#),
    )
    .await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);
    let (_, me) = bob.call(Method::GET, "/v1/auth/me", None).await;
    let bob_id = me["account"]["id"].as_str().unwrap().to_owned();
    let team = me["workspace"]["id"].as_str().unwrap().to_owned();
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team}/members/{bob_id}"),
            Some(json!({ "role": "member" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _, answer) = confirmed(&mut bob, &id, &message, true).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(answer["shown_once"], json!([]), "{answer}");
    let convo = settled(&app, &mut bob, &id).await;
    assert!(convo.to_string().contains("refused"), "{convo}");
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::ACCEPTED,
        "nothing was rotated"
    );
}

/// What the hand-back answers for a call that ran and showed values once, when its own answer could
/// not be kept: the label the console's advice for a value not copied looks for.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
const RAN_NOT_KEPT_SHOWN: &str = "ran, but its answer could not be kept here: what it did stands, \
                                  and the values it showed once were [issued, not kept here]";
/// What the hand-back answers for a call that did not run (refused, or never reached).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
const NOT_RUN: &str = "not run: something went wrong after the confirmation";
/// What the hand-back answers for a call whose action answered an error, which may have done part
/// of its work.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
const FAILED_NOT_KEPT: &str = "failed: its action answered an error, which could not be kept \
                               here; what it did, if anything, stands";
/// What the hand-back answers for a call the person declined, when that answer could not be kept.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
const DECLINED_NOT_KEPT: &str =
    "declined: the person chose not to do this (its answer could not be kept here)";

/// What a step after a confirmed call breaks, in the tests below.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Breaks {
    /// Keeping the call's answer in the conversation; a later write, the hand-back's, does not
    /// fail.
    TheAnswer,
    /// Keeping any answer in the conversation, the hand-back's own too.
    EveryAnswer,
    /// Queueing the follow-up turn.
    TheFollowUp,
    /// Keeping the call's answer, once the conversation has moved on (as a follow-up turn queued
    /// by a commit that only seemed to fail leaves it).
    TheAnswerOnceMovedOn,
    /// Keeping any row of the conversation's: the call's answer, the hand-back's answers and its
    /// note. Only the conversation's state can still be handed back.
    EveryRow,
    /// Keeping the call's answer, once the next turn has asked for a confirmation of its own (as a
    /// follow-up turn queued by a commit that only seemed to fail, then run, leaves it).
    TheAnswerOnceAskedAgain,
}

/// Once a confirmed call has issued its values, a step after it that fails (here, keeping the
/// call's answer in the conversation) never loses them. A rotate has already ended the old token,
/// so the confirmation still answers the new values, once, and logs what failed without them. The
/// conversation is handed back, so it takes the person's next message and never waits for a
/// confirmation nothing waits for. The call is answered all the same (it ran, its answer not kept),
/// what went wrong is said in the words the API answers with, never the database's own, and the
/// next turn runs (a model refuses a call it has no answer for). Controls: the old token is refused
/// and the new one deploys; the same confirmation sent again is refused and issues nothing.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_shown_once_is_answered_when_a_step_after_its_call_fails() {
    a_step_after_the_call_fails(Breaks::TheAnswer).await;
}

/// The same when no answer can be kept at all, the hand-back's either: the conversation is handed
/// back without them, and the model is sent one for the call, so the next turn runs.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_shown_once_is_answered_when_no_answer_can_be_kept() {
    a_step_after_the_call_fails(Breaks::EveryAnswer).await;
}

/// The same when queueing the follow-up turn fails, after the call's answer is kept (the server
/// half).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_shown_once_is_answered_when_its_follow_up_turn_cannot_be_queued() {
    a_step_after_the_call_fails(Breaks::TheFollowUp).await;
}

/// A conversation is handed back only while it still waits for the confirmation. One that moved on
/// meanwhile (its follow-up turn queued) is left to that turn: nothing sets it idle, nor says
/// something went wrong. The values are answered all the same.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_back_leaves_a_conversation_that_moved_on() {
    a_step_after_the_call_fails(Breaks::TheAnswerOnceMovedOn).await;
}

/// When no row of the conversation can be kept, the hand-back's note and answers included, the
/// conversation is still handed back (its state alone), never left waiting for a confirmation no
/// message waits for. The model is sent an answer for the call all the same, so the next turn runs.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_back_that_can_keep_no_row_still_hands_back() {
    a_step_after_the_call_fails(Breaks::EveryRow).await;
}

/// A conversation whose next turn has asked for a confirmation of its own is not handed back: that
/// confirmation still waits, with its buttons, and nothing says something went wrong.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_back_leaves_a_confirmation_the_next_turn_asked_for() {
    a_step_after_the_call_fails(Breaks::TheAnswerOnceAskedAgain).await;
}

#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario, its variants side by side, reads better whole"
)]
async fn a_step_after_the_call_fails(breaks: Breaks) {
    // As in the test above: the capture is the process's subscriber, so the log checks below see
    // what is logged.
    assert!(
        super::logs::install(),
        "another subscriber was installed first: the log check would see nothing"
    );
    let failed = "a confirmed call ran, but what follows it failed";
    super::logs::watch(failed);
    // A deploy hook's token is told by its prefix: what is logged never holds one.
    super::logs::watch("odh_");
    let Some(app) = app().await else { return };
    let label = match breaks {
        Breaks::TheAnswer => "hooks-ai-lost",
        Breaks::EveryAnswer => "hooks-ai-none",
        Breaks::TheFollowUp => "hooks-ai-unqueued",
        Breaks::TheAnswerOnceMovedOn => "hooks-ai-moved",
        Breaks::EveryRow => "hooks-ai-norow",
        Breaks::TheAnswerOnceAskedAgain => "hooks-ai-asked",
    };
    let waits_for_the_test = matches!(
        breaks,
        Breaks::TheAnswerOnceMovedOn | Breaks::TheAnswerOnceAskedAgain
    );
    let (mut alice, slug, target) = owner_project_target(&app, label).await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": digest('a') }),
        &target,
    )
    .await;
    let resource = web["id"].as_str().unwrap().to_owned();
    let (status, hook) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/deploy-hooks?project={slug}"),
            Some(json!({ "label": "ci-lost", "resources": [resource] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{hook}");
    let hook_id = hook["id"].as_str().unwrap().to_owned();
    let token = hook["token"].as_str().unwrap().to_owned();
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#),
    )
    .await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);
    // This conversation's own log line.
    let its_line = format!("conversation={id}");
    super::logs::watch(&its_line);

    // After the rotate has run, keeping its answer in this conversation fails (the row holding
    // the hook's id, or any tool answer), or queueing the turn that follows it. The
    // conversation's id (a ULID) names the trigger; it and the hook's id are its arguments.
    assert!(id.chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
    assert!(
        hook_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "{hook_id}"
    );
    let trigger = format!("e2e_lost_{}", id.to_lowercase());
    let its_answer = "NEW.role = 'tool' AND NEW.conversation_id = TG_ARGV[0]
                      AND strpos(NEW.content, TG_ARGV[1]) > 0";
    let (function, table, refuses, first) = match breaks {
        Breaks::TheAnswer => (
            "p_assistant.e2e_refuse_tool_answer",
            "p_assistant.messages",
            its_answer,
            "",
        ),
        Breaks::EveryAnswer => (
            "p_assistant.e2e_refuse_every_answer",
            "p_assistant.messages",
            "NEW.role = 'tool' AND NEW.conversation_id = TG_ARGV[0]",
            "",
        ),
        Breaks::TheFollowUp => (
            "p_assistant.e2e_refuse_turn_job",
            "one_job",
            "NEW.kind = 'assistant.turn' AND NEW.payload->>'conversation_id' = TG_ARGV[0]",
            "",
        ),
        // It fails only once the test, holding the lock it waits for, has moved the
        // conversation on.
        Breaks::TheAnswerOnceMovedOn => (
            "p_assistant.e2e_refuse_answer_moved_on",
            "p_assistant.messages",
            its_answer,
            "PERFORM pg_advisory_lock(4404, hashtext(TG_ARGV[0]));
             PERFORM pg_advisory_unlock(4404, hashtext(TG_ARGV[0]));",
        ),
        Breaks::EveryRow => (
            "p_assistant.e2e_refuse_every_row",
            "p_assistant.messages",
            "NEW.conversation_id = TG_ARGV[0]",
            "",
        ),
        // As above, once the test has asked for a confirmation in the conversation's name.
        Breaks::TheAnswerOnceAskedAgain => (
            "p_assistant.e2e_refuse_answer_asked_again",
            "p_assistant.messages",
            its_answer,
            "PERFORM pg_advisory_lock(4404, hashtext(TG_ARGV[0]));
             PERFORM pg_advisory_unlock(4404, hashtext(TG_ARGV[0]));",
        ),
    };
    let triggers = TRIGGERS.lock().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE OR REPLACE FUNCTION {function}() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
           IF {refuses} THEN
             {first}
             RAISE EXCEPTION 'e2e: this step fails';
           END IF;
           RETURN NEW;
         END $$"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER {trigger} BEFORE INSERT ON {table} FOR EACH ROW
         EXECUTE FUNCTION {function}('{id}', '{hook_id}')"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    // The confirmation the next turn asks for, in `TheAnswerOnceAskedAgain`.
    let asked_again = format!("e2e_again_{}", id.to_lowercase());
    let (status, cache, answer) = if waits_for_the_test {
        let mut holder = app.inspect().acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock(4404, hashtext($1))")
            .bind(&id)
            .execute(&mut *holder)
            .await
            .unwrap();
        let moves_on = async {
            // Once keeping the call's answer waits for the lock, the conversation moves on.
            for _ in 0..super::looks(50) {
                // Its own wait: `pg_locks` shows every test's, and every database's.
                let waits: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_locks
                      WHERE locktype = 'advisory' AND NOT granted
                        AND classid = 4404 AND objid = hashtext($1)::oid AND objsubid = 2
                        AND database = (SELECT oid FROM pg_database
                                         WHERE datname = current_database())",
                )
                .bind(&id)
                .fetch_one(app.inspect())
                .await
                .unwrap();
                if waits > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if breaks == Breaks::TheAnswerOnceAskedAgain {
                // The next turn ran and asked for a confirmation of its own: the conversation
                // waits for it, as it waited for the one claimed.
                sqlx::query(
                    "INSERT INTO p_assistant.messages
                         (id, conversation_id, role, content, tool_calls, status)
                     VALUES ($1, $2, 'assistant', '', $3, 'awaiting_confirmation')",
                )
                .bind(&asked_again)
                .bind(&id)
                .bind(
                    json!([{ "id": "call_e2e_again", "name": "deployments.hooks_rotate",
                               "arguments": { "hook": hook_id } }]),
                )
                .execute(app.inspect())
                .await
                .unwrap();
            } else {
                sqlx::query(
                    "UPDATE p_assistant.conversations SET state = 'thinking' WHERE id = $1",
                )
                .bind(&id)
                .execute(app.inspect())
                .await
                .unwrap();
            }
            sqlx::query("SELECT pg_advisory_unlock(4404, hashtext($1))")
                .bind(&id)
                .execute(&mut *holder)
                .await
                .unwrap();
        };
        let (confirmation, ()) = tokio::join!(confirmed(&mut alice, &id, &message, true), moves_on);
        confirmation
    } else {
        confirmed(&mut alice, &id, &message, true).await
    };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER {trigger} ON {table}"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    drop(triggers);

    // The values are answered anyway, once.
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(cache, "no-store", "{answer}");
    let shown = answer["shown_once"].as_array().unwrap();
    assert_eq!(shown.len(), 1, "{answer}");
    let fresh = shown[0]["values"]["/token"].as_str().unwrap().to_owned();
    assert!(fresh.starts_with("odh_") && fresh != token, "{answer}");
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::UNAUTHORIZED,
        "the old token is refused"
    );
    assert_eq!(
        hook_answers(&app, &hook_id, &fresh).await,
        StatusCode::ACCEPTED,
        "the new one deploys"
    );
    assert!(super::logs::seen(failed) > 0, "what failed is logged");
    assert!(super::logs::seen(&its_line) > 0, "for this conversation");
    assert_eq!(super::logs::seen("odh_"), 0, "without the values");
    assert_eq!(
        super::tables_holding(&app, &fresh).await,
        Vec::<String>::new()
    );

    // Sent again, it is refused and issues nothing.
    let (status, _, again) = confirmed(&mut alice, &id, &message, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert!(!again.to_string().contains("odh"), "{again}");

    let (status, convo) = alice
        .call(
            Method::GET,
            &format!("/v1/assistant/conversations/{id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{convo}");
    let messages = convo["messages"].as_array().unwrap();
    let notes: Vec<&str> = messages
        .iter()
        .filter(|m| m["status"] == "error")
        .filter_map(|m| m["content"].as_str())
        .collect();
    let answers: Vec<&str> = messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();

    if breaks == Breaks::TheAnswerOnceMovedOn {
        // Moved on: left to its turn, as it was.
        assert_eq!(convo["state"], "thinking", "{convo}");
        assert_eq!(notes, Vec::<&str>::new(), "{convo}");
        return;
    }
    if breaks == Breaks::TheAnswerOnceAskedAgain {
        // Asked again: the new confirmation still waits, with nothing said to have gone wrong.
        assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
        assert_eq!(super::waiting_message(&convo), asked_again, "{convo}");
        assert_eq!(notes, Vec::<&str>::new(), "{convo}");
        assert_eq!(answers, Vec::<&str>::new(), "{convo}");
        return;
    }

    // Handed back: no confirmation waits, and the conversation says what went wrong in the words
    // the API answers with (a database that failed is "unavailable"; its own words, the failing
    // statement's among them, are not the API's), unless no row of it could be kept.
    assert_eq!(convo["state"], "idle", "{convo}");
    let said: &[&str] = if breaks == Breaks::EveryRow {
        &[]
    } else {
        &["Something went wrong after the confirmation: postgres is unavailable"]
    };
    assert_eq!(notes, said, "{convo}");
    assert!(
        !convo.to_string().contains("e2e: this step fails"),
        "{convo}"
    );
    // The call is answered: with its own answer when keeping it did not fail; else with what became
    // of it, when that can be kept. A call that showed values once says so, so the console's advice
    // for a value not copied shows under it.
    match breaks {
        Breaks::TheAnswer => assert_eq!(answers, [RAN_NOT_KEPT_SHOWN], "{convo}"),
        Breaks::EveryAnswer | Breaks::EveryRow => {
            assert_eq!(answers, Vec::<&str>::new(), "{convo}");
        }
        Breaks::TheFollowUp => {
            assert_eq!(answers.len(), 1, "{convo}");
            assert!(answers[0].contains(&hook_id), "its own answer: {convo}");
        }
        Breaks::TheAnswerOnceMovedOn | Breaks::TheAnswerOnceAskedAgain => unreachable!(),
    }

    // It takes the person's next message, and the next turn runs: the model (which refuses a
    // call it has no answer for, as a provider does) answers it.
    let (status, sent) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/messages"),
            Some(json!({ "content": "thanks" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let convo = settled(&app, &mut alice, &id).await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let messages = convo["messages"].as_array().unwrap();
    let said = messages
        .iter()
        .rposition(|m| m["role"] == "user" && m["content"] == "thanks")
        .unwrap();
    assert_eq!(
        messages[said + 1..]
            .iter()
            .map(|m| (
                m["role"].as_str(),
                m["status"].as_str(),
                m["content"].as_str()
            ))
            .collect::<Vec<_>>(),
        [(Some("assistant"), Some("done"), Some("thanks"))],
        "{convo}"
    );
}

/// What the person may do now is worked out before the call is claimed, so a failure to work it out
/// leaves the call waiting. Here the person's role bindings cannot be read (one of them names no
/// preset): the confirmation is refused, nothing runs (the old token still deploys), and the call
/// still waits; once they can be read, the same confirmation runs it and answers its values once.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confirmation_that_cannot_work_out_the_tools_leaves_its_call_waiting() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "hooks-ai-unread").await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": digest('b') }),
        &target,
    )
    .await;
    let resource = web["id"].as_str().unwrap().to_owned();
    let (status, hook) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/deploy-hooks?project={slug}"),
            Some(json!({ "label": "ci-unread", "resources": [resource] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{hook}");
    let hook_id = hook["id"].as_str().unwrap().to_owned();
    let token = hook["token"].as_str().unwrap().to_owned();
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#),
    )
    .await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);

    // A binding of the person's that names no preset: reading their bindings fails (the
    // assistant's tools read them; the check that they may use the assistant does not).
    let (account, workspace): (String, String) = sqlx::query_as(
        "SELECT account_id, workspace_id FROM p_assistant.conversations WHERE id = $1",
    )
    .bind(&id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let binding = format!("rbd_e2e_{}", id.to_lowercase());
    sqlx::query(
        "INSERT INTO one_role_bindings
             (id, workspace_id, subject_kind, subject_id, grant_kind, grant_name, scope_kind,
              created_by)
         VALUES ($1, $2, 'account', $3, 'preset', 'e2e-no-such-preset', 'workspace', $3)",
    )
    .bind(&binding)
    .bind(&workspace)
    .bind(&account)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, _, refused) = confirmed(&mut alice, &id, &message, true).await;
    assert!(status.is_server_error(), "{status} {refused}");
    assert!(!refused.to_string().contains("odh"), "{refused}");
    let (_, still) = alice
        .call(
            Method::GET,
            &format!("/v1/assistant/conversations/{id}"),
            None,
        )
        .await;
    assert_eq!(still["state"], "awaiting_confirmation", "{still}");
    assert_eq!(super::waiting_message(&still), message, "{still}");

    // Once the bindings can be read again (the binding ended), the same confirmation runs it.
    sqlx::query(
        "UPDATE one_role_bindings SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(&binding)
    .execute(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::ACCEPTED,
        "nothing ran: the old token still deploys"
    );
    let (status, cache, answer) = confirmed(&mut alice, &id, &message, true).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(cache, "no-store", "{answer}");
    let shown = answer["shown_once"].as_array().unwrap();
    assert_eq!(shown.len(), 1, "{answer}");
    let fresh = shown[0]["values"]["/token"].as_str().unwrap().to_owned();
    assert!(fresh.starts_with("odh_") && fresh != token, "{answer}");
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::UNAUTHORIZED,
        "the old token is refused"
    );
}

/// A turn whose model call fails keeps, of the failure, the words the API answers with, never the
/// provider's or the database's own text, which the model would be sent on the next turn. Control:
/// the conversation takes the next message, and its turn runs.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_turn_keeps_the_words_the_api_answers_with() {
    let Some(app) = app().await else { return };
    let (mut alice, _, _) = owner_project_target(&app, "ai-turn-fails").await;
    let convo = super::ask(&app, &mut alice, "fail e2e: the provider's own words").await;
    let id = convo["id"].as_str().unwrap().to_owned();
    assert_eq!(convo["state"], "idle", "{convo}");
    let notes: Vec<&str> = convo["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["status"] == "error")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(
        notes,
        ["Something went wrong talking to the model: model-fake is unavailable"],
        "{convo}"
    );
    // Only the person's own message holds the provider's words.
    let holding = convo["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("the provider's own words"))
        })
        .map(|m| m["role"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(holding, [Some("user")], "{convo}");

    let (status, sent) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/messages"),
            Some(json!({ "content": "thanks" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let convo = settled(&app, &mut alice, &id).await;
    let last = convo["messages"].as_array().unwrap().last().cloned();
    assert_eq!(
        last.as_ref()
            .map(|m| (m["role"].clone(), m["content"].clone())),
        Some((json!("assistant"), json!("thanks"))),
        "{convo}"
    );
}

/// A signed-in owner's project with `n` deploy hooks (labelled `label`): the owner, and each
/// hook's id and token.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn project_hooks(app: &App, label: &str, n: usize) -> (Client, Vec<(String, String)>) {
    let (mut alice, slug, target) = owner_project_target(app, label).await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": digest('c') }),
        &target,
    )
    .await;
    let resource = web["id"].as_str().unwrap().to_owned();
    let mut hooks = Vec::new();
    for i in 0..n {
        let (status, hook) = alice
            .call(
                Method::POST,
                &format!("/v1/deployments/deploy-hooks?project={slug}"),
                Some(json!({ "label": format!("{label}-{i}"), "resources": [resource] })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{hook}");
        hooks.push((
            hook["id"].as_str().unwrap().to_owned(),
            hook["token"].as_str().unwrap().to_owned(),
        ));
    }
    (alice, hooks)
}

/// Conversation `convo`'s notes (its messages in error) and tool answers, in order.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
fn notes_and_answers(convo: &Value) -> (Vec<String>, Vec<String>) {
    let messages = convo["messages"].as_array().cloned().unwrap_or_default();
    let of = |keep: &dyn Fn(&Value) -> bool| -> Vec<String> {
        messages
            .iter()
            .filter(|m| keep(m))
            .filter_map(|m| m["content"].as_str().map(str::to_owned))
            .collect()
    };
    (
        of(&|m| m["status"] == "error"),
        of(&|m| m["role"] == "tool"),
    )
}

/// The tests here that put a trigger on a table every test writes (`p_assistant.messages`,
/// `p_assistant.conversations`, `p_deployments.hooks`, `p_billing.accounts`, `one_job`) take turns,
/// from before their first `CREATE TRIGGER` to after their last `DROP TRIGGER`, the hold in between
/// included. Two at once wait on each other through the test process, where Postgres sees no
/// deadlock: one test holds an advisory lock that the app's insert waits for in a trigger, holding
/// `ROW EXCLUSIVE` on the table; the other test's `CREATE` or `DROP TRIGGER` asks for `ACCESS
/// EXCLUSIVE` on that table and queues behind the insert; and the first test's own writes to the
/// table, which it makes before it lets go of its lock, queue behind that request. The transactions
/// left open then hold the cluster's horizon, so every e2e test on the same Postgres that waits for
/// it fails too.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
static TRIGGERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Panics unless a test holds [`TRIGGERS`]: every trigger these tests make or drop is made or
/// dropped while it is held.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
fn under_triggers() {
    assert!(
        TRIGGERS.try_lock().is_err(),
        "take `TRIGGERS` before making or dropping a trigger"
    );
}

/// A trigger named for conversation `id` refusing, before insert into `table`, the rows for
/// which `refuses` holds (`TG_ARGV[0]` is `id`, `TG_ARGV[1]` is `arg`): its name, for its drop.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn refusing(
    app: &App,
    id: &str,
    table: &str,
    when: &str,
    refuses: &str,
    arg: &str,
) -> String {
    under_triggers();
    assert!(id.chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
    assert!(
        arg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "{arg}"
    );
    let name = format!(
        "e2e_refuse_{}",
        ulid::Ulid::new().to_string().to_lowercase()
    );
    let function = format!("p_assistant.{name}");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION {function}() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
           IF {refuses} THEN
             RAISE EXCEPTION 'e2e: the database''s own words';
           END IF;
           RETURN NEW;
         END $$"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER {name} BEFORE {when} ON {table} FOR EACH ROW
         EXECUTE FUNCTION {function}('{id}', '{arg}')"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    format!("{name} ON {table}")
}

#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn dropped(app: &App, trigger: &str) {
    under_triggers();
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TRIGGER {trigger}")))
        .execute(app.inspect())
        .await
        .unwrap();
}

/// The class of the advisory locks the holds below wait on.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
const HOLD: i32 = 4406;

/// A connection of the test's own to the app's database, outside the app's pool, which the app's
/// own loops share (six connections): holding locks ([`hold`]) and watching who waits on them
/// ([`held_on`]) takes nothing from the app, on a machine slow enough for a pool's acquire to time
/// out. Dropped, it closes, and the locks it holds go with it.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn own_connection(app: &App) -> sqlx::PgConnection {
    use sqlx::Connection as _;
    sqlx::PgConnection::connect_with(&app.inspect().connect_options())
        .await
        .unwrap()
}

/// A key of its own for a hold ([`holding`]).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
fn hold_key() -> i32 {
    i32::try_from(ulid::Ulid::new().random() % 1_000_000_000).unwrap_or(1)
}

/// A trigger that holds, before `when` on `table`, each row for which `holds` (SQL on `NEW`) is
/// true, until the test lets go of the advisory lock `(HOLD, key)` it took first ([`hold`]): its
/// name, for its drop. `holds` names the rows by literal ids, which the caller checks.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn holding(app: &App, table: &str, when: &str, holds: &str, key: i32) -> String {
    under_triggers();
    let name = format!("e2e_hold_{}", ulid::Ulid::new().to_string().to_lowercase());
    let function = format!("p_assistant.{name}");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION {function}() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
           IF {holds} THEN
             PERFORM pg_advisory_lock({HOLD}, {key});
             PERFORM pg_advisory_unlock({HOLD}, {key});
           END IF;
           RETURN NEW;
         END $$"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER {name} BEFORE {when} ON {table} FOR EACH ROW EXECUTE FUNCTION {function}()"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    format!("{name} ON {table}")
}

/// Takes the advisory lock `(HOLD, key)` on `holder`: the rows a trigger [`holding`] on `key`
/// holds wait for it.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn hold(holder: &mut sqlx::PgConnection, key: i32) {
    sqlx::query("SELECT pg_advisory_lock($1, $2)")
        .bind(HOLD)
        .bind(key)
        .execute(holder)
        .await
        .unwrap();
}

/// Lets go of the advisory lock `(HOLD, key)` that `holder` took ([`hold`]).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn let_go(holder: &mut sqlx::PgConnection, key: i32) {
    sqlx::query("SELECT pg_advisory_unlock($1, $2)")
        .bind(HOLD)
        .bind(key)
        .execute(holder)
        .await
        .unwrap();
}

/// The backend held on `key` ([`holding`]), once one is: two minutes at most. It watches through
/// `watcher` ([`own_connection`]).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn held_on(watcher: &mut sqlx::PgConnection, key: i32) -> i32 {
    for _ in 0..super::looks(50) {
        let held: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_locks
              WHERE locktype = 'advisory' AND classid::bigint = $1 AND objid::bigint = $2
                AND objsubid = 2 AND NOT granted
              LIMIT 1",
        )
        .bind(i64::from(HOLD))
        .bind(i64::from(key))
        .fetch_optional(&mut *watcher)
        .await
        .unwrap();
        if let Some(pid) = held {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nothing was held on {key}");
}

/// How many backends wait on a lock that backend `pid` holds, watched through `watcher`.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn waiting_on(watcher: &mut sqlx::PgConnection, pid: i32) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
    )
    .bind(pid)
    .fetch_one(watcher)
    .await
    .unwrap()
}

/// The state of conversation `id`, read through `watcher`.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn state_of(watcher: &mut sqlx::PgConnection, id: &str) -> String {
    sqlx::query_scalar("SELECT state FROM p_assistant.conversations WHERE id = $1")
        .bind(id)
        .fetch_one(watcher)
        .await
        .unwrap()
}

/// What a conversation keeps of a failure, and so what the model provider is sent, is the words the
/// API answers with, never internal or database text. Here an action fails in its database (its
/// tool answer), and the person's tools cannot be worked out for a turn (its note). Neither the
/// conversation, as the console reads it, nor any request to the model holds the database's own
/// words. Control: the model is sent the tool answer, in the API's words.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_is_kept_and_sent_in_the_words_the_api_answers_with() {
    let Some(app) = app().await else { return };
    let (mut alice, hooks) = project_hooks(&app, "ai-db-words", 1).await;
    let (hook_id, token) = hooks[0].clone();
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#),
    )
    .await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);
    let database = "e2e: the database's own words";
    let before = ever_one_plugin_model_fake::requests_holding(database);

    // The rotate fails in its database.
    let triggers = TRIGGERS.lock().await;
    let trigger = refusing(
        &app,
        &id,
        "p_deployments.hooks",
        "UPDATE",
        "NEW.id = TG_ARGV[1]",
        &hook_id,
    )
    .await;
    let (status, _, answer) = confirmed(&mut alice, &id, &message, true).await;
    dropped(&app, &trigger).await;
    drop(triggers);
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(answer["shown_once"], json!([]), "{answer}");
    let convo = settled(&app, &mut alice, &id).await;
    let (_, answers) = notes_and_answers(&convo);
    assert_eq!(answers, ["error: postgres is unavailable"], "{convo}");
    assert!(!convo.to_string().contains(database), "{convo}");
    assert!(
        !convo.to_string().contains("error returned from database"),
        "{convo}"
    );
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::ACCEPTED,
        "nothing ran: the old token still deploys"
    );
    // The model was sent the answer, in the API's words.
    assert!(
        ever_one_plugin_model_fake::requests_holding("error: postgres is unavailable") > 0,
        "the model is sent the call's answer"
    );

    // The person's tools cannot be worked out (a binding of theirs names no preset): the turn
    // says so, in the API's words.
    let (account, workspace): (String, String) = sqlx::query_as(
        "SELECT account_id, workspace_id FROM p_assistant.conversations WHERE id = $1",
    )
    .bind(&id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let binding = format!("rbd_e2e_words_{}", id.to_lowercase());
    let preset = "e2e-a-preset-of-no-name";
    sqlx::query(
        "INSERT INTO one_role_bindings
             (id, workspace_id, subject_kind, subject_id, grant_kind, grant_name, scope_kind,
              created_by)
         VALUES ($1, $2, 'account', $3, 'preset', $4, 'workspace', $3)",
    )
    .bind(&binding)
    .bind(&workspace)
    .bind(&account)
    .bind(preset)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, sent) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/messages"),
            Some(json!({ "content": "and now?" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let convo = settled(&app, &mut alice, &id).await;
    sqlx::query(
        "UPDATE one_role_bindings SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(&binding)
    .execute(app.inspect())
    .await
    .unwrap();
    let last = convo["messages"].as_array().unwrap().last().cloned();
    assert_eq!(
        last.as_ref().and_then(|m| m["content"].as_str()),
        Some("I can't act here: postgres is unavailable"),
        "{convo}"
    );
    assert!(!convo.to_string().contains(preset), "{convo}");

    // The next turn sends the model the conversation as kept: neither failure's own words.
    let (status, sent) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/messages"),
            Some(json!({ "content": "thanks" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let convo = settled(&app, &mut alice, &id).await;
    let last = convo["messages"].as_array().unwrap().last().cloned();
    assert_eq!(
        last.as_ref().and_then(|m| m["content"].as_str()),
        Some("thanks"),
        "{convo}"
    );
    assert_eq!(
        ever_one_plugin_model_fake::requests_holding(database),
        before,
        "{convo}"
    );
    assert_eq!(
        ever_one_plugin_model_fake::requests_holding(preset),
        0,
        "{convo}"
    );
}

/// When a call's answer cannot be kept, the hand-back answers it with what became of it. A call
/// whose action failed is never answered "ran", nor "not run" (an action may fail after part of its
/// work), but "failed"; a call the person declined is answered as declined. Nothing having run, the
/// confirmation answers the error, after the hand-back. Controls: the old tokens still deploy, and
/// each conversation takes the next message.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "two scenarios side by side, the failed call and the declined one, read better whole"
)]
async fn a_call_that_failed_or_was_declined_is_answered_so_when_its_answer_cannot_be_kept() {
    let Some(app) = app().await else { return };
    let (mut alice, hooks) = project_hooks(&app, "ai-not-run", 2).await;

    // A call whose action fails, and whose answer (the error) cannot be kept.
    let (hook_id, token) = hooks[0].clone();
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#),
    )
    .await;
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);
    let triggers = TRIGGERS.lock().await;
    let fails = refusing(
        &app,
        &id,
        "p_deployments.hooks",
        "UPDATE",
        "NEW.id = TG_ARGV[1]",
        &hook_id,
    )
    .await;
    let unkept = refusing(
        &app,
        &id,
        "p_assistant.messages",
        "INSERT",
        "NEW.role = 'tool' AND NEW.conversation_id = TG_ARGV[0] AND NEW.content LIKE 'error:%'",
        "error",
    )
    .await;
    let (status, _, answer) = confirmed(&mut alice, &id, &message, true).await;
    dropped(&app, &fails).await;
    dropped(&app, &unkept).await;
    drop(triggers);
    let convo = settled(&app, &mut alice, &id).await;
    let (notes, answers) = notes_and_answers(&convo);
    assert_eq!(answers, [FAILED_NOT_KEPT], "{convo}");
    assert_eq!(
        notes,
        ["Something went wrong after the confirmation: postgres is unavailable"],
        "{convo}"
    );
    assert_eq!(convo["state"], "idle", "{convo}");
    assert!(status.is_server_error(), "nothing ran: {status} {answer}");
    assert!(!answer.to_string().contains("odh"), "{answer}");
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::ACCEPTED,
        "the old token still deploys"
    );

    // A call the person declined, whose answer cannot be kept.
    let (other, other_token) = hooks[1].clone();
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call deployments.hooks_rotate {{"hook":"{other}"}}"#),
    )
    .await;
    let declined_in = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);
    let triggers = TRIGGERS.lock().await;
    let unkept = refusing(
        &app,
        &declined_in,
        "p_assistant.messages",
        "INSERT",
        "NEW.role = 'tool' AND NEW.conversation_id = TG_ARGV[0]
         AND NEW.content = 'declined: the person chose not to do this'",
        "declined",
    )
    .await;
    let (status, _, answer) = confirmed(&mut alice, &declined_in, &message, false).await;
    dropped(&app, &unkept).await;
    drop(triggers);
    let convo = settled(&app, &mut alice, &declined_in).await;
    let (notes, answers) = notes_and_answers(&convo);
    assert_eq!(answers, [DECLINED_NOT_KEPT], "{convo}");
    assert_eq!(
        notes,
        ["Something went wrong after the confirmation: postgres is unavailable"],
        "{convo}"
    );
    assert_eq!(convo["state"], "idle", "{convo}");
    assert!(status.is_server_error(), "{status} {answer}");
    assert_eq!(
        hook_answers(&app, &other, &other_token).await,
        StatusCode::ACCEPTED,
        "declined: the old token still deploys"
    );

    // Each takes the next message, and its turn runs.
    for conversation in [&id, &declined_in] {
        let (status, sent) = alice
            .call(
                Method::POST,
                &format!("/v1/assistant/conversations/{conversation}/messages"),
                Some(json!({ "content": "thanks" })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
        let convo = settled(&app, &mut alice, conversation).await;
        let last = convo["messages"].as_array().unwrap().last().cloned();
        assert_eq!(
            last.as_ref().and_then(|m| m["content"].as_str()),
            Some("thanks"),
            "{convo}"
        );
    }
}

/// `NOT_RUN`: of a confirmation with two calls, when the first one's answer cannot be kept, the
/// second never runs and is answered "not run"; the first, which ran and showed values once, says
/// so. The values it issued are answered, once. Controls: the first hook's old token is refused,
/// the second's still deploys.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_after_one_whose_answer_cannot_be_kept_never_runs() {
    let Some(app) = app().await else { return };
    let (mut alice, hooks) = project_hooks(&app, "ai-two-calls", 2).await;
    let ((first, first_token), (second, second_token)) = (hooks[0].clone(), hooks[1].clone());
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(
            r#"calls [{{"name":"deployments.hooks_rotate","arguments":{{"hook":"{first}"}}}},{{"name":"deployments.hooks_rotate","arguments":{{"hook":"{second}"}}}}]"#
        ),
    )
    .await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);
    let triggers = TRIGGERS.lock().await;
    let unkept = refusing(
        &app,
        &id,
        "p_assistant.messages",
        "INSERT",
        "NEW.role = 'tool' AND NEW.conversation_id = TG_ARGV[0]
         AND strpos(NEW.content, TG_ARGV[1]) > 0",
        &first,
    )
    .await;
    let (status, cache, answer) = confirmed(&mut alice, &id, &message, true).await;
    dropped(&app, &unkept).await;
    drop(triggers);
    let convo = settled(&app, &mut alice, &id).await;
    let (notes, answers) = notes_and_answers(&convo);
    assert_eq!(answers, [RAN_NOT_KEPT_SHOWN, NOT_RUN], "{convo}");
    assert_eq!(
        notes,
        ["Something went wrong after the confirmation: postgres is unavailable"],
        "{convo}"
    );
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(cache, "no-store", "{answer}");
    let shown = answer["shown_once"].as_array().unwrap();
    assert_eq!(shown.len(), 1, "the first call's values only: {answer}");
    let fresh = shown[0]["values"]["/token"].as_str().unwrap().to_owned();
    assert_eq!(
        hook_answers(&app, &first, &first_token).await,
        StatusCode::UNAUTHORIZED,
        "the first ran"
    );
    assert_eq!(
        hook_answers(&app, &first, &fresh).await,
        StatusCode::ACCEPTED,
        "its new token deploys"
    );
    assert_eq!(
        hook_answers(&app, &second, &second_token).await,
        StatusCode::ACCEPTED,
        "the second never ran"
    );
    assert_eq!(
        super::tables_holding(&app, &fresh).await,
        Vec::<String>::new()
    );
}

/// The state of conversation `id` as stored, read without the API (a read through the API is the
/// person's, and takes what waits for them), once the queue is drained and it no longer waits
/// for a confirmation or thinks, or after about ten seconds.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn stored_state_once_moved(app: &App, id: &str) -> String {
    let mut state = String::new();
    for _ in 0..super::looks(50) {
        app.drain_jobs().await;
        state = sqlx::query_scalar("SELECT state FROM p_assistant.conversations WHERE id = $1")
            .bind(id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
        if state == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    state
}

/// What follows a confirmation's claim runs to its end whatever becomes of its request. A client
/// that goes away (or a proxy that stops waiting) after the call ran leaves no call without its
/// answer, no conversation claimed with nothing to confirm, and no value lost: the values the call
/// showed once wait for the person who may have them, in this process's memory only, and their next
/// read of the conversation shows them, once. Here the request is dropped, as hyper drops a handler
/// whose client went away, while the call's answer is being kept (it waits on a lock the test
/// holds).
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario, from the dropped request to the next message, reads better whole"
)]
async fn a_confirmation_whose_request_is_dropped_after_its_call_ran_still_goes_on() {
    assert!(
        super::logs::install(),
        "another subscriber was installed first: the log check would see nothing"
    );
    // A deploy hook's token is told by its prefix: what is logged never holds one.
    super::logs::watch("odh_");
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "hooks-ai-dropped").await;
    let web = placed(
        &mut alice,
        &slug,
        "web",
        json!({ "image": digest('a') }),
        &target,
    )
    .await;
    let resource = web["id"].as_str().unwrap().to_owned();
    let (status, hook) = alice
        .call(
            Method::POST,
            &format!("/v1/deployments/deploy-hooks?project={slug}"),
            Some(json!({ "label": "ci-dropped", "resources": [resource] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{hook}");
    let hook_id = hook["id"].as_str().unwrap().to_owned();
    let token = hook["token"].as_str().unwrap().to_owned();
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#),
    )
    .await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);

    // Keeping the call's answer waits for a lock the test holds: by then the rotate has run.
    assert!(id.chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
    let trigger = format!("e2e_dropped_{}", id.to_lowercase());
    let triggers = TRIGGERS.lock().await;
    sqlx::query(
        "CREATE OR REPLACE FUNCTION p_assistant.e2e_hold_tool_answer() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.role = 'tool' AND NEW.conversation_id = TG_ARGV[0] THEN
             PERFORM pg_advisory_lock(4404, hashtext(TG_ARGV[0]));
             PERFORM pg_advisory_unlock(4404, hashtext(TG_ARGV[0]));
           END IF;
           RETURN NEW;
         END $$",
    )
    .execute(app.inspect())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER {trigger} BEFORE INSERT ON p_assistant.messages FOR EACH ROW
         EXECUTE FUNCTION p_assistant.e2e_hold_tool_answer('{id}')"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    let mut holder = app.inspect().acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(4404, hashtext($1))")
        .bind(&id)
        .execute(&mut *holder)
        .await
        .unwrap();
    {
        let held = async {
            for _ in 0..super::looks(50) {
                // Its own wait: `pg_locks` shows every test's, and every database's.
                let waits: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_locks
                      WHERE locktype = 'advisory' AND NOT granted
                        AND classid = 4404 AND objid = hashtext($1)::oid AND objsubid = 2
                        AND database = (SELECT oid FROM pg_database
                                         WHERE datname = current_database())",
                )
                .bind(&id)
                .fetch_one(app.inspect())
                .await
                .unwrap();
                if waits > 0 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("keeping the call's answer never waited");
        };
        tokio::select! {
            (status, _, answer) = confirmed(&mut alice, &id, &message, true) => {
                panic!("answered while its call's answer waits: {status} {answer}")
            }
            () = held => {}
        }
        // Leaving this block drops the request, as hyper drops it when its client goes away.
    }
    sqlx::query("SELECT pg_advisory_unlock(4404, hashtext($1))")
        .bind(&id)
        .execute(&mut *holder)
        .await
        .unwrap();
    drop(holder);

    // What followed the claim ran to its end: the call's answer is kept and the follow-up turn
    // has run, so the conversation waits for the person's next message.
    let state = stored_state_once_moved(&app, &id).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER {trigger} ON p_assistant.messages"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    drop(triggers);
    assert_eq!(state, "idle", "the conversation moved on");

    // The person's next read shows the values the dropped answer held, once, never cached.
    let (status, headers, bytes) = alice
        .call_raw(
            Method::GET,
            &format!("/v1/assistant/conversations/{id}"),
            None,
        )
        .await;
    let convo: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::OK, "{convo}");
    assert_eq!(
        headers
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "{convo}"
    );
    let shown = convo["shown_once"].as_array().cloned().unwrap_or_default();
    assert_eq!(shown.len(), 1, "{convo}");
    let fresh = shown[0]["values"]["/token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(fresh.starts_with("odh_") && fresh != token, "{convo}");
    // The rotate ran once: the old token is refused, the value shown is the one that deploys.
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::UNAUTHORIZED,
        "the old token is refused"
    );
    assert_eq!(
        hook_answers(&app, &hook_id, &fresh).await,
        StatusCode::ACCEPTED,
        "the value shown deploys"
    );
    let messages = convo["messages"].as_array().unwrap();
    let answers: Vec<&Value> = messages.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(answers.len(), 1, "its call is answered once: {convo}");
    assert!(
        !convo["messages"].to_string().contains(&fresh),
        "the conversation never holds the value: {convo}"
    );
    // Once: the next read shows it no more.
    let (status, again) = alice
        .call(
            Method::GET,
            &format!("/v1/assistant/conversations/{id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert!(
        again["shown_once"]
            .as_array()
            .is_none_or(std::vec::Vec::is_empty),
        "{again}"
    );
    assert!(!again.to_string().contains(&fresh), "{again}");
    // Never stored, never logged.
    assert_eq!(
        super::tables_holding(&app, &fresh).await,
        Vec::<String>::new()
    );
    assert_eq!(super::logs::seen("odh_"), 0, "no value is logged");

    // The confirmation sent again is refused and issues nothing; the next message is taken.
    let (status, _, refused) = confirmed(&mut alice, &id, &message, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(!refused.to_string().contains("odh"), "{refused}");
    let (status, sent) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/messages"),
            Some(json!({ "content": "thanks" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let convo = settled(&app, &mut alice, &id).await;
    let last = convo["messages"].as_array().unwrap().last().cloned();
    assert_eq!(
        last.as_ref()
            .map(|m| (m["role"].clone(), m["content"].clone())),
        Some((json!("assistant"), json!("thanks"))),
        "{convo}"
    );
}

/// What the sweep says in a conversation it hands back.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
const SWEPT: &str = "Something went wrong after the confirmation: it did not finish in time and \
                     may still be running, so check what it did before doing it again";
/// What the sweep answers a confirmed call to an action that shows values once, left without an
/// answer: it may have run, and the label the console's advice for a value not copied looks for.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
const NO_ANSWER_SHOWN: &str = "no answer was kept for this call: it may have run, so check before \
                               doing it again; a value it showed once was [issued, not kept here]";

/// The state of conversation `id` as stored.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn stored_state(app: &App, id: &str) -> String {
    sqlx::query_scalar("SELECT state FROM p_assistant.conversations WHERE id = $1")
        .bind(id)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// 6i, the restart sweep: a confirmation whose task is gone after its claim (the process stopped
/// between the two) leaves its conversation waiting with nothing to confirm. The sweep hands it
/// back once the claim is older than its bound: the call is answered that no answer was kept
/// (with the label of a value it may have shown once), the conversation says what went wrong,
/// once, and it takes the next message. The same confirmation, sent again while the sweep runs,
/// is refused and never runs the call: the claim is never opened again, so the old token still
/// deploys. Control: a claim younger than the bound, whose task may still be running, is left
/// alone.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario, the claim left behind and the one still young, reads better whole"
)]
async fn a_claim_whose_task_is_gone_is_handed_back_once_and_never_runs_again() {
    let Some(app) = app().await else { return };
    let (mut alice, hooks) = project_hooks(&app, "ai-swept", 2).await;
    let sweep = app
        .jobs
        .handler("assistant.sweep")
        .expect("the assistant's sweep is registered");

    // Two conversations, each with its rotate claimed and nothing after: their tasks are gone.
    let mut claimed = Vec::new();
    for (hook_id, _) in &hooks {
        let convo = super::ask(
            &app,
            &mut alice,
            &format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#),
        )
        .await;
        assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
        let id = convo["id"].as_str().unwrap().to_owned();
        let message = super::waiting_message(&convo);
        sqlx::query("UPDATE p_assistant.messages SET status = 'confirmed' WHERE id = $1")
            .bind(&message)
            .execute(app.inspect())
            .await
            .unwrap();
        claimed.push((id, message));
    }
    // The first claim is an hour old; the second is new.
    let ((old, old_message), (young, _)) = (claimed[0].clone(), claimed[1].clone());
    sqlx::query(
        "UPDATE p_assistant.conversations SET updated_at = now() - interval '1 hour'
          WHERE id = $1",
    )
    .bind(&old)
    .execute(app.inspect())
    .await
    .unwrap();

    // The sweep, and the same confirmation sent again, at once.
    let (outcome, (status, _, again)) = tokio::join!(
        sweep.run(json!({})),
        confirmed(&mut alice, &old, &old_message, true)
    );
    assert!(
        matches!(outcome, ever_one_plugin_api::JobOutcome::Done),
        "{outcome:?}"
    );
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert!(!again.to_string().contains("odh"), "{again}");
    // A second sweep finds nothing more to do.
    assert!(matches!(
        sweep.run(json!({})).await,
        ever_one_plugin_api::JobOutcome::Done
    ));
    assert_eq!(
        hook_answers(&app, &hooks[0].0, &hooks[0].1).await,
        StatusCode::ACCEPTED,
        "the call never ran: the old token still deploys"
    );

    // Handed back once: what went wrong said, the call answered.
    let convo = settled(&app, &mut alice, &old).await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let (notes, answers) = notes_and_answers(&convo);
    assert_eq!(notes, [SWEPT], "{convo}");
    assert_eq!(answers, [NO_ANSWER_SHOWN], "{convo}");
    // It takes the next message, and its turn runs.
    let (status, sent) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{old}/messages"),
            Some(json!({ "content": "thanks" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let convo = settled(&app, &mut alice, &old).await;
    let last = convo["messages"].as_array().unwrap().last().cloned();
    assert_eq!(
        last.as_ref().and_then(|m| m["content"].as_str()),
        Some("thanks"),
        "{convo}"
    );

    // The young claim is left to its task.
    assert_eq!(stored_state(&app, &young).await, "awaiting_confirmation");
    let (status, convo) = alice
        .call(
            Method::GET,
            &format!("/v1/assistant/conversations/{young}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{convo}");
    assert_eq!(notes_and_answers(&convo), (vec![], vec![]), "{convo}");
    assert_eq!(
        hook_answers(&app, &hooks[1].0, &hooks[1].1).await,
        StatusCode::ACCEPTED
    );
}

/// 6i: a confirmation's task that outlives its claim's bound (its action slow to answer) and finds
/// its conversation handed back by the sweep adds nothing to it: no second answer to the call, no
/// turn after it. The values its call issued are still answered, once, to its request. That holds
/// once the conversation waits for a new confirmation, too. Here the person asks again after the
/// sweep and the next turn asks for a new rotate before the old task's rotate returns: the old task
/// neither answers its call again nor hands the conversation to a turn, so the new rotate still
/// waits, with nothing sent for it.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario, from the held action to the conversation it leaves, reads better whole"
)]
async fn a_task_that_outlives_its_claim_adds_nothing_once_swept() {
    assert!(
        super::logs::install(),
        "another subscriber was installed first: the log check would see nothing"
    );
    super::logs::watch("odh_");
    let Some(app) = app().await else { return };
    let (mut alice, hooks) = project_hooks(&app, "ai-outlived", 1).await;
    let (hook_id, token) = hooks[0].clone();
    let sweep = app
        .jobs
        .handler("assistant.sweep")
        .expect("the assistant's sweep is registered");
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#),
    )
    .await;
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);

    // The rotate waits for a lock the test holds: meanwhile its claim grows old and is swept.
    assert!(id.chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
    assert!(
        hook_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "{hook_id}"
    );
    let trigger = format!("e2e_outlived_{}", id.to_lowercase());
    let triggers = TRIGGERS.lock().await;
    sqlx::query(
        "CREATE OR REPLACE FUNCTION p_assistant.e2e_hold_the_rotate() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.id = TG_ARGV[1] THEN
             PERFORM pg_advisory_lock(4404, hashtext(TG_ARGV[0]));
             PERFORM pg_advisory_unlock(4404, hashtext(TG_ARGV[0]));
           END IF;
           RETURN NEW;
         END $$",
    )
    .execute(app.inspect())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER {trigger} BEFORE UPDATE ON p_deployments.hooks FOR EACH ROW
         EXECUTE FUNCTION p_assistant.e2e_hold_the_rotate('{id}', '{hook_id}')"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    let mut holder = app.inspect().acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(4404, hashtext($1))")
        .bind(&id)
        .execute(&mut *holder)
        .await
        .unwrap();
    let mut twin = alice.twin();
    let swept = async {
        for _ in 0..super::looks(50) {
            // Its own wait: `pg_locks` shows every test's, and every database's.
            let waits: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks
                  WHERE locktype = 'advisory' AND NOT granted
                    AND classid = 4404 AND objid = hashtext($1)::oid AND objsubid = 2
                    AND database = (SELECT oid FROM pg_database
                                     WHERE datname = current_database())",
            )
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
            if waits > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        sqlx::query(
            "UPDATE p_assistant.conversations SET updated_at = now() - interval '1 hour'
              WHERE id = $1",
        )
        .bind(&id)
        .execute(app.inspect())
        .await
        .unwrap();
        let outcome = sweep.run(json!({})).await;
        let state = stored_state(&app, &id).await;
        // The person asks again, and the next turn asks for a new rotate, which waits.
        let (status, sent) = twin
            .call(
                Method::POST,
                &format!("/v1/assistant/conversations/{id}/messages"),
                Some(json!({
                    "content": format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#)
                })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
        let asked = settled(&app, &mut twin, &id).await;
        assert_eq!(asked["state"], "awaiting_confirmation", "{asked}");
        let again = super::waiting_message(&asked);
        sqlx::query("SELECT pg_advisory_unlock(4404, hashtext($1))")
            .bind(&id)
            .execute(&mut *holder)
            .await
            .unwrap();
        (outcome, state, again)
    };
    let ((status, cache, answer), (outcome, state, again)) =
        tokio::join!(confirmed(&mut alice, &id, &message, true), swept);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER {trigger} ON p_deployments.hooks"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    drop(triggers);
    assert!(
        matches!(outcome, ever_one_plugin_api::JobOutcome::Done),
        "{outcome:?}"
    );
    assert_eq!(state, "idle", "swept while its action ran");

    // The values the rotate issued are answered, once.
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(cache, "no-store", "{answer}");
    let shown = answer["shown_once"].as_array().cloned().unwrap_or_default();
    assert_eq!(shown.len(), 1, "{answer}");
    let fresh = shown[0]["values"]["/token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(fresh.starts_with("odh_") && fresh != token, "{answer}");
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        hook_answers(&app, &hook_id, &fresh).await,
        StatusCode::ACCEPTED
    );

    // The conversation holds the sweep's answer and note only, and no turn followed: the new rotate
    // still waits for the person.
    let convo = settled(&app, &mut alice, &id).await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    assert_ne!(again, message, "{convo}");
    assert_eq!(super::waiting_message(&convo), again, "{convo}");
    let (notes, answers) = notes_and_answers(&convo);
    assert_eq!(notes, [SWEPT], "{convo}");
    assert_eq!(answers, [NO_ANSWER_SHOWN], "{convo}");
    assert!(
        convo["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| !m["content"]
                .as_str()
                .unwrap_or_default()
                .starts_with("done:")),
        "no turn followed: {convo}"
    );
    assert_eq!(
        super::tables_holding(&app, &fresh).await,
        Vec::<String>::new()
    );
    assert_eq!(super::logs::seen("odh_"), 0, "no value is logged");
}

/// With the lease renewed every second and the sweep's bound at twelve seconds:
/// - A confirmation whose action runs past the bound renews its lease, so the sweep does not hand
///   it back (removing the renewal fails this).
/// - While it runs, its conversation offers nothing to confirm, and a message is refused for that
///   reason.
/// - No lease is written older than its write: its step that keeps the call's answer, held three
///   seconds, writes the time of its write, not of its transaction's start.
/// - Its follow-up step holds the conversation's row lock across renewals, and no renewal waits on
///   it. Its lease grows old meanwhile (a renewal skips the row a step holds); the sweep skips the
///   row rather than wait on it, and the worker goes on to its next job.
///
/// Let go, the confirmation answers its values and its turn follows.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_confirmation_renews_its_lease_and_never_waits_on_its_own_step() {
    // The least bound one-second renewals allow (two periods and ten seconds), holds of three
    // seconds, and a lease that may be a second and a half old when it is written.
    let short = LeaseTimes {
        bound: 12,
        hold: 3.0,
        stale: 1.5,
    };
    let long = LeaseTimes {
        bound: 60,
        hold: 45.0,
        stale: 30.0,
    };
    super::with_a_longer_time(short, long, a_confirmation_with_a_lease_of).await;
}

/// The times of the test above, in seconds.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[derive(Clone, Copy)]
struct LeaseTimes {
    /// The sweep's bound.
    bound: u32,
    /// How long a step is held across renewals.
    hold: f64,
    /// How old a lease may be when it is written.
    stale: f64,
}

/// The test above, with `times`.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[allow(
    clippy::too_many_lines,
    reason = "one confirmation, from its claim to its turn, held at each step, reads better whole"
)]
async fn a_confirmation_with_a_lease_of(times: LeaseTimes) {
    let LeaseTimes {
        bound,
        hold: held,
        stale: oldest,
    } = times;
    // The sweep reads every conversation of the database: with a bound of seconds, no other
    // test's app runs meanwhile.
    let Some(app) = super::app_alone(
        "http://localhost:8970",
        json!({ "assistant": { "gateway": "fake", "lease_every_secs": 1, "swept_after_secs": bound } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, hooks) = project_hooks(&app, "ai-renewed", 1).await;
    let (hook_id, token) = hooks[0].clone();
    let sweep = app
        .jobs
        .handler("assistant.sweep")
        .expect("the assistant's sweep is registered");
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#),
    )
    .await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);
    assert!(id.chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
    assert!(
        hook_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "{hook_id}"
    );

    // Three holds: the rotate; keeping its answer; the follow-up step, which renewed the lease
    // first and so holds the conversation's row lock while it waits.
    let (rotate, answer, step) = (hold_key(), hold_key(), hold_key());
    let turns = TRIGGERS.lock().await;
    let triggers = [
        holding(
            &app,
            "p_deployments.hooks",
            "UPDATE",
            &format!("NEW.id = '{hook_id}'"),
            rotate,
        )
        .await,
        holding(
            &app,
            "p_assistant.messages",
            "INSERT",
            &format!("NEW.conversation_id = '{id}' AND NEW.role = 'tool'"),
            answer,
        )
        .await,
        holding(
            &app,
            "p_assistant.conversations",
            "UPDATE",
            &format!("NEW.id = '{id}' AND NEW.state = 'thinking'"),
            step,
        )
        .await,
    ];
    // The leases' witness: each lease written to the conversation older than `stale` at its write is
    // noted. A check of the lease the step left would not do: a renewal coming after
    // the step's commit writes over it.
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let stale = format!("p_assistant.e2e_stale_{tag}");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {stale} (lease timestamptz, written timestamptz);
         CREATE FUNCTION {stale}_noted() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.updated_at IS DISTINCT FROM OLD.updated_at
              AND NEW.updated_at < clock_timestamp() - interval '{oldest} seconds' THEN
             INSERT INTO {stale} VALUES (NEW.updated_at, clock_timestamp());
           END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER e2e_check_{tag} BEFORE UPDATE ON p_assistant.conversations
           FOR EACH ROW WHEN (NEW.id = '{id}') EXECUTE FUNCTION {stale}_noted();"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    // The test's own connections: one holds, one watches (neither takes from the app's pool).
    let (mut holder, mut watcher) = (own_connection(&app).await, own_connection(&app).await);
    for key in [rotate, answer, step] {
        hold(&mut holder, key).await;
    }
    let mut twin = alice.twin();
    let driver = async {
        held_on(&mut watcher, rotate).await;
        // Nothing to confirm, and a message is refused for what is under way.
        let (status, convo) = twin
            .call(
                Method::GET,
                &format!("/v1/assistant/conversations/{id}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{convo}");
        assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
        assert_eq!(convo["shows_once"], false, "{convo}");
        assert!(
            convo["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["status"] != "awaiting_confirmation"),
            "{convo}"
        );
        let (status, refused) = twin
            .call(
                Method::POST,
                &format!("/v1/assistant/conversations/{id}/messages"),
                Some(json!({ "content": "hello" })),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(
            refused["detail"], "the confirmed action is still being carried out",
            "{refused}"
        );

        // For 1.5 bounds the sweep leaves it, its lease renewed. A sweep that takes it answers its
        // call and blocks on this test's hold of the answers: `Elapsed`, just below.
        let until = tokio::time::Instant::now() + Duration::from_secs(u64::from(bound) * 3 / 2);
        while tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let outcome = tokio::time::timeout(super::GIVE_UP, sweep.run(json!({}))).await;
            assert!(
                matches!(outcome, Ok(ever_one_plugin_api::JobOutcome::Done)),
                "{outcome:?}"
            );
            assert_eq!(
                state_of(&mut watcher, &id).await,
                "awaiting_confirmation",
                "swept while it ran"
            );
        }

        // Keeping the call's answer waits a while, past renewals; the lease it writes is as
        // late as its write, not as old as its transaction.
        let_go(&mut holder, rotate).await;
        held_on(&mut watcher, answer).await;
        tokio::time::sleep(Duration::from_secs_f64(held)).await;
        let_go(&mut holder, answer).await;
        let stepping = held_on(&mut watcher, step).await;
        let noted: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT lease::text, written::text FROM {stale}"
        )))
        .fetch_all(&mut watcher)
        .await
        .unwrap();
        assert_eq!(
            noted,
            Vec::new(),
            "a lease was written older than its write (the lease, then when it was written)"
        );

        // The follow-up step holds the row lock across renewals; none waits on it.
        tokio::time::sleep(Duration::from_secs_f64(held)).await;
        assert_eq!(
            waiting_on(&mut watcher, stepping).await,
            0,
            "a renewal waits on its own confirmation's step"
        );
        // Its lease grows old; the sweep skips the row rather than wait, and the worker goes on.
        let grown_old = async {
            loop {
                let old: bool = sqlx::query_scalar(
                    "SELECT updated_at < now() - make_interval(secs => $2)
                       FROM p_assistant.conversations WHERE id = $1",
                )
                .bind(&id)
                .bind(f64::from(bound))
                .fetch_one(&mut watcher)
                .await
                .unwrap();
                if old {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::time::timeout(super::GIVE_UP, grown_old)
            .await
            .expect("the lease never grew old");
        let job = ever_one_db::enqueue_job(
            &mut watcher,
            &ever_one_core::JobSpec::now("assistant.sweep", json!({})),
        )
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(super::GIVE_UP, app.drain_jobs())
                .await
                .is_ok(),
            "the worker stopped behind the sweep"
        );
        let completed: bool =
            sqlx::query_scalar("SELECT completed_at IS NOT NULL FROM one_job WHERE id = $1")
                .bind(job)
                .fetch_one(&mut watcher)
                .await
                .unwrap();
        assert!(completed, "the sweep's job is done");
        assert_eq!(state_of(&mut watcher, &id).await, "awaiting_confirmation");
        assert_eq!(waiting_on(&mut watcher, stepping).await, 0);
        let_go(&mut holder, step).await;
    };
    let ((status, cache, answered), ()) = tokio::time::timeout(super::GIVE_UP * 4, async {
        tokio::join!(confirmed(&mut alice, &id, &message, true), driver)
    })
    .await
    .expect("the confirmation never answered");
    drop((holder, watcher));
    for trigger in &triggers {
        dropped(&app, trigger).await;
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER e2e_check_{tag} ON p_assistant.conversations;
         DROP FUNCTION {stale}_noted();
         DROP TABLE {stale};"
    )))
    .execute(app.inspect())
    .await
    .unwrap();
    drop(turns);

    // Its values, once; the rotate ran once.
    assert_eq!(status, StatusCode::ACCEPTED, "{answered}");
    assert_eq!(cache, "no-store", "{answered}");
    let fresh = answered["shown_once"][0]["values"]["/token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(fresh.starts_with("odh_") && fresh != token, "{answered}");
    assert_eq!(
        hook_answers(&app, &hook_id, &token).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        hook_answers(&app, &hook_id, &fresh).await,
        StatusCode::ACCEPTED
    );
    // Its answer kept once, nothing said of a sweep, and its turn followed.
    let convo = settled(&app, &mut alice, &id).await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let (notes, answers) = notes_and_answers(&convo);
    assert_eq!(notes, Vec::<String>::new(), "{convo}");
    assert_eq!(answers.len(), 1, "{convo}");
    assert!(
        convo["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"]
                .as_str()
                .is_some_and(|c| c.starts_with("done:"))),
        "its turn followed: {convo}"
    );
}

/// A confirmation whose action does not return is renewed until its ceiling only (`max_run_secs`:
/// three seconds here, with renewals every second and the bound at twelve). Then its lease ages,
/// and the sweep hands its conversation back while the action still runs. The action, let go, adds
/// nothing: one answer (the sweep's), its note, no turn after it. Its values are still answered,
/// once, to its request.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confirmation_past_its_ceiling_is_handed_back_while_it_runs() {
    /// The sweep's bound, in seconds.
    const BOUND: u32 = 12;
    // The sweep reads every conversation of the database: with a bound of seconds, no other
    // test's app runs meanwhile.
    let Some(app) = super::app_alone(
        "http://localhost:8970",
        json!({ "assistant": { "gateway": "fake", "lease_every_secs": 1,
                               "swept_after_secs": BOUND, "max_run_secs": 3 } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, hooks) = project_hooks(&app, "ai-ceiling", 1).await;
    let (hook_id, token) = hooks[0].clone();
    let sweep = app
        .jobs
        .handler("assistant.sweep")
        .expect("the assistant's sweep is registered");
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#),
    )
    .await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    let message = super::waiting_message(&convo);
    assert!(
        hook_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "{hook_id}"
    );

    // The rotate waits for a lock the test holds.
    let rotate = hold_key();
    let triggers = TRIGGERS.lock().await;
    let trigger = holding(
        &app,
        "p_deployments.hooks",
        "UPDATE",
        &format!("NEW.id = '{hook_id}'"),
        rotate,
    )
    .await;
    let (mut holder, mut watcher) = (own_connection(&app).await, own_connection(&app).await);
    hold(&mut holder, rotate).await;
    let driver = async {
        held_on(&mut watcher, rotate).await;
        // Renewed for three seconds, then no more: the lease grows older than the bound.
        let grown_old = async {
            loop {
                let old: bool = sqlx::query_scalar(
                    "SELECT updated_at < now() - make_interval(secs => $2)
                       FROM p_assistant.conversations WHERE id = $1",
                )
                .bind(&id)
                .bind(f64::from(BOUND))
                .fetch_one(&mut watcher)
                .await
                .unwrap();
                if old {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(u64::from(BOUND) * 4), grown_old)
            .await
            .expect("the lease never grew old: it was renewed past its ceiling");
        let outcome = sweep.run(json!({})).await;
        assert!(
            matches!(outcome, ever_one_plugin_api::JobOutcome::Done),
            "{outcome:?}"
        );
        assert_eq!(
            state_of(&mut watcher, &id).await,
            "idle",
            "handed back while its action ran"
        );
        let_go(&mut holder, rotate).await;
    };
    let ((status, cache, answered), ()) = tokio::time::timeout(Duration::from_secs(600), async {
        tokio::join!(confirmed(&mut alice, &id, &message, true), driver)
    })
    .await
    .expect("the confirmation never answered");
    drop((holder, watcher));
    dropped(&app, &trigger).await;
    drop(triggers);

    // Its values, once; the rotate ran once.
    assert_eq!(status, StatusCode::ACCEPTED, "{answered}");
    assert_eq!(cache, "no-store", "{answered}");
    let shown = answered["shown_once"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(shown.len(), 1, "{answered}");
    let fresh = shown[0]["values"]["/token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(fresh.starts_with("odh_") && fresh != token, "{answered}");
    assert_eq!(
        hook_answers(&app, &hook_id, &fresh).await,
        StatusCode::ACCEPTED
    );
    // The sweep's answer and note only, and no turn followed.
    let convo = settled(&app, &mut alice, &id).await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let (notes, answers) = notes_and_answers(&convo);
    assert_eq!(notes, [SWEPT], "{convo}");
    assert_eq!(answers, [NO_ANSWER_SHOWN], "{convo}");
    assert!(
        convo["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| !m["content"]
                .as_str()
                .unwrap_or_default()
                .starts_with("done:")),
        "no turn followed: {convo}"
    );
}

/// A message an older turn left waiting (an orphan: its turn failed between keeping it and setting
/// the conversation waiting) does not stop the hand-back of a later confirmation that failed. The
/// conversation is handed back, and the orphan's stale call is not offered again: a confirmation of
/// it is refused and runs nothing. Nor is it offered while the later confirmation runs (its rotate
/// held): the conversation shows nothing to confirm, and a confirmation of the orphan is refused.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_back_is_not_stopped_by_an_older_orphaned_confirmation() {
    let Some(app) = app().await else { return };
    let (mut alice, hooks) = project_hooks(&app, "ai-orphan", 1).await;
    let (hook_id, token) = hooks[0].clone();
    let convo = super::ask(&app, &mut alice, "hello").await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    // The orphan: a rotate an older turn left waiting.
    let orphan = format!("e2e_orphan_{}", id.to_lowercase());
    sqlx::query(
        "INSERT INTO p_assistant.messages
             (id, conversation_id, role, content, tool_calls, status)
         VALUES ($1, $2, 'assistant', '', $3, 'awaiting_confirmation')",
    )
    .bind(&orphan)
    .bind(&id)
    .bind(
        json!([{ "id": "call_e2e_orphan", "name": "deployments.hooks_rotate",
                   "arguments": { "hook": hook_id } }]),
    )
    .execute(app.inspect())
    .await
    .unwrap();
    // The next turn asks for the rotate, and keeping its answer fails.
    let (status, sent) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/messages"),
            Some(json!({
                "content": format!(r#"call deployments.hooks_rotate {{"hook":"{hook_id}"}}"#)
            })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let convo = settled(&app, &mut alice, &id).await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let message = super::waiting_message(&convo);
    assert_ne!(message, orphan, "{convo}");
    let triggers = TRIGGERS.lock().await;
    let unkept = refusing(
        &app,
        &id,
        "p_assistant.messages",
        "INSERT",
        "NEW.role = 'tool' AND NEW.conversation_id = TG_ARGV[0]
         AND strpos(NEW.content, TG_ARGV[1]) > 0",
        &hook_id,
    )
    .await;
    // While the rotate runs (held), the orphan is not offered.
    assert!(
        hook_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "{hook_id}"
    );
    let key = hold_key();
    let rotating = holding(
        &app,
        "p_deployments.hooks",
        "UPDATE",
        &format!("NEW.id = '{hook_id}'"),
        key,
    )
    .await;
    let (mut holder, mut watcher) = (own_connection(&app).await, own_connection(&app).await);
    hold(&mut holder, key).await;
    let mut twin = alice.twin();
    let meanwhile = async {
        held_on(&mut watcher, key).await;
        let (status, convo) = twin
            .call(
                Method::GET,
                &format!("/v1/assistant/conversations/{id}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{convo}");
        assert_eq!(
            convo["shows_once"], false,
            "the orphan's rotate is offered: {convo}"
        );
        let (status, _, refused) = confirmed(&mut twin, &id, &orphan, true).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        let_go(&mut holder, key).await;
    };
    let ((status, _, answer), ()) =
        tokio::join!(confirmed(&mut alice, &id, &message, true), meanwhile);
    dropped(&app, &rotating).await;
    dropped(&app, &unkept).await;
    drop(triggers);
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    let fresh = answer["shown_once"][0]["values"]["/token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(fresh.starts_with("odh_") && fresh != token, "{answer}");

    // Handed back, whatever the orphan.
    let convo = settled(&app, &mut alice, &id).await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let (notes, answers) = notes_and_answers(&convo);
    assert_eq!(
        notes,
        ["Something went wrong after the confirmation: postgres is unavailable"],
        "{convo}"
    );
    assert_eq!(answers, [RAN_NOT_KEPT_SHOWN], "{convo}");
    // The orphan's call is not offered again: confirming it is refused, and runs nothing.
    let (status, _, again) = confirmed(&mut alice, &id, &orphan, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert!(!again.to_string().contains("odh"), "{again}");
    assert_eq!(
        hook_answers(&app, &hook_id, &fresh).await,
        StatusCode::ACCEPTED,
        "rotated once: the value answered still deploys"
    );
}

/// A turn whose billing check fails keeps what the API answers with, never the database's own
/// words, and the model is sent none of them. The check writes the team's billing row (`INSERT … ON
/// CONFLICT DO NOTHING`) at every turn, so a trigger refusing that row for the team fails it.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_billing_check_that_fails_is_kept_in_the_words_the_api_answers_with() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = project_hooks(&app, "ai-billing-words", 1).await;
    let convo = super::ask(&app, &mut alice, "hello").await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let id = convo["id"].as_str().unwrap().to_owned();
    let workspace: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_assistant.conversations WHERE id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let database = "e2e: the database's own words";
    let before = ever_one_plugin_model_fake::requests_holding(database);
    let triggers = TRIGGERS.lock().await;
    let trigger = refusing(
        &app,
        &id,
        "p_billing.accounts",
        "INSERT",
        "NEW.workspace_id = TG_ARGV[1]",
        &workspace,
    )
    .await;
    let (status, sent) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/messages"),
            Some(json!({ "content": "and now?" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let convo = settled(&app, &mut alice, &id).await;
    dropped(&app, &trigger).await;
    drop(triggers);
    let last = convo["messages"].as_array().unwrap().last().cloned();
    assert_eq!(
        last.as_ref().and_then(|m| m["content"].as_str()),
        Some("I can't continue: postgres is unavailable"),
        "{convo}"
    );
    assert!(!convo.to_string().contains(database), "{convo}");

    // The next turn runs, and sends the model none of the database's words.
    let (status, sent) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/messages"),
            Some(json!({ "content": "thanks" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let convo = settled(&app, &mut alice, &id).await;
    let last = convo["messages"].as_array().unwrap().last().cloned();
    assert_eq!(
        last.as_ref().and_then(|m| m["content"].as_str()),
        Some("thanks"),
        "{convo}"
    );
    assert_eq!(
        ever_one_plugin_model_fake::requests_holding(database),
        before,
        "{convo}"
    );
}
