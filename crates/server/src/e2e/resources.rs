//! The resource model end to end (spec 022 / H01) on the assembled app and real Postgres.

use axum::http::{Method, StatusCode};
use serde_json::json;
use sqlx::Row as _;

use super::{app, run_job, unique};

/// Rows of the resource model that hold `$1`.
const IN_RESOURCES: &str =
    "SELECT (SELECT count(*) FROM p_resources.releases r WHERE strpos((r.*)::text, $1) > 0)
          + (SELECT count(*) FROM p_resources.resources r WHERE strpos((r.*)::text, $1) > 0)
          + (SELECT count(*) FROM p_resources.environments r WHERE strpos((r.*)::text, $1) > 0)
          + (SELECT count(*) FROM p_resources.archive r WHERE strpos((r.*)::text, $1) > 0)";
/// Outbox and audit rows that hold `$1`.
const IN_EVENTS: &str =
    "SELECT (SELECT count(*) FROM one_outbox o WHERE strpos(o.data::text, $1) > 0)
          + (SELECT count(*) FROM one_audit a WHERE strpos(a.data::text, $1) > 0)";

/// The built-in environments of a project, as stored: `(name, kind, protected)`.
async fn builtins(pool: &sqlx::PgPool, project_id: &str) -> Vec<(String, String, bool)> {
    sqlx::query(
        "SELECT name, kind, protected FROM p_resources.environments
          WHERE project_id = $1 AND deleted_at IS NULL ORDER BY name",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| (r.get("name"), r.get("kind"), r.get("protected")))
    .collect()
}

/// A-H01-1, A-H01-2: a new project gets the three built-in environments (production protected) when
/// it is created, an existing project without them gets them from the backfill, and a Zero project
/// reads exactly as before (no `kind` in its JSON).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projects_get_their_built_in_environments() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("envs")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Envs {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("envs-{tag}"), "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let id = project["id"].as_str().unwrap().to_owned();
    assert!(
        project.get("kind").is_none(),
        "a Zero project's JSON is unchanged: {project}"
    );
    let (_, again) = alice
        .call(
            Method::GET,
            &format!("/v1/projects/{}", project["slug"].as_str().unwrap()),
            None,
        )
        .await;
    assert!(again.get("kind").is_none(), "{again}");

    // No "none before the consumer runs" check here: the e2e apps share this database and each runs
    // the consumers, so another app may already have handled the event. The emptiness check after the
    // DELETE below is the known-good control for `builtins`.
    app.drain_consumers().await;
    let want = vec![
        ("development".to_owned(), "development".to_owned(), false),
        ("preview".to_owned(), "preview".to_owned(), false),
        ("production".to_owned(), "production".to_owned(), true),
    ];
    assert_eq!(builtins(pool, &id).await, want);
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM p_resources.environments WHERE project_id = $1")
            .bind(&id)
            .fetch_all(pool)
            .await
            .unwrap();
    assert!(
        ids.iter()
            .all(|i| ever_one_resources_api::ids::is_id(i, "env")),
        "{ids:?}"
    );

    // A project from before the resource model: its rows are gone, the backfill brings them back,
    // and running it again changes nothing.
    sqlx::query("DELETE FROM p_resources.environments WHERE project_id = $1")
        .bind(&id)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(builtins(pool, &id).await, [] as [(String, String, bool); 0]);
    run_job(&app, "resources.backfill").await;
    assert_eq!(builtins(pool, &id).await, want);
    let before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_resources.environments WHERE project_id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    run_job(&app, "resources.backfill").await;
    app.drain_consumers().await;
    let after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_resources.environments WHERE project_id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!((before, after), (3, 3));

    // Existing rows are untouched: every Zero project is a `zero` project.
    let kind: String = sqlx::query_scalar("SELECT kind FROM p_projects.projects WHERE id = $1")
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(kind, "zero");
}

