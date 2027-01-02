//! The App document of each push end to end (spec 089 / H68): a push with errors starts no
//! release and leaves the running one, its commit gets a red status and the workspace a notice,
//! and the next good push releases (A-H68-5); a deploy that names such a commit is refused; the
//! document in force is that of the commit the running release was built from, whatever order
//! the releases come in (decision 6); a version 1 document releases as before and a newer one
//! waits for a person, who cannot take the app back with it (A-H68-4); a document imports as its
//! app and the resources of its needs (A-H68-6 in part); switched off, the plugin answers
//! `feature_off`, runs nothing and holds what is in force (A-H68-32). On the assembled app, real
//! Postgres, the fake host, the fake target and the fake builder.

use axum::http::{Method, StatusCode};
use ever_one_core::{Event, WorkspaceId};
use ever_one_deploy_api::pipeline::{PushGates, PushQuery, PushVerdict};
use ever_one_vcs_api::{CommitState, CommitStatus, RepoRef};
use serde_json::{Value, json};

use super::pipeline::{
    connect_fake, deployments_of, owner_project_target, placed, push, settle, tag,
};
use super::{App, Client, app, app_with, unique};

const DOCUMENT: &str = ".works/works.yml";
const GOOD: &str = "kind: app\nname: shop\nspec:\n  appSpecVersion: 2\n";
const FIXED: &str = "# fixed\nkind: app\nname: shop\nspec:\n  appSpecVersion: 2\n";
const BROKEN: &str = "kind: app\nname: shop\nspec: [\n";
const V1: &str = "kind: app\nname: notes\nspec:\n  appSpecVersion: 1\n";
const V3: &str = "kind: app\nname: notes\nspec:\n  appSpecVersion: 3\n  x-later: 1\n";
/// A-H68-6's fixture: a web process, a worker process, a private helper and PostgreSQL.
const SHOP_DOCUMENT: &str =
    include_str!("../../../plugins/app-document/fixtures/a-h68-6.works.yml");

/// The plugin's status on `sha` of `repo`, if it set one.
fn status(repo: &str, sha: &str) -> Option<CommitStatus> {
    let at = RepoRef {
        host: "fake".into(),
        owner: "fake-org".into(),
        repo: repo.to_owned(),
    };
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .statuses(&at, sha)
        .into_iter()
        .find(|s| s.context == "ever/app-document")
}

async fn pointer(app: &App, resource: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT release_id FROM p_deployments.release_pointers WHERE resource_id = $1",
    )
    .bind(resource)
    .fetch_optional(app.inspect())
    .await
    .unwrap()
}

