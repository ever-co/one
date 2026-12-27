//! Builds end to end (spec 032 / H11) on the assembled app, real Postgres, the fake Git host, the
//! fake registry and the fake builder: a build is placed on a builder, made and recorded with its
//! digests; a workspace without builders gets a `no-builder` failure and one builder fixes it
//! (A-H11-4); a cancel stops only that build and frees its slot.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use ever_one_plugin_builder_fake::{default_builder, shared};
use serde_json::{Value, json};

use super::{App, Client, app_with, unique};

const URL: &str = "http://localhost:8970";

pub(super) async fn app() -> Option<App> {
    app_with(
        URL,
        json!({ "registry-fake": { "enabled": true }, "builder-fake": { "enabled": true } }),
    )
    .await
}

pub(super) fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned()
}

/// A team owner with an app project, a fake Git connection and a default push registry:
/// `(client, workspace, project slug, connection)`.
pub(super) async fn setup(app: &App, tag: &str) -> (Client, WorkspaceId, String, String) {
    let mut alice = app.sign_in(&unique("builds")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Builds {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let ws: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("bld-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let (status, reg) = alice
        .call(
            Method::POST,
            "/v1/registry/registries",
            Some(
                json!({ "name": "Main", "provider": "fake", "flavour": "generic",
                         "endpoint": "registry.builds.test", "namespace": "acme",
                         "default_push": true }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{reg}");
    (alice, ws, slug, con["id"].as_str().unwrap().to_owned())
}

/// An app resource building from a fresh fake repository, bound (its source consumer ran); its id.
pub(super) async fn resource(
    app: &App,
    alice: &mut Client,
    slug: &str,
    con: &str,
    name: &str,
    build: Value,
) -> String {
    let repo = format!("{name}-{}", tag());
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with(
            "fake-org",
            &repo,
            &[
                ("Dockerfile", "FROM scratch\nCOPY . /app\n"),
                ("index.html", "hi"),
            ],
        )
        .expect("a fresh repository");
    let (status, res) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": name,
                "spec": {
                    "source": { "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                                "ref": { "branch": "main" } },
                    "build": build,
                },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    // The sources plugin binds the repository when it consumes the resource's event.
    app.drain_consumers().await;
    res["id"].as_str().unwrap().to_owned()
}

pub(super) async fn start(alice: &mut Client, resource: &str) -> (String, String) {
    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/builds",
            Some(json!({ "resource": resource })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    (
        started["id"].as_str().unwrap().to_owned(),
        started["program"].as_str().unwrap().to_owned(),
    )
}

pub(super) async fn build(alice: &mut Client, id: &str) -> Value {
    let (status, body) = alice
        .call(Method::GET, &format!("/v1/builds/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Drives the build's program until `done` says so (or 40 s pass): the build.
pub(super) async fn drive_until(
    app: &App,
    alice: &mut Client,
    id: &str,
    program: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    for _ in 0..super::looks(250) {
        app.drive_program(program).await;
        let b = build(alice, id).await;
        if done(&b) {
            return b;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the build never got there: {}", build(alice, id).await);
}

pub(super) fn ended(b: &Value) -> bool {
    matches!(
        b["status"].as_str(),
        Some("succeeded" | "failed" | "canceled" | "skipped")
    )
}

pub(super) async fn slots_of(app: &App, id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM p_builds.slots WHERE build_id = $1")
        .bind(id)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_runs_on_a_builder_and_records_its_digests() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let web = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "web",
        json!({ "platforms": ["linux/amd64"] }),
    )
    .await;
    let (id, program) = start(&mut alice, &web).await;
    assert!(id.starts_with("bld_"), "{id}");
    let done = drive_until(&app, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["executor"], "fake", "{done}");
    assert_eq!(done["builder"], "fake-builder", "{done}");
    let image = done["images"][""].as_str().unwrap();
    let repo = format!("acme/{}/web", ws.to_string().to_lowercase());
    assert!(
        image.starts_with(&format!("registry.builds.test/{repo}@sha256:")),
        "{image}"
    );
    // What reached the builder: the leased checkout, the build block, a push grant on the
    // resource's repository only.
    let job = shared().job(&id).expect("the builder got the job");
    assert_eq!(job.outputs[0].repository, repo);
    assert!(job.outputs[0].tags.iter().all(|t| t != "latest"));
    assert!(
        job.outputs[0]
            .grant
            .allows(&repo, ever_one_image_registry_api::ScopeAction::Push)
    );
    assert!(!job.outputs[0].grant.allows(
        "acme/other/web",
        ever_one_image_registry_api::ScopeAction::Push
    ));
    assert_eq!(job.dockerfile.as_deref(), Some("Dockerfile"));
    // The slot is free again; the builder is remembered for the resource's next build.
    assert_eq!(slots_of(&app, &id).await, 0);
    let warm: Option<String> =
        sqlx::query_scalar("SELECT target_id FROM p_builds.affinity WHERE resource_id = $1")
            .bind(&web)
            .fetch_optional(app.inspect())
            .await
            .unwrap();
    assert_eq!(warm.as_deref(), Some("fake-builder"));
    // Events of the workspace's topic, in order, without anything secret.
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM one_outbox WHERE topic = $1 AND data->>'id' = $2 ORDER BY seq",
    )
    .bind(format!("builds:{ws}"))
    .bind(&id)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(events, ["build.queued", "build.started", "build.succeeded"]);
    // The list shows it; another workspace sees nothing of it.
    let (_, listed) = alice
        .call(Method::GET, &format!("/v1/builds?resource={web}"), None)
        .await;
    assert_eq!(listed["builds"][0]["id"], id.as_str(), "{listed}");
    let (mut mallory, _, _, _) = setup(&app, &tag()).await;
    let (status, _) = mallory
        .call(Method::GET, &format!("/v1/builds/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = mallory
        .call(Method::POST, &format!("/v1/builds/{id}/cancel"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The workspace's usage events: `(id, meter, quantity, source, detail)`, by id.
async fn usage(app: &App, ws: WorkspaceId) -> Vec<(String, String, i64, String, Option<String>)> {
    sqlx::query_as(
        "SELECT id, meter, quantity, source, detail FROM p_billing.usage WHERE workspace_id = $1 ORDER BY id",
    )
    .bind(ws.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

/// A-H11-14: a build on an Ever-managed builder records its machine time once, as
/// `RunnerSeconds`; a build on the workspace's own builder records none (its node is metered).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_on_a_ever_managed_builder_is_metered_once_and_a_byo_one_never() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    shared().set_builders(
        ws,
        vec![ever_one_build_api::BuilderInfo {
            id: format!("managed-{}", tag()),
            tier: ever_one_build_api::BuilderTier::Managed,
            ..default_builder()
        }],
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
    let (managed, program) = start(&mut alice, &web).await;
    let done = drive_until(&app, &mut alice, &managed, &program, ended).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let rows = usage(&app, ws).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (id, meter, quantity, source, detail) = &rows[0];
    assert_eq!(id, &format!("build:{managed}"));
    assert_eq!(meter, "runner_seconds");
    assert!(*quantity >= 1);
    assert_eq!(source, "builds");
    assert_eq!(detail.as_deref(), Some("builder:4cpu-8gib"));

    // The workspace's own builder (another resource, so it builds rather than reuses): nothing
    // more.
    shared().set_builders(ws, vec![default_builder()]);
    let api = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "api",
        json!({ "platforms": ["linux/amd64"] }),
    )
    .await;
    let (byo, program) = start(&mut alice, &api).await;
    let done = drive_until(&app, &mut alice, &byo, &program, ended).await;
    assert_ne!(done["status"], "running", "{done}");
    assert_eq!(
        usage(&app, ws).await.len(),
        1,
        "a BYO build records no machine time"
    );
}

/// Decision 35: `builds.cache_prune` (the workspace's cache, or one of its resources') and
/// `registry.tags` on their routes, each refusing what is not the workspace's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cache_prune_and_tags_routes_answer_for_the_workspace_only() {
    let Some(app) = app().await else { return };
    let (mut alice, _, slug, con) = setup(&app, &tag()).await;
    let web = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "web",
        json!({ "platforms": ["linux/amd64"] }),
    )
    .await;
    for body in [json!({}), json!({ "resource": web })] {
        let (status, pruned) = alice
            .call(Method::POST, "/v1/builds/cache/prune", Some(body))
            .await;
        assert_eq!(status, StatusCode::OK, "{pruned}");
        assert_eq!(pruned["freed_bytes"], 0, "{pruned}");
        assert_eq!(pruned["unreached"], json!([]), "{pruned}");
    }
    let (mut mallory, _, _, _) = setup(&app, &tag()).await;
    let (status, _) = mallory
        .call(
            Method::POST,
            "/v1/builds/cache/prune",
            Some(json!({ "resource": web })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another workspace's resource"
    );

    let (_, listed) = alice
        .call(Method::GET, "/v1/registry/registries", None)
        .await;
    let registry = listed["registries"]
        .as_array()
        .and_then(|r| r.iter().find(|r| r["flavour"] != "builtin"))
        .and_then(|r| r["id"].as_str())
        .expect("the workspace's push registry")
        .to_owned();
    let path =
        format!("/v1/registry/registries/{registry}/tags?repository=acme/never-pushed&limit=5");
    let (status, answer) = alice.call(Method::GET, &path, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the provider's answer: {answer}"
    );
    let (status, _) = mallory.call(Method::GET, &path, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another workspace's registry"
    );
    let (status, _) = alice
        .call(
            Method::GET,
            &format!("/v1/registry/registries/{registry}/tags?repository=acme/x&limit=many"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A-H11-4's control pair: no builder → a clear `no-builder` failure; one builder → it builds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_without_builders_is_told_so_and_one_builder_fixes_it() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let api = resource(&app, &mut alice, &slug, &con, "api", json!({})).await;
    shared().set_builders(ws, Vec::new());
    let (id, program) = start(&mut alice, &api).await;
    let failed = drive_until(&app, &mut alice, &id, &program, ended).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let why = failed["error"].as_str().unwrap();
    assert!(
        why.starts_with("no-builder:") && why.contains("ever.role=builder"),
        "{why}"
    );
    assert!(shared().job(&id).is_none(), "nothing was built");
    // Control: one builder node.
    shared().set_builders(ws, vec![default_builder()]);
    let (id, program) = start(&mut alice, &api).await;
    let built = drive_until(&app, &mut alice, &id, &program, ended).await;
    assert_eq!(built["status"], "succeeded", "{built}");
}

/// A cancel stops only the build asked about and frees its slot (A-H11-9's first half).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_stops_only_that_build_and_frees_its_slot() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let slow = json!({ "build_args": { "EVER_FAKE_BUILD_MS": "60000" } });
    let one = resource(&app, &mut alice, &slug, &con, "one", slow.clone()).await;
    let two = resource(&app, &mut alice, &slug, &con, "two", slow).await;
    let (a, pa) = start(&mut alice, &one).await;
    let (b, pb) = start(&mut alice, &two).await;
    let running = |v: &Value| v["status"] == "running";
    drive_until(&app, &mut alice, &a, &pa, running).await;
    drive_until(&app, &mut alice, &b, &pb, running).await;
    let (status, asked) = alice
        .call(Method::POST, &format!("/v1/builds/{a}/cancel"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let canceled = drive_until(&app, &mut alice, &a, &pa, ended).await;
    assert_eq!(canceled["status"], "canceled", "{canceled}");
    assert_eq!(
        slots_of(&app, &a).await,
        0,
        "the canceled build's slot is free"
    );
    app.drive_program(&pb).await;
    let other = build(&mut alice, &b).await;
    assert_eq!(
        other["status"], "running",
        "the other build goes on: {other}"
    );
    assert_eq!(slots_of(&app, &b).await, 1);
    // Clean up the slow one.
    let _ = alice
        .call(Method::POST, &format!("/v1/builds/{b}/cancel"), None)
        .await;
    drive_until(&app, &mut alice, &b, &pb, ended).await;
}