/// A signed-in team owner with a fresh team.
async fn owner(app: &super::App, tag: &str) -> (super::Client, String) {
    let mut alice = app.sign_in(&unique("resources")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Resources {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    (alice, team["id"].as_str().unwrap().to_owned())
}

fn names(list: &serde_json::Value) -> Vec<String> {
    list.as_array()
        .unwrap_or_else(|| panic!("a list: {list}"))
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_owned())
        .collect()
}

/// Scenario 1, A-H01-2: an app project gets the three built-ins, custom names follow decision 4,
/// a duplicate is 409, built-ins cannot be deleted, an empty custom one can.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_projects_have_environments_by_the_rules() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(&app, &tag).await;
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    assert_eq!(shop["kind"], "app", "an app project says so: {shop}");
    assert_eq!(shop["repo"], "", "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let list = |s: &str| format!("/v1/resources/environments?project={s}");

    let (status, envs) = alice.call(Method::GET, &list(&slug), None).await;
    assert_eq!(status, StatusCode::OK, "{envs}");
    assert_eq!(names(&envs), ["production", "preview", "development"]);
    assert_eq!(envs[0]["protected"], true, "production is protected");
    assert_eq!(envs[1]["protected"], false);

    let create = |name: &str| json!({ "project": slug, "name": name, "labels": { "team": "web" } });
    let (status, staging) = alice
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(create("staging")),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{staging}");
    assert_eq!(staging["kind"], "custom");
    assert_eq!(
        staging["source"], "platform",
        "an app project has no ever.yml"
    );
    assert!(staging.get("git").is_none(), "{staging}");
    assert!(ever_one_resources_api::ids::is_id(
        staging["id"].as_str().unwrap(),
        "env"
    ));
    for (name, want) in [
        ("staging", StatusCode::CONFLICT),
        ("production", StatusCode::CONFLICT),
        ("Staging", StatusCode::BAD_REQUEST),
        ("branches", StatusCode::BAD_REQUEST),
        ("qa_2", StatusCode::BAD_REQUEST),
    ] {
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/resources/environments",
                Some(create(name)),
            )
            .await;
        assert_eq!(status, want, "{name}: {body}");
    }
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": slug, "name": "qa", "labels": { "ever.x": "1" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "system labels: {body}");

    // Built-ins stay; an empty custom environment goes.
    let production = envs[0]["id"].as_str().unwrap().to_owned();
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/resources/environments/{production}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let staging_id = staging["id"].as_str().unwrap().to_owned();
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/environments/{staging_id}"),
            Some(json!({ "protected": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["protected"], true);
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/resources/environments/{staging_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, envs) = alice.call(Method::GET, &list(&slug), None).await;
    assert_eq!(names(&envs), ["production", "preview", "development"]);

    // Another team's member sees none of it.
    let (mut mallory, _) = owner(&app, &format!("{tag}-m")).await;
    let (status, _) = mallory.call(Method::GET, &list(&slug), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = mallory
        .call(
            Method::GET,
            &format!("/v1/resources/environments/{production}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A-H01-3: on a Zero project a custom environment is committed to `ever.yml` before its row
/// exists; a failing commit leaves no row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zero_projects_custom_environment_is_git_first() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(&app, &tag).await;
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("zero-{tag}"), "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (owner_login, repo) = (
        project["owner"].as_str().unwrap().to_owned(),
        project["repo"].as_str().unwrap().to_owned(),
    );
    let (status, staging) = alice
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": slug, "name": "staging" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{staging}");
    assert_eq!(staging["source"], "ever.yml");
    assert_eq!(staging["git"]["status"], "committed", "{staging}");
    let yml = super::fake_file(&app, &repo, "ever.yml").await.unwrap();
    assert!(yml.contains("staging"), "committed to ever.yml: {yml}");

    // Git is canonical: an environment added to ever.yml by a push is mirrored as a row.
    assert!(yml.contains("environments:\n"), "{yml}");
    let pushed = yml.replacen("environments:\n", "environments:\n  qa2: {}\n", 1);
    let (status, body) = app
        .client()
        .call(
            Method::POST,
            "/v1/vcs-fake/push",
            Some(json!({ "owner": owner_login, "repo": repo, "files": { "ever.yml": pushed } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, envs) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    let qa2 = envs
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "qa2")
        .unwrap_or_else(|| panic!("qa2 is mirrored: {envs}"));
    assert_eq!(qa2["source"], "ever.yml");

    // The data repo goes away: the commit fails, and no row is made.
    let (status, body) = app
        .client()
        .call(
            Method::POST,
            "/v1/vcs-fake/forget",
            Some(json!({ "owner": owner_login, "repo": repo })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": slug, "name": "qa" })),
        )
        .await;
    assert!(!status.is_success(), "{status} {body}");
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_resources.environments WHERE project_id = $1 AND name = 'qa'",
    )
    .bind(project["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(rows, 0, "a failing commit leaves no row");
    // Known-good control: the committed one is there (the mirror keeps it while Git is away).
    let (_, envs) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    assert!(names(&envs).contains(&"staging".to_owned()), "{envs}");
}

async fn create_app(alice: &mut super::Client, tag: &str) -> String {
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    shop["slug"].as_str().unwrap().to_owned()
}

/// A-H01-4, A-H01-10, A-H01-11 (lookup), A-H01-16: names, generations and statuses; no route
/// writes a status; labels; tombstone, restore, purge into the archive; the data-bearing rules;
/// the global id lookup answers only a reader.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resources_live_by_the_envelope_rules() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, team) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let new = |name: &str, labels: serde_json::Value| {
        json!({ "project": slug, "environment": "production", "kind": "app", "name": name,
                "spec": { "image": "ghcr.io/acme/shop:1.4" }, "labels": labels })
    };

    // Scenario 1: `web`, kind `app`, waits for a target.
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(new("web", json!({ "team": "web" }))),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let id = web["id"].as_str().unwrap().to_owned();
    assert!(ever_one_resources_api::ids::is_id(&id, "res"), "{id}");
    assert_eq!(web["status"]["phase"], "pending-target");
    assert_eq!(
        (
            web["generation"].as_i64(),
            web["observed_generation"].as_i64()
        ),
        (Some(1), Some(0))
    );
    assert_eq!(web["converging"], true);
    assert_eq!(web["environment"], "production");
    let (status, _) = alice
        .call(Method::POST, "/v1/resources", Some(new("web", json!({}))))
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a name is unique per environment"
    );
    for (body, why) in [
        (new("Web", json!({})), "a name rule"),
        (
            json!({ "project": slug, "environment": "production", "kind": "nope", "name": "x" }),
            "an unknown kind",
        ),
        (
            json!({ "project": slug, "environment": "production", "kind": "app", "name": "x",
                 "spec": { "image": "ghcr.io/acme/shop:1.4", "replicas": 2 } }),
            "the kind's schema",
        ),
        (new("x", json!({ "ever.managed": "me" })), "a system label"),
        (
            new(
                "x",
                serde_json::Value::Object((0..33).map(|i| (format!("k{i}"), json!("v"))).collect()),
            ),
            "33 labels",
        ),
    ] {
        let (status, body) = alice.call(Method::POST, "/v1/resources", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {body}");
    }
    let (status, api) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(new("api", json!({ "team": "api" }))),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{api}");

    // A status is never written through a route (decision 10).
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "status": { "phase": "running" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // Relabelling is no new generation; a spec change is.
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "labels": { "team": "web", "tier": "front" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["generation"], 1);
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": { "image": "ghcr.io/acme/shop:1.5" }, "expected_generation": 1 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["generation"], 2);
    let (status, _) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": { "image": "ghcr.io/acme/shop:1.6" }, "expected_generation": 1 })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "a stale generation");
    // Placements are validated (spec 024): a move names a target the workspace has.
    let (status, example) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "kubernetes", "name": "example" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{example}");
    let example = example["id"].as_str().unwrap().to_owned();
    let (status, moved) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{id}/move"),
            Some(json!({ "placement": { "target": example } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(
        (
            moved["generation"].as_i64(),
            moved["placement"]["target"].as_str()
        ),
        (Some(3), Some(example.as_str()))
    );

    // A-H01-16: a label selector, with a known-good control.
    let filter = |q: &str| format!("/v1/resources?project={slug}&labels={q}");
    let (_, by_team) = alice.call(Method::GET, &filter("team=web"), None).await;
    assert_eq!(names(&by_team), ["web"]);
    let (_, by_key) = alice.call(Method::GET, &filter("tier"), None).await;
    assert_eq!(names(&by_key), ["web"]);
    let (_, all) = alice
        .call(Method::GET, &format!("/v1/resources?project={slug}"), None)
        .await;
    assert_eq!(names(&all), ["api", "web"]);

    // The outbox carries the allow-listed facts on the workspace's topic.
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE topic = $1 AND event_type = 'resource.created'",
    )
    .bind(format!("resources:{team}"))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(events, 2);

    // A-H01-11: the global lookup answers a reader of the workspace only.
    let resolvers = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::ObjectResolvers>()
        .unwrap();
    let alice_principal = principal_of(pool, &team).await;
    let found = resolvers
        .resolve(&alice_principal, team.parse().unwrap(), &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (found.kind.as_str(), found.name.as_str()),
        ("resource", "web")
    );
    let (_, other_team) = owner(&app, &format!("{tag}-o")).await;
    let outsider = principal_of(pool, &other_team).await;
    assert!(
        resolvers
            .resolve(&outsider, other_team.parse().unwrap(), &id)
            .await
            .unwrap()
            .is_none(),
        "another workspace's id is not found"
    );
    assert!(
        resolvers
            .resolve(&outsider, team.parse().unwrap(), &id)
            .await
            .unwrap()
            .is_none(),
        "a non-member is not answered"
    );

    // A-H01-10: delete is a tombstone; restore brings the same id back.
    let (status, gone) = alice
        .call(Method::DELETE, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    assert!(
        gone["deleted_at"].is_string() && gone["purge_after"].is_string(),
        "{gone}"
    );
    let (_, live) = alice
        .call(Method::GET, &format!("/v1/resources?project={slug}"), None)
        .await;
    assert_eq!(names(&live), ["api"]);
    let (_, tombs) = alice
        .call(
            Method::GET,
            &format!("/v1/resources?project={slug}&deleted=true"),
            None,
        )
        .await;
    assert_eq!(names(&tombs), ["web"]);
    let (status, back) = alice
        .call(Method::POST, &format!("/v1/resources/{id}/restore"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{back}");
    assert_eq!(back["id"], id.as_str());
    assert!(back.get("deleted_at").is_none());

    // Purge: a placed resource waits for the destroy program (spec H02); an unplaced one is
    // archived and goes.
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/resources/{}", api["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let api_id = api["id"].as_str().unwrap().to_owned();
    expire(pool, &[&id, &api_id]).await;
    run_job(&app, "resources.purge").await;
    assert!(
        exists(pool, &id).await,
        "placed: kept for the destroy program"
    );
    assert!(!exists(pool, &api_id).await, "unplaced: purged");
    let snapshot: serde_json::Value =
        sqlx::query_scalar("SELECT snapshot FROM p_resources.archive WHERE subject_id = $1")
            .bind(&api_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(snapshot["resource"]["name"], "api");
    assert_eq!(snapshot["releases"], json!([]));

    // Data-bearing in a protected environment: prevent_destroy by default (decision 30), and
    // a destroy needs an export or a recorded confirmation (decision 11).
    let (status, db) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "database",
                         "name": "db", "spec": { "engine": "postgres", "version": "17" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{db}");
    assert_eq!(db["prevent_destroy"], true);
    let db_id = db["id"].as_str().unwrap().to_owned();
    let (status, body) = alice
        .call(Method::DELETE, &format!("/v1/resources/{db_id}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "prevent_destroy_set", "{body}");
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{db_id}"),
            Some(json!({ "prevent_destroy": false })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an owner holds resources:delete: {body}"
    );
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/resources/{db_id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    expire(pool, &[&db_id]).await;
    run_job(&app, "resources.purge").await;
    assert!(
        exists(pool, &db_id).await,
        "no export, no confirmation: not destroyed"
    );
    // Known-good control: with the confirmation recorded it goes.
    let (status, _) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{db_id}/restore"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "past its grace period");
    sqlx::query(
        "UPDATE p_resources.resources SET purge_after = now() + interval '1 day' WHERE id = $1",
    )
    .bind(&db_id)
    .execute(pool)
    .await
    .unwrap();
    let (status, _) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{db_id}/restore"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    // Destroying it unexported needs its name typed again, exactly; neither refusal says the name.
    for (query, code) in [
        ("no_export=true", "confirm_name_required"),
        ("no_export=true&confirm=", "confirm_name_required"),
        ("no_export=true&confirm=DB", "confirm_name_mismatch"),
        ("no_export=true&confirm=other", "confirm_name_mismatch"),
    ] {
        let (status, refused) = alice
            .call(
                Method::DELETE,
                &format!("/v1/resources/{db_id}?{query}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {refused}");
        assert!(refused.to_string().contains(code), "{query}: {refused}");
        assert!(!refused.to_string().contains("`db`"), "{query}: {refused}");
    }
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/resources/{db_id}?no_export=true&confirm=db"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    expire(pool, &[&db_id]).await;
    run_job(&app, "resources.purge").await;
    assert!(
        !exists(pool, &db_id).await,
        "a recorded confirmation lets it go"
    );
    let confirmed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE target = $1 AND action = 'resource.deleted'
            AND (data->>'no_export')::boolean AND (data->>'name_confirmed')::boolean",
    )
    .bind(&db_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(confirmed, 1, "the confirmation is in the audit");
    run_job(&app, "resources.archive_prune").await;
}

/// A purge pass is not held up by tombstones it keeps, or by one that fails. A pass that read the
/// 200 oldest due tombstones and then skipped the placed and data-bearing ones would let 200 kept
/// tombstones hold every newer one back for good; and were one row's error to end the pass, a row
/// that always fails would stop every purge. Here 201 kept tombstones (of a kind no plugin
/// registers, so data-bearing, with no confirmation) and a placed one are older than two purgeable
/// ones, and one of those two fails (its workspace id does not parse). The pass finishes, purges
/// the other, and moves the failing one an hour later; the kept ones stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_purge_is_not_held_up_by_tombstones_it_keeps_or_by_one_that_fails() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app",
                         "name": "goes", "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let goes = body["id"].as_str().unwrap().to_owned();
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/resources/{goes}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    expire(pool, &[&goes]).await;
    // The one that fails: a copy of `goes`'s tombstone whose workspace id does not parse.
    let fails: String = sqlx::query_scalar(
        "INSERT INTO p_resources.resources
                (id, workspace_id, project_id, environment_id, kind, name, spec,
                 deleted_at, purge_after)
         SELECT 'res_' || upper(substr(md5(random()::text), 1, 26)), 'e2e-not-a-workspace',
                project_id, environment_id, kind, 'fails', spec, deleted_at, purge_after
           FROM p_resources.resources WHERE id = $1
         RETURNING id",
    )
    .bind(&goes)
    .fetch_one(pool)
    .await
    .unwrap();
    // The kept ones, older than both: copies of `goes`'s tombstone.
    let kept: Vec<String> = sqlx::query_scalar(
        "INSERT INTO p_resources.resources
                (id, workspace_id, project_id, environment_id, kind, name, spec, placement,
                 deleted_at, purge_after)
         SELECT 'res_' || upper(substr(md5(random()::text || g::text), 1, 26)), r.workspace_id,
                r.project_id, r.environment_id,
                CASE WHEN g = 0 THEN 'app' ELSE 'e2e-unregistered-kind' END, 'kept-' || g, r.spec,
                CASE WHEN g = 0 THEN '{\"target\": \"e2e\"}'::jsonb END,
                now() - interval '2 days', now() - interval '1 day'
           FROM p_resources.resources r, generate_series(0, 201) AS g
          WHERE r.id = $1
         RETURNING id",
    )
    .bind(&goes)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(kept.len(), 202);

    run_job(&app, "resources.purge").await;
    assert!(!exists(pool, &goes).await, "purged past the kept ones");
    assert!(exists(pool, &fails).await, "the failing one is kept");
    let later: bool = sqlx::query_scalar(
        "SELECT purge_after > now() + interval '50 minutes' FROM p_resources.resources
          WHERE id = $1",
    )
    .bind(&fails)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(later, "and tried again an hour later");
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_resources.resources WHERE id = ANY($1)")
            .bind(&kept)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(left, 202, "the kept ones stay");

    // Test data out of the shared database.
    sqlx::query("DELETE FROM p_resources.resources WHERE id = ANY($1) OR id = $2")
        .bind(&kept)
        .bind(&fails)
        .execute(pool)
        .await
        .unwrap();
}

/// A tombstone's grace period, over.
async fn expire(pool: &sqlx::PgPool, ids: &[&str]) {
    sqlx::query(
        "UPDATE p_resources.resources SET purge_after = now() - interval '1 minute'
          WHERE id = ANY($1)",
    )
    .bind(ids)
    .execute(pool)
    .await
    .unwrap();
}

async fn exists(pool: &sqlx::PgPool, id: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM p_resources.resources WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The owner of a workspace, as a principal.
async fn principal_of(pool: &sqlx::PgPool, workspace: &str) -> ever_one_core::Principal {
    let account: String = sqlx::query_scalar(
        "SELECT account_id FROM one_memberships WHERE workspace_id = $1 AND role = 'owner' LIMIT 1",
    )
    .bind(workspace)
    .fetch_one(pool)
    .await
    .unwrap();
    ever_one_core::Principal::Assistant {
        on_behalf_of: account.parse().unwrap(),
        team_sso: false,
    }
}

/// A-H01-13: a clone copies the spec and its references only; a planted secret value is in no
/// row of the clone (and the check finds one when it is planted in the spec); the data option
/// asks the kind's owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clone_copies_references_never_values() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, team) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let secret_value = format!("planted-secret-{}", ulid::Ulid::new());
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(json!({ "project": slug, "environment": "production",
                         "name": "SHOP_TOKEN", "value": secret_value })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, staging) = alice
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": slug, "name": "staging" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{staging}");
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": slug, "environment": "production", "kind": "app", "name": "web",
                         "spec": { "image": "ghcr.io/acme/shop:1.4", "secrets": { "TOKEN": "SHOP_TOKEN" } },
                         "labels": { "team": "web" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let (status, copy) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{}/clone", web["id"].as_str().unwrap()),
            Some(json!({ "to_environment": "staging", "data": true })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{copy}");
    assert_eq!(copy["environment"], "staging");
    assert_eq!(
        copy["spec"], web["spec"],
        "the same spec, references included"
    );
    assert_eq!(copy["labels"]["team"], "web");
    assert_eq!(copy["labels"]["ever.cloned-from"], web["id"]);
    assert_ne!(copy["id"], web["id"]);
    let holding = |needle: String| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM p_resources.resources r WHERE strpos((r.*)::text, $1) > 0",
        )
        .bind(needle)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(
        holding(secret_value.clone()).await,
        0,
        "no row holds the value"
    );
    // Known-good control: a value planted in a spec is found by the same check.
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": slug, "environment": "development", "kind": "app", "name": "planted",
                         "spec": { "image": "ghcr.io/acme/shop:1.4", "env": { "LEAK": secret_value } } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(holding(secret_value.clone()).await, 1, "the check can fail");
    // The data copy is asked of the kind's owner.
    let asked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE topic = $1 AND event_type = 'resource.data_copy_requested'
            AND data->>'from' = $2",
    )
    .bind(format!("resources:{team}"))
    .bind(web["id"].as_str().unwrap())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(asked, 1);
    // The request is written in the clone's own transaction (both events carry the transaction's
    // start time), so a clone never exists without it.
    let at: Vec<String> = sqlx::query_scalar(
        "SELECT created_at::text FROM one_outbox WHERE topic = $1 AND data->>'id' = $2
            AND event_type IN ('resource.cloned', 'resource.data_copy_requested')",
    )
    .bind(format!("resources:{team}"))
    .bind(copy["id"].as_str().unwrap())
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(at.len(), 2, "{at:?}");
    assert_eq!(at[0], at[1], "one transaction: {at:?}");
}

/// The ready deployment `id`, once its release is recorded (the reporter records it right after
/// the deployment's own write).
async fn with_release(alice: &mut super::Client, id: &str) -> serde_json::Value {
    for _ in 0..super::looks(20) {
        let d = super::settled(alice, id).await;
        if d["releaseId"].is_string() {
            return d;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("deployment {id} has no release")
}

/// Scenario 3, A-H01-5, A-H01-7: a Zero deployment records a `zero-site` release naming its render;
/// a rollback moves the current release and creates none; a release row cannot be changed (a
/// known-good control changes a resource row); no release, event or audit row holds a secret value
/// (a planted value proves the search can find one).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_renders_are_immutable_releases() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, team) = owner(&app, &tag).await;
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("rel-{tag}"), "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let secret_value = format!("release-secret-{}", ulid::Ulid::new());
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(json!({ "project": slug, "environment": "production",
                         "name": "PROOF_TOKEN", "value": secret_value })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let mut deployed = Vec::new();
    for _ in 0..2 {
        let (status, d) = alice
            .call(
                Method::POST,
                "/v1/deployments",
                Some(json!({ "project": slug })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{d}");
        deployed.push(with_release(&mut alice, d["id"].as_str().unwrap()).await);
    }
    let releases: Vec<String> = deployed
        .iter()
        .map(|d| d["releaseId"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        releases
            .iter()
            .all(|r| ever_one_resources_api::ids::is_id(r, "rel")),
        "{releases:?}"
    );
    assert_ne!(releases[0], releases[1]);

    // The environment's `zero-site` resource holds both, newest first; its workload names the render.
    let (_, sites) = alice
        .call(
            Method::GET,
            &format!("/v1/resources?project={slug}&environment=production&kind=zero-site"),
            None,
        )
        .await;
    assert_eq!(names(&sites), ["site"], "{sites}");
    let site = sites[0]["id"].as_str().unwrap().to_owned();
    // The site the first release made is announced and audited like any other new resource.
    let announced: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE topic = $1 AND event_type = 'resource.created'
            AND data->>'id' = $2",
    )
    .bind(format!("resources:{team}"))
    .bind(&site)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(announced, 1, "the site's resource.created event");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE target = $1 AND action = 'resource.created'",
    )
    .bind(&site)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 1, "the site's audit entry");
    let (status, list) = alice
        .call(Method::GET, &format!("/v1/resources/{site}/releases"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [releases[1].as_str(), releases[0].as_str()]);
    assert_eq!(
        list[0]["workload"]["render"]["render_id"], deployed[1]["renderId"],
        "the release names the render"
    );
    assert_eq!(list[0]["source"]["deployment_id"], deployed[1]["id"]);
    assert!(
        list[0]["workload_hash"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    // `ready` is visible before the reporter moves the pointer: wait for the current release.
    let mut current = serde_json::Value::Null;
    for _ in 0..super::looks(20) {
        let (_, one) = alice
            .call(Method::GET, &format!("/v1/resources/{site}"), None)
            .await;
        current = one["current_release_id"].clone();
        if current == releases[1].as_str() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(current, releases[1].as_str());

    // Rolling back moves the current release to the older one and creates none.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollback",
            Some(json!({ "project": slug })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, one) = alice
        .call(Method::GET, &format!("/v1/resources/{site}"), None)
        .await;
    assert_eq!(one["current_release_id"], releases[0].as_str(), "{one}");
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_resources.releases WHERE resource_id = $1")
            .bind(&site)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(count, 2, "a rollback creates no release");
    let (status, rel) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/releases/{}", releases[0]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rel}");
    assert_eq!(rel["current"], true);

    // A-H01-5: a release row cannot change; the control changes a resource row the same way.
    let update = sqlx::query("UPDATE p_resources.releases SET reason = 'edited' WHERE id = $1")
        .bind(&releases[0])
        .execute(pool)
        .await;
    assert!(
        update
            .as_ref()
            .is_err_and(|e| e.to_string().contains("immutable")),
        "{update:?}"
    );
    let delete = sqlx::query("DELETE FROM p_resources.releases WHERE id = $1")
        .bind(&releases[0])
        .execute(pool)
        .await;
    assert!(
        delete.is_err(),
        "a release is not deleted outside retention"
    );
    let control = sqlx::query("UPDATE p_resources.resources SET updated_at = now() WHERE id = $1")
        .bind(&site)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        control.rows_affected(),
        1,
        "the same statement shape works on a resource"
    );
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('p_resources.release_delete', 'allow', true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    let pruned = sqlx::query("DELETE FROM p_resources.releases WHERE id = $1")
        .bind(&releases[0])
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        pruned.rows_affected(),
        1,
        "retention's declared delete goes through"
    );
    tx.rollback().await.unwrap();

    // The id lookup knows releases, for readers of the workspace only.
    let resolvers = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::ObjectResolvers>()
        .unwrap();
    let found = resolvers
        .resolve(
            &principal_of(pool, &team).await,
            team.parse().unwrap(),
            &releases[0],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.kind, "release");

    // A-H01-7: the secret value is in no release, resource, archive, event or audit row.
    let holding = |sql: &'static str| {
        let needle = secret_value.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .bind(needle)
                .fetch_one(pool)
                .await
                .unwrap()
        }
    };

    assert_eq!(holding(IN_RESOURCES).await, 0);
    assert_eq!(holding(IN_EVENTS).await, 0);
    // Known-good control: a value planted in a resource's spec is found.
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": slug, "environment": "development", "kind": "app", "name": "planted",
                         "spec": { "image": "ghcr.io/acme/shop:1.4", "env": { "LEAK": secret_value } } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(holding(IN_RESOURCES).await, 1, "the search can fail");
}

/// Decision 17 (Q-H01-4): retention keeps the newest 50 releases of a resource and its current
/// one, and `keep_set` names exactly the kept images.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_keeps_fifty_and_the_current_release() {
    use ever_one_deploy_api::workload::Workload;
    use ever_one_resources_api::slots::{KeepScope, NewRelease, ReleaseSource, ReleaseTarget};

    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app", "name": "web",
                         "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();
    let digest = |i: usize| format!("sha256:{i:064x}");
    let mut made = Vec::new();
    for i in 0..53 {
        let workload: Workload = serde_json::from_value(json!({ "processes": [{ "name": "web",
            "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": digest(i) } }] }))
        .unwrap();
        let created = releases
            .create(NewRelease {
                target: ReleaseTarget::Resource(web.clone()),
                workload,
                config_hash: format!("sha256:{i:064x}"),
                source: ReleaseSource::default(),
                reason: Some("test".into()),
                created_by: None,
            })
            .await
            .unwrap();
        made.push(created.id);
    }
    // A workload that is not valid is refused (no digest).
    let bad: Workload = serde_json::from_value(json!({ "processes": [{ "name": "web",
        "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": "latest" } }] }))
    .unwrap();
    assert!(
        releases
            .create(NewRelease {
                target: ReleaseTarget::Resource(web.clone()),
                workload: bad,
                config_hash: String::new(),
                source: ReleaseSource::default(),
                reason: None,
                created_by: None,
            })
            .await
            .is_err()
    );
    // The oldest is current: it stays though it is past the newest 50.
    releases.set_current(&made[0]).await.unwrap();
    run_job(&app, "resources.releases_prune").await;
    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM p_resources.releases WHERE resource_id = $1 ORDER BY created_at, id",
    )
    .bind(&web)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(kept.len(), 51, "{kept:?}");
    assert_eq!(kept[0], made[0], "the current one");
    assert_eq!(&kept[1..], &made[3..], "the newest 50");
    let images = releases
        .keep_set(KeepScope::Resource(web.clone()))
        .await
        .unwrap();
    assert_eq!(images.len(), 51);
    assert!(images.contains(&format!("ghcr.io/acme/shop@{}", digest(0))));
    assert!(
        !images.contains(&format!("ghcr.io/acme/shop@{}", digest(1))),
        "pruned"
    );
}

/// The version 2 example manifest the apps plugin's tests use.
fn shop_manifest() -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../plugins/apps/fixtures/v2/shop.app.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// What an import changed, without the ids an applied create adds.
fn steps(plan: &serde_json::Value) -> Vec<serde_json::Value> {
    plan["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            json!({ "environment": s["environment"], "kind": s["kind"], "name": s["name"],
                    "action": s["action"], "changes": s.get("changes").cloned().unwrap_or(json!([])) })
        })
        .collect()
}

/// The project's rows and the workspace's events, counted (a plan must leave both alone).
async fn footprint(pool: &sqlx::PgPool, workspace: &str, project_id: &str) -> (i64, i64, i64, i64) {
    let count = |sql: &'static str, bind: String| async move {
        sqlx::query_scalar::<_, i64>(sql)
            .bind(bind)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    (
        count("SELECT count(*) FROM p_resources.resources WHERE project_id = $1", project_id.to_owned()).await,
        count("SELECT COALESCE(sum(generation), 0)::bigint FROM p_resources.resources WHERE project_id = $1", project_id.to_owned()).await,
        count("SELECT count(*) FROM p_resources.environments WHERE project_id = $1", project_id.to_owned()).await,
        count("SELECT count(*) FROM one_outbox WHERE topic = $1", format!("resources:{workspace}")).await,
    )
}

/// One of a few changes a person makes to a manifest, chosen by `seed`.
fn mutated(doc: &serde_json::Value, seed: u64) -> serde_json::Value {
    let mut d = doc.clone();
    match seed % 6 {
        0 => d["processes"][0]["replicas"]["prod"] = json!(5),
        1 => d["env"]["all"]["NEW_FLAG"] = json!("on"),
        2 => {
            d.as_object_mut().unwrap().remove("jobs");
        }
        3 => d["processes"].as_array_mut().unwrap().push(json!({
            "name": "admin", "image": "shop", "ports": [{ "name": "http", "port": 9090 }],
            "replicas": { "dev": 1, "stage": 1, "prod": 1 },
            "resources": { "requests": { "cpu": "50m", "memory": "64Mi" }, "limits": { "cpu": "250m", "memory": "128Mi" } }
        })),
        4 => d["images"]["shop"] = json!("registry.example.com/acme/shop-v2"),
        _ => d["volumes"][0]["size_mib"] = json!(20480),
    }
    d
}

/// A-H01-8 (end to end): a version 2 manifest imports as resources (one app per process group,
/// volumes, jobs, databases, per environment) and exports back to the same document.
/// A-H01-12: `import --plan` reports exactly what the following import does and writes nothing,
/// over mutated manifests; the manifest's resources it no longer declares are listed, deleted only
/// with `prune` and a confirmation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manifests_import_plan_and_export() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, team) = owner(&app, &tag).await;
    let shop = shop_manifest();
    let import = |slug: &str, doc: &serde_json::Value, plan: bool| json!({ "project": slug, "manifest": doc, "plan": plan });

    // The round trip.
    let slug = create_app(&mut alice, &tag).await;
    let (status, applied) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(import(&slug, &shop, false)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["applied"], true);
    assert_eq!(
        applied["environments"],
        json!(["staging", "qa"]),
        "{applied}"
    );
    assert_eq!(
        applied["summary"]["create"], 20,
        "5 resources in 4 environments: {applied}"
    );
    let (_, prod) = alice
        .call(
            Method::GET,
            &format!("/v1/resources?project={slug}&environment=production"),
            None,
        )
        .await;
    assert_eq!(names(&prod), ["db", "nightly", "shop", "uploads", "worker"]);
    let (status, back) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/export?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{back}");
    assert_eq!(back, shop, "export gives the imported document back");
    // A second import of the same document changes nothing.
    let (_, again) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(import(&slug, &shop, true)),
        )
        .await;
    assert_eq!(again["summary"]["unchanged"], 20, "{again}");
    // A manifest a kind refuses is refused whole, and an unknown document is not read.
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(import(&slug, &json!({ "hello": "world" }), true)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The plan is the import, over mutated manifests.
    let project_id: String = sqlx::query_scalar(
        "SELECT id FROM p_projects.projects WHERE workspace_id = $1 AND slug = $2",
    )
    .bind(&team)
    .bind(&slug)
    .fetch_one(pool)
    .await
    .unwrap();
    let mut current = shop.clone();
    for seed in 0..6 {
        let next = mutated(&current, seed);
        let before = footprint(pool, &team, &project_id).await;
        let (status, plan) = alice
            .call(
                Method::POST,
                "/v1/resources/import",
                Some(import(&slug, &next, true)),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "seed {seed}: {plan}");
        assert_eq!(plan["applied"], false);
        assert_eq!(
            footprint(pool, &team, &project_id).await,
            before,
            "seed {seed}: a plan writes nothing"
        );
        let (status, did) = alice
            .call(
                Method::POST,
                "/v1/resources/import",
                Some(import(&slug, &next, false)),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "seed {seed}: {did}");
        assert_eq!(
            steps(&did),
            steps(&plan),
            "seed {seed}: the import did what the plan said"
        );
        assert_eq!(did["missing"], plan["missing"], "seed {seed}");
        let changed = plan["summary"]["create"].as_i64().unwrap()
            + plan["summary"]["update"].as_i64().unwrap();
        assert!(changed > 0 || seed == 2, "seed {seed}: {plan}");
        // Nothing is left to do.
        let (_, settled) = alice
            .call(
                Method::POST,
                "/v1/resources/import",
                Some(import(&slug, &next, true)),
            )
            .await;
        assert_eq!(settled["summary"]["create"], 0, "seed {seed}: {settled}");
        assert_eq!(settled["summary"]["update"], 0, "seed {seed}: {settled}");
        current = next;
    }

    // Seed 2 dropped the job: it is listed, never deleted, until prune is confirmed.
    let (_, plan) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(import(&slug, &current, true)),
        )
        .await;
    let missing: Vec<&str> = plan["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        missing,
        ["nightly", "nightly", "nightly", "nightly"],
        "{plan}"
    );
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(json!({ "project": slug, "manifest": current, "prune": true })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "prune needs a confirmation: {body}"
    );
    let (status, pruned) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(json!({ "project": slug, "manifest": current, "prune": true, "confirm": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pruned}");
    assert!(
        pruned["missing"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["deleted"] == true)
    );
    let (_, left) = alice
        .call(
            Method::GET,
            &format!("/v1/resources?project={slug}&kind=job"),
            None,
        )
        .await;
    assert!(names(&left).is_empty(), "{left}");
}

/// The project id behind a slug of a workspace.
async fn project_id_of(pool: &sqlx::PgPool, workspace: &str, slug: &str) -> String {
    sqlx::query_scalar("SELECT id FROM p_projects.projects WHERE workspace_id = $1 AND slug = $2")
        .bind(workspace)
        .bind(slug)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// An import runs with `resources:write`, but what it does beyond writing needs the token that
/// action needs on its own surface: creating environments `resources:environments`, pruning
/// `resources:delete`. A member (who holds write, not those two) plans anything and applies an
/// import that only writes; one that would do more is refused before anything is written. The
/// action is destructive (it can delete), so the assistant asks first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_needs_the_tokens_of_what_it_does() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, team) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let project_id = project_id_of(pool, &team, &slug).await;
    let shop = shop_manifest();
    let import = |doc: &serde_json::Value, extra: serde_json::Value| {
        let mut body = json!({ "project": slug, "manifest": doc });
        if let (Some(map), serde_json::Value::Object(more)) = (body.as_object_mut(), extra) {
            map.extend(more);
        }
        body
    };
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(import(&shop, json!({}))),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut bob = super::join(&app, &mut alice, &super::unique("bob"), "member").await;

    // Known-good controls: a member writes (an import that changes nothing new is applied), and
    // holds neither delete nor environment management on their own routes.
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(import(&shop, json!({}))),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a member's import that writes: {body}"
    );
    assert_eq!(body["summary"]["unchanged"], 20, "{body}");
    let (_, prod) = bob
        .call(
            Method::GET,
            &format!("/v1/resources?project={slug}&environment=production&kind=job"),
            None,
        )
        .await;
    let nightly = prod[0]["id"].as_str().unwrap().to_owned();
    let (status, _) = bob
        .call(Method::DELETE, &format!("/v1/resources/{nightly}"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a member does not delete");
    let (status, _) = bob
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": slug, "name": "uat" })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a member does not manage environments"
    );

    // A new environment: planned, not applied.
    let mut more = shop.clone();
    more["env"]["uat"] = json!({ "SHOP_LOG": "info" });
    let before = footprint(pool, &team, &project_id).await;
    let (status, plan) = bob
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(import(&more, json!({ "plan": true }))),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["environments"], json!(["uat"]), "{plan}");
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(import(&more, json!({}))),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        footprint(pool, &team, &project_id).await,
        before,
        "nothing was written"
    );

    // Pruning: planned, not applied.
    let mut fewer = shop.clone();
    fewer.as_object_mut().unwrap().remove("jobs");
    let (status, plan) = bob
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(import(&fewer, json!({ "plan": true, "prune": true }))),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["missing"].as_array().unwrap().len(), 4, "{plan}");
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(import(&fewer, json!({ "prune": true, "confirm": true }))),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        footprint(pool, &team, &project_id).await,
        before,
        "nothing was deleted"
    );
    // The owner holds both: the same requests go through.
    for doc in [&more, &fewer] {
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/resources/import",
                Some(import(doc, json!({ "prune": true, "confirm": true }))),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (_, jobs) = alice
        .call(
            Method::GET,
            &format!("/v1/resources?project={slug}&kind=job"),
            None,
        )
        .await;
    assert!(names(&jobs).is_empty(), "{jobs}");

    // The assistant asks before an import (it can delete); MCP says so too.
    let import_action = app
        .assembled
        .state
        .actions
        .all()
        .into_iter()
        .find(|a| a.name() == "resources.import")
        .unwrap();
    assert!(import_action.destructive());
}

/// An app project has no registry entry (decision 3). The team's registry sync skips it (an entry
/// without a repository is not valid), an update writes no entry for it, and it cannot be
/// re-pointed at a repository. A Zero project's entry is still written (the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_projects_stay_out_of_the_zero_registry() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(&app, &tag).await;
    let registry = format!("reg-{tag}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/projects/registry",
            Some(json!({ "provider": "fake", "repo": registry, "create": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let zero = format!("zero-{tag}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": zero, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let slug = create_app(&mut alice, &tag).await;
    let entry = |slug: String| {
        let (app, registry) = (&app, registry.clone());
        async move { super::fake_file(app, &registry, &format!("projects/{slug}.yml")).await }
    };
    assert!(entry(zero.clone()).await.is_some(), "the control's entry");
    assert!(entry(slug.clone()).await.is_none());

    let (status, body) = alice
        .call(Method::POST, "/v1/projects/registry/sync", Some(json!({})))
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the sync passes over app projects: {body}"
    );
    assert!(
        entry(slug.clone()).await.is_none(),
        "no entry for the app project"
    );
    assert!(entry(zero.clone()).await.is_some());

    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/projects/{slug}"),
            Some(json!({ "visibility": "public" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        entry(slug.clone()).await.is_none(),
        "an update writes no entry for an app project"
    );

    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/projects/{slug}/repoint"),
            Some(json!({ "repo_url": format!("fake-user/{zero}") })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains("app project"),
        "refused as an app project: {body}"
    );
}

/// An import of a Zero project reads the environments Git names first (as the environments list
/// does), so an environment `ever.yml` already holds but the mirror has not caught up with is not
/// created twice (otherwise the import would answer `409 name-taken`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zero_import_follows_ever_yml() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(&app, &tag).await;
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("zimp-{tag}"), "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, qa) = alice
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": slug, "name": "qa" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{qa}");
    // Git names `qa`; its mirrored row is not there yet.
    sqlx::query("DELETE FROM p_resources.environments WHERE id = $1")
        .bind(qa["id"].as_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
    let (status, applied) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(json!({ "project": slug, "manifest": shop_manifest() })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["environments"], json!(["staging"]), "{applied}");
    assert_eq!(applied["summary"]["create"], 20, "{applied}");
}

/// Spec 026 / H05 decisions 17-18, A-H05-8: a Compose file imports as one stack, planned with its
/// report (what the stack does not take, never dropped silently), then applied; the same file
/// again changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compose_file_imports_as_a_stack_with_its_report() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _team) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let compose = "name: shop
services:
  web:
    image: ghcr.io/acme/shop:1.4
    ports:
      - \"8080:8080\"
    depends_on:
      db:
        condition: service_healthy
    container_name: shop-web
  db:
    image: postgres:16
    volumes:
      - pg:/var/lib/postgresql/data
volumes:
  pg:
";
    let body = |plan: bool| json!({ "project": slug, "manifest": compose, "plan": plan });

    let (status, plan) = alice
        .call(Method::POST, "/v1/resources/import", Some(body(true)))
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["format"], "compose", "{plan}");
    assert_eq!(
        (
            &plan["resources"][0]["kind"],
            &plan["resources"][0]["name"],
            &plan["resources"][0]["action"]
        ),
        (&json!("stack"), &json!("shop"), &json!("create")),
        "{plan}"
    );
    let notes: Vec<&str> = plan["notes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(
        notes.iter().any(|n| n.starts_with("services.web.ports"))
            && notes
                .iter()
                .any(|n| n.starts_with("services.web.container_name")),
        "{notes:?}"
    );

    let (status, applied) = alice
        .call(Method::POST, "/v1/resources/import", Some(body(false)))
        .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let id = applied["resources"][0]["id"].as_str().unwrap().to_owned();
    let (_, stack) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(stack["kind"], "stack", "{stack}");
    let processes = stack["spec"]["processes"].as_array().unwrap();
    assert_eq!(processes[0]["name"], "web");
    assert_eq!(processes[0]["depends_on"], json!({ "db": "healthy" }));
    assert_eq!(processes[1]["image"], "docker.io/library/postgres:16");
    assert_eq!(stack["spec"]["volumes"], json!([{ "name": "pg" }]));

    let (_, again) = alice
        .call(Method::POST, "/v1/resources/import", Some(body(false)))
        .await;
    assert_eq!(again["resources"][0]["action"], "unchanged", "{again}");

    // `environment` (`--env`) puts a Compose file's stack elsewhere; a manifest that names its
    // environments refuses it.
    let (status, staging) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(json!({ "project": slug, "manifest": compose, "plan": true, "environment": "staging" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{staging}");
    assert_eq!(staging["environments"], json!(["staging"]), "{staging}");
    assert_eq!(
        staging["resources"][0]["environment"], "staging",
        "{staging}"
    );
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/resources/import",
            Some(json!({
                "project": slug, "plan": true, "environment": "staging",
                "manifest": { "schema_version": 2, "processes": [] },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused["detail"]
            .as_str()
            .is_some_and(|d| d.contains("environment-named")),
        "{refused}"
    );
}

// ── Spec 022 / H01, Q-H01-9: what a project or an environment still holds when it is deleted ───

/// The same signed-in session, for a second request made at the same moment.
fn twin(c: &super::Client) -> super::Client {
    super::Client {
        router: c.router.clone(),
        cookies: c.cookies.clone(),
        bearer: c.bearer.clone(),
        csrf: c.csrf,
        ip: c.ip.clone(),
    }
}

/// The same signed-in session on another server process of the installation (`replica`: its own
/// connection pools), so that one side of a race never waits for a connection the other holds
/// (CI's `e2e-roles` job gives each plugin a pool of one).
fn on(replica: &super::App, c: &super::Client) -> super::Client {
    super::Client {
        router: replica.assembled.router.clone(),
        ..twin(c)
    }
}

/// A resource of kind `app` named `name` in `environment` of `slug`.
fn an_app(slug: &str, environment: &str, name: &str) -> serde_json::Value {
    json!({ "project": slug, "environment": environment, "kind": "app", "name": name,
            "spec": { "image": "ghcr.io/acme/shop:1.4" } })
}

/// An environment of `slug` by name: its id, and its workspace's and project's ids as stored.
async fn env_of(
    alice: &mut super::Client,
    pool: &sqlx::PgPool,
    slug: &str,
    name: &str,
) -> (String, String, String) {
    let (status, envs) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{envs}");
    let id = envs
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name)
        .and_then(|e| e["id"].as_str())
        .unwrap_or_else(|| panic!("`{name}` in {envs}"))
        .to_owned();
    let (workspace, project): (String, String) = sqlx::query_as(
        "SELECT workspace_id, project_id FROM p_resources.environments WHERE id = $1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    (id, workspace, project)
}

/// A transaction of the test's own, standing in for one side: it and its backend's id.
async fn own_tx(pool: &sqlx::PgPool) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let mut tx = pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    (tx, pid)
}

/// Holds, uncommitted, a resource row named `name` in an environment: a request that makes a
/// resource of that name waits in its insert, inside its own transaction (with everything it
/// holds by then), until this transaction ends. Rolled back, the request goes on and makes its own.
async fn hold_the_name(
    pool: &sqlx::PgPool,
    (environment, workspace, project): &(String, String, String),
    name: &str,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let (mut tx, pid) = own_tx(pool).await;
    sqlx::query(
        "INSERT INTO p_resources.resources
             (id, workspace_id, project_id, environment_id, kind, name, spec)
         VALUES ($1, $2, $3, $4, 'app', $5, '{}')",
    )
    .bind(format!("res_{}", ulid::Ulid::new()))
    .bind(workspace)
    .bind(project)
    .bind(environment)
    .bind(name)
    .execute(&mut *tx)
    .await
    .unwrap();
    (tx, pid)
}

/// Waits (20 s at most) until a backend that is none of `holders` waits for a lock one of them
/// holds, and answers it; `None` when `request` ended first (it never waited).
async fn waits_for<T>(
    pool: &sqlx::PgPool,
    holders: &[i32],
    request: &tokio::task::JoinHandle<T>,
) -> Option<i32> {
    first_waiting(
        pool,
        "SELECT pid FROM pg_stat_activity
          WHERE pg_blocking_pids(pid) && $1::int4[] AND NOT pid = ANY($1::int4[]) ORDER BY pid",
        holders.to_vec(),
        request,
    )
    .await
}

/// Waits (20 s at most) until a backend waits for the advisory lock that orders `project`'s
/// deletion with the resources made in it (the resources plugin's `store::project_lock`: shared
/// for a new resource, exclusive while the project is held for its deletion), and answers it;
/// `None` when `request` ended first.
async fn waits_on_project<T>(
    pool: &sqlx::PgPool,
    project: &str,
    request: &tokio::task::JoinHandle<T>,
) -> Option<i32> {
    // A bigint advisory key shows as its high half in `classid` and its low half in `objid`.
    first_waiting(
        pool,
        "SELECT pid FROM pg_locks
          WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1
            AND ((classid::int8 << 32) | objid::int8) = hashtextextended($1, 0) ORDER BY pid",
        format!("resources.project:{project}"),
        request,
    )
    .await
}

/// Polls `query` (one bound value) until it answers a backend, or `request` ends.
async fn first_waiting<T, V>(
    pool: &sqlx::PgPool,
    query: &'static str,
    value: V,
    request: &tokio::task::JoinHandle<T>,
) -> Option<i32>
where
    V: for<'q> sqlx::Encode<'q, sqlx::Postgres>
        + sqlx::Type<sqlx::Postgres>
        + Clone
        + Send
        + 'static,
{
    let deadline = tokio::time::Instant::now() + super::GIVE_UP;
    while tokio::time::Instant::now() < deadline {
        let waiting: Vec<i32> = sqlx::query_scalar(query)
            .bind(value.clone())
            .fetch_all(pool)
            .await
            .unwrap();
        if let Some(first) = waiting.first() {
            return Some(*first);
        }
        if request.is_finished() {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("nothing waited in 20 s: {query}");
}

/// Makes [`an_app`]: its id.
async fn made_app(alice: &mut super::Client, slug: &str, environment: &str, name: &str) -> String {
    let (status, r) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(an_app(slug, environment, name)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{r}");
    r["id"].as_str().unwrap().to_owned()
}

/// Live resources of a project, as stored.
async fn live_in(pool: &sqlx::PgPool, project: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_resources.resources WHERE project_id = $1 AND deleted_at IS NULL",
    )
    .bind(project)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Item 1: a project that still holds live resources is not deleted, through REST, `/v1/actions`
/// (`ever-one call`) and MCP alike: 409 `not-empty` with how many of each kind and never a name,
/// and nothing goes. Once they are deleted (their tombstones stay) the project goes, and a
/// tombstone of it is not restored (the restore's scope finds no project: 404, as before; the
/// restore that starts while the project is being deleted is the race test's (3)). Control: a
/// project that never held anything goes at once, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_that_holds_resources_is_not_deleted_and_an_empty_one_is() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let (_, _, project_id) = env_of(&mut alice, pool, &slug, "development").await;
    let mut made = Vec::new();
    for (kind, name, spec) in [
        (
            "app",
            "hidden-web",
            json!({ "image": "ghcr.io/acme/shop:1.4" }),
        ),
        (
            "app",
            "hidden-api",
            json!({ "image": "ghcr.io/acme/shop:1.4" }),
        ),
        (
            "database",
            "hidden-db",
            json!({ "engine": "postgres", "version": "17" }),
        ),
    ] {
        let (status, r) = alice
            .call(
                Method::POST,
                "/v1/resources",
                Some(
                    json!({ "project": slug, "environment": "development", "kind": kind,
                             "name": name, "spec": spec }),
                ),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{r}");
        made.push(r["id"].as_str().unwrap().to_owned());
    }
    let said = format!("not-empty: `{slug}` still holds 3 resources (2 app, 1 database)");
    let refused = |what: &str, body: &serde_json::Value| {
        let text = body.to_string();
        assert!(text.contains(&said), "{what}: {body}");
        assert!(
            !text.contains("hidden-"),
            "{what} names no resource: {body}"
        );
    };

    let delete = format!("/v1/projects/{slug}?confirm={slug}");
    let (status, body) = alice.call(Method::DELETE, &delete, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    refused("REST", &body);
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/actions/projects.delete",
            Some(json!({ "input": { "slug": slug, "confirm": slug } })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    refused("an action", &body);
    let (_, body) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "projects__delete", "arguments": { "slug": slug, "confirm": slug } } }),
            ),
        )
        .await;
    assert_eq!(body["result"]["isError"], true, "{body}");
    refused("MCP", &body);
    let (status, body) = alice
        .call(Method::GET, &format!("/v1/projects/{slug}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "the project stays: {body}");
    assert_eq!(live_in(pool, &project_id).await, 3, "and all it holds");

    // Deleted, the resources are tombstones, which do not hold the project.
    for id in &made {
        let (status, body) = alice
            .call(Method::DELETE, &format!("/v1/resources/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = alice.call(Method::DELETE, &delete, None).await;
    assert!(status.is_success(), "{status} {body}");
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/projects/{slug}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{}/restore", made[0]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["detail"], "project", "{body}");
    assert_eq!(live_in(pool, &project_id).await, 0, "nothing came back");

    // Control: a project that never held anything goes, as before.
    let empty = create_app(&mut alice, &format!("{tag}e")).await;
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/projects/{empty}?confirm={empty}"),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
}

/// Item 1, the resource first, with real requests on two server processes: a resource's transaction
/// is under way (paused in its insert by an uncommitted row of the same name) when the project's
/// deletion starts. The deletion waits for it, then counts it (409 `not-empty`), and the project
/// and the resource stay. Otherwise the deletion would go through at once and leave the resource
/// live in a project that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resource_being_made_when_its_project_is_deleted_is_counted() {
    let Some(replica) = app().await else { return };
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let env = env_of(&mut alice, pool, &slug, "development").await;
    let (pause, paused) = hold_the_name(pool, &env, "racer").await;
    let mut maker = twin(&alice);
    let body = an_app(&slug, "development", "racer");
    let made =
        tokio::spawn(async move { maker.call(Method::POST, "/v1/resources", Some(body)).await });
    let Some(maker_pid) = waits_for(pool, &[paused], &made).await else {
        panic!(
            "the creation did not reach its insert: {:?}",
            made.await.unwrap()
        );
    };
    let mut remover = on(&replica, &alice);
    let path = format!("/v1/projects/{slug}?confirm={slug}");
    let deleted = tokio::spawn(async move { remover.call(Method::DELETE, &path, None).await });
    if waits_for(pool, &[paused, maker_pid], &deleted)
        .await
        .is_none()
    {
        let (status, body) = deleted.await.unwrap();
        pause.rollback().await.unwrap();
        panic!("the deletion did not wait for the resource being made: {status} {body}");
    }
    pause.rollback().await.unwrap();
    let (status, body) = made.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = deleted.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body.to_string().contains(&format!(
            "not-empty: `{slug}` still holds 1 resource (1 app)"
        )),
        "{body}"
    );
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/projects/{slug}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "the project stays");
    assert_eq!(live_in(pool, &env.2).await, 1, "with its resource");
}

/// The deletion first: a project's deletion is under way (paused in its delete: the test holds
/// the project's row) when a resource of it is asked for on another server process, made new or
/// (`restore`) brought back from a tombstone (tombstones do not hold a project). It waits for the
/// deletion, then finds the project gone (409 `project-deleted`), and nothing is live in it.
async fn asked_for_while_its_project_is_deleted(restore: bool) {
    let Some(replica) = app().await else { return };
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let (_, _, project_id) = env_of(&mut alice, pool, &slug, "development").await;
    let tombstone = if restore {
        let id = made_app(&mut alice, &slug, "development", "gone").await;
        let (status, body) = alice
            .call(Method::DELETE, &format!("/v1/resources/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        Some(id)
    } else {
        None
    };
    let (mut hold, holder) = own_tx(pool).await;
    sqlx::query("SELECT 1 FROM p_projects.projects WHERE id = $1 FOR UPDATE")
        .bind(&project_id)
        .execute(&mut *hold)
        .await
        .unwrap();
    let mut remover = twin(&alice);
    let path = format!("/v1/projects/{slug}?confirm={slug}");
    let deleted = tokio::spawn(async move { remover.call(Method::DELETE, &path, None).await });
    if waits_for(pool, &[holder], &deleted).await.is_none() {
        let (status, body) = deleted.await.unwrap();
        hold.rollback().await.unwrap();
        panic!("the deletion did not reach the project's row: {status} {body}");
    }
    let mut maker = on(&replica, &alice);
    let made = if let Some(id) = &tombstone {
        let path = format!("/v1/resources/{id}/restore");
        tokio::spawn(async move { maker.call(Method::POST, &path, None).await })
    } else {
        let body = an_app(&slug, "development", "late");
        tokio::spawn(async move { maker.call(Method::POST, "/v1/resources", Some(body)).await })
    };
    if waits_on_project(pool, &project_id, &made).await.is_none() {
        let (status, body) = made.await.unwrap();
        hold.rollback().await.unwrap();
        panic!("the resource did not wait for the deletion under way: {status} {body}");
    }
    hold.rollback().await.unwrap();
    let (status, body) = deleted.await.unwrap();
    assert!(status.is_success(), "{status} {body}");
    let (status, body) = made.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("project-deleted"), "{body}");
    assert_eq!(
        live_in(pool, &project_id).await,
        0,
        "nothing is live in the deleted project"
    );
}

/// Items 1 and 3, the deletion first, a new resource: [`asked_for_while_its_project_is_deleted`].
/// Otherwise the resource would be made at once, live in the project about to go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resource_asked_for_while_its_project_is_deleted_is_refused() {
    asked_for_while_its_project_is_deleted(false).await;
}

/// Items 1 and 3, the deletion first, a restore: [`asked_for_while_its_project_is_deleted`]. A
/// restore that asked only for the environment (which stays when a project goes) would bring the
/// resource back live in the project about to go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restore_asked_for_while_its_project_is_deleted_is_refused() {
    asked_for_while_its_project_is_deleted(true).await;
}

/// An app project with a custom environment `name`: the signed-in owner, the project's slug and
/// the environment as [`env_of`] says it.
async fn with_custom(
    app: &super::App,
    name: &str,
) -> (super::Client, String, (String, String, String)) {
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let (status, env) = alice
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": slug, "name": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{env}");
    let env = env_of(&mut alice, app.inspect(), &slug, name).await;
    (alice, slug, env)
}

/// Item 2, the resource first: a resource's transaction is under way (paused in its insert) when
/// its custom environment is deleted on another server process. The deletion counts again inside
/// its own transaction, under the environment's row, which the creation holds, so it waits and then
/// counts it (409 `not-empty`). A count made once outside its transaction would delete the
/// environment from under the resource.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resource_being_made_when_its_environment_is_deleted_is_counted() {
    let Some(replica) = app().await else { return };
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, slug, staging) = with_custom(&app, "staging").await;
    let (pause, paused) = hold_the_name(pool, &staging, "racer").await;
    let mut maker = twin(&alice);
    let body = an_app(&slug, "staging", "racer");
    let made =
        tokio::spawn(async move { maker.call(Method::POST, "/v1/resources", Some(body)).await });
    let Some(maker_pid) = waits_for(pool, &[paused], &made).await else {
        panic!(
            "the creation did not reach its insert: {:?}",
            made.await.unwrap()
        );
    };
    let mut remover = on(&replica, &alice);
    let path = format!("/v1/resources/environments/{}", staging.0);
    let deleted = tokio::spawn(async move { remover.call(Method::DELETE, &path, None).await });
    // The row is held by the creation and by the test's paused row (its key is the
    // environment's): the deletion waits for one, then the other.
    if waits_for(pool, &[paused, maker_pid], &deleted)
        .await
        .is_none()
    {
        let (status, body) = deleted.await.unwrap();
        pause.rollback().await.unwrap();
        panic!("the deletion did not wait for the resource being made: {status} {body}");
    }
    pause.rollback().await.unwrap();
    let (status, body) = made.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = deleted.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body.to_string()
            .contains("not-empty: `staging` still holds 1 resource(s)"),
        "{body}"
    );
    let (status, _) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/environments/{}", staging.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "the environment stays");
}

/// Item 3, the deletion first: a custom environment's real deletion (`DELETE
/// /v1/resources/environments/{id}`, on another server process) is under way when a resource is
/// asked for in it. The deletion is paused inside its transaction, after it has locked the row,
/// counted nothing and marked it deleted: the test holds the counter row of the workspace's
/// resources topic, which the deletion's event needs next. The creation waits for the deletion's
/// row lock, then finds the environment deleted (409 `environment-deleted`), and nothing is made.
/// Otherwise the creation would make it in the deleted environment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resource_asked_for_while_its_environment_is_deleted_is_refused() {
    let Some(replica) = app().await else { return };
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (alice, slug, qa) = with_custom(&app, "qa").await;
    // The environment's creation published on this topic, so its counter row is there.
    let (mut pause, paused) = own_tx(pool).await;
    let held: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM one_topic_seq WHERE topic = $1 FOR UPDATE")
            .bind(format!("resources:{}", qa.1))
            .fetch_optional(&mut *pause)
            .await
            .unwrap();
    assert_eq!(held, Some(1), "the counter row of `resources:{}`", qa.1);
    let mut remover = on(&replica, &alice);
    let path = format!("/v1/resources/environments/{}", qa.0);
    let deleted = tokio::spawn(async move { remover.call(Method::DELETE, &path, None).await });
    let Some(deleting) = waits_for(pool, &[paused], &deleted).await else {
        let (status, body) = deleted.await.unwrap();
        pause.rollback().await.unwrap();
        panic!("the deletion did not reach its event: {status} {body}");
    };
    let mut maker = twin(&alice);
    let body = an_app(&slug, "qa", "late");
    let made =
        tokio::spawn(async move { maker.call(Method::POST, "/v1/resources", Some(body)).await });
    if waits_for(pool, &[deleting], &made).await.is_none() {
        let (status, body) = made.await.unwrap();
        pause.rollback().await.unwrap();
        panic!("the creation did not wait for the deletion under way: {status} {body}");
    }
    pause.rollback().await.unwrap();
    let (status, body) = deleted.await.unwrap();
    assert_eq!(status, StatusCode::OK, "the deletion goes through: {body}");
    let (status, body) = made.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body.to_string()
            .contains("environment-deleted: `qa` was deleted"),
        "{body}"
    );
    let in_qa: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_resources.resources WHERE environment_id = $1 AND deleted_at IS NULL",
    )
    .bind(&qa.0)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(in_qa, 0, "nothing was made in the deleted environment");
}

/// The composition gives the projects plugin the registry of what projects hold, and the resource
/// model registers in it. A registry nobody fills answers "holds nothing", so without the
/// registration a project would be deleted whatever it holds; without the registry the projects
/// plugin now refuses to start (the app is not assembled).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_composition_registers_the_resource_model_as_what_projects_hold() {
    let Some(app) = app().await else { return };
    let holders = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("projects"))
        .get::<ever_one_project_registry_api::ProjectHolders>()
        .expect("the projects plugin's registry of what projects hold");
    assert_eq!(
        holders.len(),
        1,
        "the resource model is registered, and only it"
    );
}

/// The orphan report of `docs/platform/resources.md`, as written there.
fn orphan_report() -> &'static str {
    const DOC: &str = include_str!("../../../../docs/platform/resources.md");
    let start = DOC
        .find("-- orphaned resources")
        .expect("the orphan report in docs/platform/resources.md");
    let end = DOC[start..].find("```").expect("the end of its code block");
    &DOC[start..start + end]
}

/// Item 4: the documented report lists every live resource whose project or environment is gone,
/// and only those, and runs in a read-only transaction. The orphans are made as the old paths left
/// them (a project's row removed while it held a resource; an environment marked deleted while it
/// held one). Controls: a live resource of a live project and environment, and a tombstone in a
/// gone project, are not listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_orphan_report_lists_live_resources_whose_project_or_environment_is_gone() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, team) = owner(&app, &tag).await;
    let healthy = create_app(&mut alice, &format!("{tag}h")).await;
    let gone = create_app(&mut alice, &format!("{tag}g")).await;
    let kept = create_app(&mut alice, &format!("{tag}k")).await;
    let fine = made_app(&mut alice, &healthy, "development", "fine").await;
    let stranded = made_app(&mut alice, &gone, "development", "stranded").await;
    let buried = made_app(&mut alice, &gone, "development", "buried").await;
    let (status, staging) = alice
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": kept, "name": "staging" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{staging}");
    let homeless = made_app(&mut alice, &kept, "staging", "homeless").await;
    let (status, body) = alice
        .call(Method::DELETE, &format!("/v1/resources/{buried}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (healthy_id, gone_id, kept_id) = (
        project_id_of(pool, &team, &healthy).await,
        project_id_of(pool, &team, &gone).await,
        project_id_of(pool, &team, &kept).await,
    );
    sqlx::query("DELETE FROM p_projects.projects WHERE id = $1")
        .bind(&gone_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE p_resources.environments SET deleted_at = now() WHERE id = $1")
        .bind(staging["id"].as_str().unwrap())
        .execute(pool)
        .await
        .unwrap();

    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await
        .unwrap();
    let rows = sqlx::query(orphan_report())
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    let mut listed: Vec<(String, bool, bool)> = rows
        .iter()
        .filter(|r| {
            let project: String = r.get("project_id");
            [&healthy_id, &gone_id, &kept_id].contains(&&project)
        })
        .map(|r| {
            (
                r.get("id"),
                r.get("project_gone"),
                r.get("environment_gone"),
            )
        })
        .collect();
    listed.sort();
    let mut want = vec![(stranded, true, false), (homeless, false, true)];
    want.sort();
    assert_eq!(listed, want, "only the orphans, each with what is gone");
    assert!(
        !listed.iter().any(|(id, _, _)| *id == fine || *id == buried),
        "{listed:?}"
    );
}