async fn current_release(client: &mut Client, resource: &str) -> Value {
    let (status, now) = client
        .call(Method::GET, &format!("/v1/resources/{resource}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{now}");
    now["current_release_id"].clone()
}

async fn documents(client: &mut Client, resource: &str) -> Value {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/actions/app-document.read",
            Some(json!({ "input": { "resource": resource } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The first `kind` event of `commit` on `resource`, as it was delivered.
async fn first_event(app: &App, kind: &str, resource: &str, commit: &str) -> Event {
    let row: (String, i64, String, String, time::OffsetDateTime, Value) = sqlx::query_as(
        "SELECT id, seq, topic, event_type, created_at, data FROM one_outbox
          WHERE event_type = $1 AND data->>'resource_id' = $2 AND data->>'commit' = $3
          ORDER BY created_at, id LIMIT 1",
    )
    .bind(kind)
    .bind(resource)
    .bind(commit)
    .fetch_one(app.inspect())
    .await
    .expect("the event");
    Event::new(
        row.0.parse().expect("an event id"),
        u64::try_from(row.1).unwrap_or_default(),
        row.2,
        row.3,
        row.4,
        row.5,
    )
}

/// Hands `event` to the consumer `name` once, as its worker would.
async fn hand(app: &App, name: &str, event: &Event) {
    app.jobs
        .consumers
        .iter()
        .find(|c| c.name() == name)
        .expect("the consumer")
        .handle(event)
        .await
        .expect("the event is handled");
}

/// Drives the newest deployment of `resource` to its end; it must be of `commit` and ready. The
/// document in force then follows it.
async fn released(app: &App, client: &mut Client, resource: &str, commit: &str) {
    let rows = deployments_of(client, resource).await;
    let row = rows.first().expect("a deployment");
    assert_eq!(row["commit"], commit, "{row}");
    let id = row["id"].as_str().unwrap().to_owned();
    let row = settle(app, client, resource, &id).await;
    assert_eq!(row["status"], "ready", "{row}");
    app.drain_consumers().await;
}

/// Deploys `body` on `resource` by hand: the answer's status and body.
async fn deploy(client: &mut Client, resource: &str, body: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{resource}"),
            Some(body),
        )
        .await
}

/// A-H68-5: a push whose document has errors starts no release, the running release and its
/// pointer stay, the commit's status is red with the first issue and the workspace gets one
/// notice; the next good push releases.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_with_errors_changes_nothing_and_the_next_good_one_releases() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "doc").await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("doc-{}", tag());
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with("fake-org", &repo, &[(DOCUMENT, GOOD)])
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
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;

    // A good document: the push releases.
    let good = push(&mut alice, &repo, json!({ "a.txt": "a" }), "feat: a").await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    released(&app, &mut alice, &web, &good).await;
    let running = pointer(&app, &web).await.expect("a release pointer");
    assert_eq!(current_release(&mut alice, &web).await, running.as_str());
    assert_eq!(status(&repo, &good).unwrap().state, CommitState::Success);

    // Errors: no release starts, and what runs stays.
    let broken = push(&mut alice, &repo, json!({ DOCUMENT: BROKEN }), "break it").await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    assert_eq!(
        deployments_of(&mut alice, &web).await.len(),
        1,
        "no release starts"
    );
    assert_eq!(pointer(&app, &web).await.as_deref(), Some(running.as_str()));
    assert_eq!(current_release(&mut alice, &web).await, running.as_str());
    let red = status(&repo, &broken).expect("a status on the broken commit");
    assert_eq!(red.state, CommitState::Failure, "{red:?}");
    assert!(red.description.starts_with("yaml_syntax"), "{red:?}");
    let notices: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_outbox
          WHERE event_type = 'app_document.errors' AND data->>'resource_id' = $1",
    )
    .bind(&web)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(notices.len(), 1, "one notice: {notices:?}");
    assert_eq!(notices[0]["commit"], broken.as_str());
    assert_eq!(notices[0]["code"], "yaml_syntax");
    let shown = documents(&mut alice, &web).await;
    assert_eq!(shown["in_force"]["commit"], good.as_str(), "{shown}");
    assert!(
        shown["documents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["commit"] == broken.as_str() && d["state"] == "errors"),
        "{shown}"
    );

    // The next good push releases.
    let fixed = push(&mut alice, &repo, json!({ DOCUMENT: FIXED }), "fix it").await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    assert_eq!(deployments_of(&mut alice, &web).await.len(), 2);
    released(&app, &mut alice, &web, &fixed).await;
    let now = pointer(&app, &web).await.expect("a release pointer");
    assert_ne!(now, running, "a new release");
    assert_eq!(status(&repo, &fixed).unwrap().state, CommitState::Success);
    let shown = documents(&mut alice, &web).await;
    assert_eq!(shown["in_force"]["commit"], fixed.as_str(), "{shown}");

    // A deploy that names the broken commit asks the document too: refused with its first error.
    let (code, refused) = deploy(&mut alice, &web, json!({ "commit": broken })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused["detail"]
            .as_str()
            .is_some_and(|d| d.starts_with("yaml_syntax: ")),
        "{refused}"
    );
    assert_eq!(deployments_of(&mut alice, &web).await.len(), 2);
    assert!(
        shown["documents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["commit"] == good.as_str() && d["state"] == "superseded"),
        "{shown}"
    );
}

/// Decision 6: the document in force is that of the commit the running release was built from.
/// A rollback brings the older commit's document back; a commit without a document leaves none in
/// force; an older release's word handed again changes nothing, even one newer than every release
/// that put a document in force (the last release, without one, is followed too).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_document_in_force_is_that_of_the_commit_that_runs() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "doc-order").await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("doc-order-{}", tag());
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with("fake-org", &repo, &[(DOCUMENT, GOOD)])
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
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;

    let first = push(&mut alice, &repo, json!({ "a.txt": "a" }), "feat: a").await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    released(&app, &mut alice, &web, &first).await;
    let first_release = pointer(&app, &web).await.expect("a release pointer");
    let second = push(&mut alice, &repo, json!({ DOCUMENT: FIXED }), "feat: b").await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    released(&app, &mut alice, &web, &second).await;
    let shown = documents(&mut alice, &web).await;
    assert_eq!(shown["in_force"]["commit"], second.as_str(), "{shown}");

    // A rollback to the first release: the first commit runs, and its document is in force.
    let (code, started) = deploy(&mut alice, &web, json!({ "release": first_release })).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{started}");
    let id = started["deployment"]["id"].as_str().unwrap().to_owned();
    assert_eq!(settle(&app, &mut alice, &web, &id).await["status"], "ready");
    app.drain_consumers().await;
    assert_eq!(
        pointer(&app, &web).await.as_deref(),
        Some(first_release.as_str())
    );
    let shown = documents(&mut alice, &web).await;
    assert_eq!(shown["in_force"]["commit"], first.as_str(), "{shown}");
    assert!(
        shown["documents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["commit"] == second.as_str() && d["state"] == "superseded"),
        "{shown}"
    );

    // A commit without a document runs: nothing is in force.
    let plain = push(&mut alice, &repo, json!({ DOCUMENT: null }), "no document").await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    released(&app, &mut alice, &web, &plain).await;
    let shown = documents(&mut alice, &web).await;
    assert_eq!(shown["in_force"], Value::Null, "{shown}");

    // The first release's word once more (a replay): older than the last one, it moves nothing.
    let old = first_event(&app, "deployment.released", &web, &first).await;
    hand(&app, "app-document.on_release", &old).await;
    let shown = documents(&mut alice, &web).await;
    assert_eq!(shown["in_force"], Value::Null, "{shown}");

    // A word of the first commit's release that comes late: newer than every release that put a
    // document in force, older than the last one, which had none. It moves nothing either.
    let last = first_event(&app, "deployment.released", &web, &plain).await;
    let newest_with_document: i64 = sqlx::query_scalar(
        "SELECT max(seq) FROM one_outbox
          WHERE event_type = 'deployment.released' AND data->>'resource_id' = $1
            AND data->>'commit' IN ($2, $3)",
    )
    .bind(&web)
    .bind(&first)
    .bind(&second)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let mut late = old.clone();
    late.seq = last.seq - 1;
    assert!(
        i64::try_from(late.seq).unwrap() > newest_with_document,
        "no room in the topic between the releases: {} after {newest_with_document}",
        late.seq
    );
    hand(&app, "app-document.on_release", &late).await;
    let shown = documents(&mut alice, &web).await;
    assert_eq!(shown["in_force"], Value::Null, "{shown}");
}

/// A-H68-4 (with T7): a version 1 document is in force and its push releases as before, the
/// resource's spec unchanged, with `two_documents` naming it beside `ever-app.json`; a document
/// of version 3 does not come into force by itself and the app runs on; a person accepts it and
/// it is in force and released, once however often it is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_1_document_releases_as_before_and_a_newer_one_waits_for_a_person() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "doc-v").await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("doc-v-{}", tag());
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with(
            "fake-org",
            &repo,
            &[(DOCUMENT, V1), ("ever-app.json", "{}")],
        )
        .expect("a fresh repository");
    let source = json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                         "ref": { "branch": "main" } });
    let notes = placed(
        &mut alice,
        &slug,
        "notes",
        json!({ "source": source }),
        &target,
    )
    .await;
    let spec = notes["spec"].clone();
    let notes = notes["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;

    let v1 = push(&mut alice, &repo, json!({ "a.txt": "a" }), "feat: a").await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    released(&app, &mut alice, &notes, &v1).await;
    let (_, row) = alice
        .call(Method::GET, &format!("/v1/resources/{notes}"), None)
        .await;
    assert_eq!(row["spec"], spec, "the same resource as before");
    let shown = documents(&mut alice, &notes).await;
    let in_force = &shown["in_force"];
    assert_eq!(in_force["commit"], v1.as_str(), "{shown}");
    assert_eq!(in_force["spec_version"], 1, "{shown}");
    let two = in_force["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["code"] == "two_documents")
        .cloned()
        .expect("two_documents");
    assert_eq!(two["used"], DOCUMENT, "{two}");
    assert_eq!(two["beside"], json!(["ever-app.json"]), "{two}");
    let running = pointer(&app, &notes).await.expect("a release pointer");

    // Version 3: read, not in force, the app runs on.
    let v3 = push(
        &mut alice,
        &repo,
        json!({ DOCUMENT: V3 }),
        "a later version",
    )
    .await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    assert_eq!(deployments_of(&mut alice, &notes).await.len(), 1);
    assert_eq!(
        pointer(&app, &notes).await.as_deref(),
        Some(running.as_str())
    );
    let waiting = status(&repo, &v3).expect("a status on the newer commit");
    assert_eq!(waiting.state, CommitState::Pending, "{waiting:?}");
    let shown = documents(&mut alice, &notes).await;
    assert_eq!(shown["in_force"]["commit"], v1.as_str(), "{shown}");

    // A person accepts it: in force, and released.
    let (status_code, accepted) = alice
        .call(
            Method::POST,
            "/v1/actions/app-document.accept",
            Some(json!({ "input": { "resource": notes, "commit": v3 } })),
        )
        .await;
    assert_eq!(status_code, StatusCode::OK, "{accepted}");
    assert_eq!(accepted["state"], "accepted");
    released(&app, &mut alice, &notes, &v3).await;
    assert_ne!(
        pointer(&app, &notes).await.as_deref(),
        Some(running.as_str())
    );
    assert_eq!(status(&repo, &v3).unwrap().state, CommitState::Success);
    let shown = documents(&mut alice, &notes).await;
    assert_eq!(shown["in_force"]["commit"], v3.as_str(), "{shown}");
    let (status_code, again) = alice
        .call(
            Method::POST,
            "/v1/actions/app-document.accept",
            Some(json!({ "input": { "resource": notes, "commit": v3 } })),
        )
        .await;
    // Asked again (its release request failed, say): the same release, not a second one.
    assert_eq!(status_code, StatusCode::OK, "{again}");
    assert_eq!(again["deployment"], accepted["deployment"], "{again}");
    assert_eq!(deployments_of(&mut alice, &notes).await.len(), 2);
}

/// An accept never takes the app back: a document of a newer version that waits is refused with
/// 409 once a later push of its branch is in force, and what runs stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_document_is_not_accepted_over_a_later_push_in_force() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "doc-back").await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("doc-back-{}", tag());
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with("fake-org", &repo, &[(DOCUMENT, GOOD)])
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
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;

    let first = push(&mut alice, &repo, json!({ "a.txt": "a" }), "feat: a").await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    released(&app, &mut alice, &web, &first).await;
    let waiting = push(
        &mut alice,
        &repo,
        json!({ DOCUMENT: V3 }),
        "a later version",
    )
    .await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    // A deploy that names it waits for a person too: a conflict that says how to accept it.
    let (code, waits) = deploy(&mut alice, &web, json!({ "commit": waiting })).await;
    assert_eq!(code, StatusCode::CONFLICT, "{waits}");
    assert!(
        waits["detail"]
            .as_str()
            .is_some_and(|d| d.contains("app-document.accept")),
        "{waits}"
    );
    let later = push(
        &mut alice,
        &repo,
        json!({ DOCUMENT: FIXED }),
        "version 2 again",
    )
    .await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    released(&app, &mut alice, &web, &later).await;
    let running = pointer(&app, &web).await.expect("a release pointer");

    let (status_code, refused) = alice
        .call(
            Method::POST,
            "/v1/actions/app-document.accept",
            Some(json!({ "input": { "resource": web, "commit": waiting } })),
        )
        .await;
    assert_eq!(status_code, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused["detail"]
            .as_str()
            .is_some_and(|d| d.contains("a later push")),
        "{refused}"
    );
    assert_eq!(deployments_of(&mut alice, &web).await.len(), 2);
    assert_eq!(pointer(&app, &web).await.as_deref(), Some(running.as_str()));
    let shown = documents(&mut alice, &web).await;
    assert_eq!(shown["in_force"]["commit"], later.as_str(), "{shown}");
}

/// A-H68-6 in part (T8, T9; the deploy on `target-node` and on a cluster comes with a run of its
/// own): the fixture imports as the app and the database of its need, the app's address of it in
/// `DB_URL`; only the primary web process has a route, the worker and the helper have none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_document_imports_as_its_app_and_the_database_of_its_need() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, _target) = owner_project_target(&app, "works").await;
    let body = json!({ "project": slug, "manifest": SHOP_DOCUMENT, "plan": false });
    let (status, applied) = alice
        .call(Method::POST, "/v1/resources/import", Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["format"], "works-app", "{applied}");
    let made = applied["resources"].as_array().unwrap();
    let of = |kind: &str| {
        made.iter()
            .find(|r| r["kind"] == kind)
            .unwrap_or_else(|| panic!("a {kind}: {applied}"))
    };
    assert_eq!(of("database")["name"], "shop-db", "{applied}");
    let id = of("app")["id"].as_str().unwrap().to_owned();
    let (_, shop) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    let names: Vec<&str> = shop["spec"]["processes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(names, ["web", "worker", "search"], "{shop}");
    assert_eq!(
        shop["spec"]["routes"],
        json!([{ "name": "web", "process": "web", "port": "http" }]),
        "{shop}"
    );
    assert_eq!(
        shop["spec"]["refs"],
        json!({ "DB_URL": "shop-db.url" }),
        "{shop}"
    );
    assert_eq!(shop["spec"]["document"]["form"], "container", "{shop}");
}

/// An accept never takes the app back, even for a commit never pushed (only a deploy named it, so
/// nothing says where it stands): while a document is in force it is refused with 409, which says
/// to push the commit first, and what runs stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_document_of_a_commit_never_pushed_is_not_accepted_over_one_in_force() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "doc-aside").await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("doc-aside-{}", tag());
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with("fake-org", &repo, &[(DOCUMENT, GOOD)])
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
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;

    let first = push(&mut alice, &repo, json!({ "a.txt": "a" }), "feat: a").await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    released(&app, &mut alice, &web, &first).await;
    let running = pointer(&app, &web).await.expect("a release pointer");

    // A commit of a newer version on a branch the app does not follow: a deploy names it.
    let aside = super::sources::push(
        &mut alice,
        &repo,
        "aside",
        json!({ DOCUMENT: V3 }),
        "a later version, aside",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    let (code, waits) = deploy(&mut alice, &web, json!({ "commit": aside })).await;
    assert_eq!(code, StatusCode::CONFLICT, "{waits}");
    let pushed_by: Option<String> = sqlx::query_scalar(
        "SELECT pushed_by FROM p_app_document.documents WHERE resource_id = $1 AND commit_sha = $2",
    )
    .bind(&web)
    .bind(&aside)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(pushed_by, None, "only the deploy named it");

    let (status_code, refused) = alice
        .call(
            Method::POST,
            "/v1/actions/app-document.accept",
            Some(json!({ "input": { "resource": web, "commit": aside } })),
        )
        .await;
    assert_eq!(status_code, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused["detail"]
            .as_str()
            .is_some_and(|d| d.contains("push the commit first")),
        "{refused}"
    );
    assert_eq!(deployments_of(&mut alice, &web).await.len(), 1);
    assert_eq!(pointer(&app, &web).await.as_deref(), Some(running.as_str()));
    let shown = documents(&mut alice, &web).await;
    assert_eq!(shown["in_force"]["commit"], first.as_str(), "{shown}");
}

/// A-H68-32: switched off, the plugin's actions answer `feature_off`, no consumer of it runs,
/// and an app whose document is in force runs on with it: its pushes are held, while an app
/// without one releases as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switched_off_it_answers_feature_off_and_holds_what_is_in_force() {
    let Some(off) = app_with(
        "http://localhost:8970",
        json!({ "app-document": { "enabled": false } }),
    )
    .await
    else {
        return;
    };
    assert!(
        off.jobs
            .consumers
            .iter()
            .all(|c| !c.name().starts_with("app-document.")),
        "no job of the plugin runs"
    );

    let mut alice = off.sign_in(&unique("doc-off")).await;
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/actions/app-document.read",
            Some(json!({ "input": { "resource": "res_none" } })),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|d| d.starts_with("feature_off")),
        "{body}"
    );

    let workspace = WorkspaceId::new();
    let kept = format!("res_{}", tag());
    sqlx::query(
        "INSERT INTO p_app_document.documents
                (resource_id, ref, commit_sha, path, workspace_id, hash, spec_version, state)
         VALUES ($1, 'refs/heads/main', 'c0ffee', $2, $3, 'h', 2, 'in_force')",
    )
    .bind(&kept)
    .bind(DOCUMENT)
    .bind(workspace.to_string())
    .execute(off.inspect())
    .await
    .unwrap();
    let gates = off
        .assembled
        .composition
        .host
        .resources()
        .get::<PushGates>()
        .unwrap();
    let ask = |resource: &str| PushQuery {
        workspace,
        resource: resource.to_owned(),
        git_ref: "refs/heads/main".into(),
        commit: "beef".into(),
    };
    assert_eq!(
        gates.admit(&ask(&kept)).await.unwrap(),
        PushVerdict::Hold("feature_off".into())
    );
    assert_eq!(
        gates.admit(&ask(&format!("res_{}", tag()))).await.unwrap(),
        PushVerdict::Release
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_app_document.documents WHERE resource_id = $1")
            .bind(&kept)
            .fetch_one(off.inspect())
            .await
            .unwrap();
    assert_eq!(rows, 1, "nothing was read");
}

/// A document with comments, to see that a change keeps the rest of its text.
const EDITED: &str = "# The shop\nkind: app\nname: shop   # never renamed\nspec:\n  appSpecVersion: 2\n  x-note: none   # what it is for\n  x-other: none\n";

/// Calls `app-document.<name>` with `input`.
async fn act(client: &mut Client, name: &str, input: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/actions/app-document.{name}"),
            Some(json!({ "input": input })),
        )
        .await
}

/// A-H68-15 (T16): two changes of different values made on the same commit are both committed,
/// the second made again on the text the first wrote; the same value changed meanwhile is asked
/// of the person (`moved`), and nothing is written; a protected branch gets a pull request and
/// stays as it was. Every commit names its parent and the host refuses one that is not a
/// fast-forward: nothing is pushed by force.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_changed_on_the_screen_is_one_commit_or_a_pull_request() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "edit").await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("edit-{}", tag());
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let host = fake.fake();
    let at = host
        .create_with("fake-org", &repo, &[(DOCUMENT, EDITED)])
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
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    let read_at = push(&mut alice, &repo, json!({ "a.txt": "a" }), "feat: a").await;
    app.drain_consumers().await;
    let commits = host.commit_count(&at);

    // Two changes read at the same commit, of different values: both are there.
    let (status, first) = act(
        &mut alice,
        "update",
        json!({ "resource": web, "path": "/spec/x-note", "value": "first", "based_on": read_at }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["state"], "committed", "{first}");
    assert_eq!(first["branch"], "main", "{first}");
    assert_eq!(first["parent"], read_at.as_str(), "{first}");
    let (status, second) = act(
        &mut alice,
        "update",
        json!({ "resource": web, "path": "/spec/x-other", "value": "second", "based_on": read_at }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["state"], "committed", "{second}");
    assert_eq!(
        second["parent"], first["commit"],
        "made on the first one: {second}"
    );
    let text = host.files_at(&at, "main")[DOCUMENT].clone();
    assert_eq!(
        text,
        EDITED
            .replace("x-note: none", "x-note: first")
            .replace("x-other: none", "x-other: second"),
        "both values, and the rest of the text as it was"
    );
    assert_eq!(host.commit_count(&at), commits + 2);

    // The same value, read at the same commit: the person is asked, nothing is written.
    let (status, asked) = act(
        &mut alice,
        "update",
        json!({ "resource": web, "path": "/spec/x-note", "value": "third", "based_on": read_at }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{asked}");
    assert!(
        asked["detail"]
            .as_str()
            .is_some_and(|d| d.starts_with("moved: `/spec/x-note`") && d.contains("\"first\"")),
        "{asked}"
    );
    assert_eq!(host.commit_count(&at), commits + 2);

    // A branch says nothing of what the person read: only a commit's full id does.
    let (status, refused) = act(
        &mut alice,
        "update",
        json!({ "resource": web, "path": "/spec/x-note", "value": "third", "based_on": "main" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(host.commit_count(&at), commits + 2);

    // A protected branch: a pull request, and the branch stays.
    host.protect(&at, "main").unwrap();
    let head = second["commit"].as_str().unwrap().to_owned();
    let (status, proposed) = act(
        &mut alice,
        "update",
        json!({ "resource": web, "path": "/spec/x-note", "value": "fourth", "based_on": head }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{proposed}");
    assert_eq!(proposed["state"], "pull_request", "{proposed}");
    assert_eq!(proposed["into"], "main", "{proposed}");
    let branch = proposed["branch"].as_str().unwrap().to_owned();
    assert!(
        branch.starts_with(&format!("ever/app-document-{}-", &head[..12])),
        "{branch}"
    );
    assert_eq!(
        host.files_at(&at, "main")[DOCUMENT],
        text,
        "main is as it was"
    );
    assert!(host.files_at(&at, &branch)[DOCUMENT].contains("x-note: fourth   # what it is for"));
    let requests = host.change_requests(&at);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].head_ref, branch);
    assert_eq!(requests[0].base_ref, "main");
    assert_eq!(
        proposed["change_request"]["number"].as_u64(),
        Some(requests[0].number)
    );

    // Audited by its path, never by its value.
    let written: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_audit WHERE action = 'app_document.value_written' AND target = $1
          ORDER BY at, id",
    )
    .bind(&web)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(written.len(), 3, "{written:?}");
    assert!(written.iter().all(|d| d["path"].is_string()), "{written:?}");
    let all = Value::Array(written).to_string();
    assert!(!all.contains("first") && !all.contains("fourth"), "{all}");
}

/// Decision 29: an app without a repository keeps its document in One, every version of it, and
/// the same writer changes it: a change is the next version, made on the version it names; a
/// change of the same value since is asked of the person. Its first version comes from an accepted
/// draft (decision 31, a later task): written here as that will write it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_without_a_repository_keeps_its_document_in_one() {
    let Some(app) = app().await else { return };
    let (mut alice, slug, target) = owner_project_target(&app, "kept").await;
    let notes = placed(
        &mut alice,
        &slug,
        "notes",
        json!({ "image": "registry.ever.test/notes:1" }),
        &target,
    )
    .await;
    let notes = notes["id"].as_str().unwrap().to_owned();
    sqlx::query(
        "INSERT INTO p_app_document.inline (workspace_id, resource_id, version, body, hash, author)
         SELECT workspace_id, id, 1, $2, 'h1', 'acc_draft' FROM p_resources.resources WHERE id = $1",
    )
    .bind(&notes)
    .bind(EDITED)
    .execute(app.inspect())
    .await
    .unwrap();

    let (status, changed) = act(
        &mut alice,
        "update",
        json!({ "resource": notes, "path": "/spec/x-note", "value": "first", "based_on": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["state"], "kept", "{changed}");
    assert_eq!(changed["version"], 2, "{changed}");
    assert_eq!(changed["based_on"], 1, "{changed}");
    // Another value, changed on version 1 too: made again on version 2.
    let (status, other) = act(
        &mut alice,
        "update",
        json!({ "resource": notes, "path": "/spec/x-other", "value": "second", "based_on": "1" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{other}");
    assert_eq!(other["version"], 3, "{other}");
    assert_eq!(other["based_on"], 2, "{other}");
    // The same value, changed on version 1 too: asked, and nothing is kept.
    let (status, asked) = act(
        &mut alice,
        "update",
        json!({ "resource": notes, "path": "/spec/x-note", "value": "third", "based_on": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{asked}");
    assert!(
        asked["detail"]
            .as_str()
            .is_some_and(|d| d.starts_with("moved: ")),
        "{asked}"
    );
    // A pull request is for a repository.
    let (status, refused) = act(
        &mut alice,
        "update",
        json!({ "resource": notes, "path": "/spec/x-note", "value": "fourth", "based_on": 3,
                "pull_request": true }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    let shown = documents(&mut alice, &notes).await;
    let versions: Vec<i64> = shown["kept"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["version"].as_i64())
        .collect();
    assert_eq!(versions, [3, 2, 1], "{shown}");
    let text: String = sqlx::query_scalar(
        "SELECT body FROM p_app_document.inline WHERE resource_id = $1 AND version = 3",
    )
    .bind(&notes)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        text,
        EDITED
            .replace("x-note: none", "x-note: first")
            .replace("x-other: none", "x-other: second")
    );

    // Each version has its entry in the audit log, written with it.
    let written: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_audit WHERE action = 'app_document.value_written' AND target = $1
          ORDER BY at, id",
    )
    .bind(&notes)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        written,
        [
            json!({ "path": "/spec/x-note", "state": "kept", "version": 2, "based_on": 1 }),
            json!({ "path": "/spec/x-other", "state": "kept", "version": 3, "based_on": 2 }),
        ]
    );

    // The app is purged: what One kept of it goes with it.
    let workspace: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_resources.resources WHERE id = $1")
            .bind(&notes)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let purged = Event::new(
        "01J9W6ZZZZZZZZZZZZZZZZZZZZ".parse().expect("an event id"),
        1,
        format!("resources:{workspace}"),
        "resource.purged",
        time::OffsetDateTime::now_utc(),
        json!({ "id": notes }),
    );
    hand(&app, "app-document.on_purge", &purged).await;
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_app_document.inline WHERE resource_id = $1")
            .bind(&notes)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(left, 0);
}

/// Decision 8 (T17): the published schema answers anyone, without a session: the shared bytes,
/// a fixed type and a cache header, nothing from the request; `app-document.schema` names where.
/// The editor's check reads a text as a push's is read: an unknown key at its line and column,
/// with the fix as a change of the text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_schema_is_published_and_the_editor_checks_the_text_as_a_push_is_read() {
    let Some(app) = app().await else { return };
    let mut anonymous = app.client();
    let (status, headers, body) = anonymous
        .call_raw(
            Method::GET,
            "/v1/app-document/schema/2.json?workspace=ws_x",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[axum::http::header::CONTENT_TYPE],
        "application/schema+json"
    );
    assert_eq!(
        headers[axum::http::header::CACHE_CONTROL],
        "public, max-age=3600"
    );
    let schema: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(schema["title"], "App document, version 2", "{schema}");

    let mut alice = app.sign_in(&unique("doc-check")).await;
    let (status, named) = act(&mut alice, "schema", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{named}");
    assert_eq!(named["url"], "/v1/app-document/schema/2.json", "{named}");
    assert_eq!(named["schema"], schema, "the same schema");

    let text =
        "kind: app\nname: notes\nspec:\n  appSpecVersion: 2\n  runtim:\n    form: container\n";
    let (status, checked) = act(&mut alice, "check", json!({ "text": text })).await;
    assert_eq!(status, StatusCode::OK, "{checked}");
    assert_eq!(checked["version"], 2, "{checked}");
    let issue = checked["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["path"] == "/spec/runtim")
        .unwrap_or_else(|| panic!("{checked}"))
        .clone();
    assert_eq!(issue["code"], "unknown_field", "{issue}");
    assert_eq!(
        (issue["line"].as_u64(), issue["column"].as_u64()),
        (Some(5), Some(3)),
        "{issue}"
    );
    let (start, end) = (
        usize::try_from(issue["fix"]["start"].as_u64().unwrap()).unwrap(),
        usize::try_from(issue["fix"]["end"].as_u64().unwrap()).unwrap(),
    );
    let fixed = format!(
        "{}{}{}",
        &text[..start],
        issue["fix"]["text"].as_str().unwrap(),
        &text[end..]
    );
    assert_eq!(fixed, text.replace("runtim:", "runtime:"), "{issue}");
    // Nothing is stored: the check is of the text alone.
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_app_document.documents WHERE hash = $1")
            .bind(checked["hash"].as_str().unwrap())
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(stored, 0);
}
