//! Preview environments (spec 033 / H12) end to end on the assembled app and real Postgres.

use axum::http::{Method, StatusCode};
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_resources_api::slots::InstanceRequest;
use serde_json::{Value, json};

use super::{app, unique};

/// The `Resources` slot as the `previews` plugin reaches it.
fn slot(app: &super::App) -> ever_one_resources_api::Resources {
    app.assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("previews"))
        .get::<ever_one_resources_api::Resources>()
        .unwrap()
}

fn ids(list: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = list["resources"]
        .as_array()
        .or_else(|| list.as_array())
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap().to_owned(),
                r["ref_key"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    out.sort();
    out
}

/// A-H12-1, the model half: a per-ref instance is its template's copy in the project's `preview`
/// environment under the ref's key, made once per template and ref; a base resource of the same
/// name there does not clash. Listings and name lookups keep to base resources unless they ask; a
/// person cannot change or delete an instance directly; removing one purges it at once (its
/// definition archived), and the same ref gets a new one afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_ref_instances_are_copies_that_only_previews_change() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("previews")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Previews {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let workspace: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let create = |environment: &str| {
        json!({ "project": slug, "environment": environment, "kind": "app", "name": "web",
                "spec": { "image": "ghcr.io/acme/shop:1.4" }, "labels": { "team": "web" } })
    };
    let (status, web) = alice
        .call(Method::POST, "/v1/resources", Some(create("development")))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let template = web["id"].as_str().unwrap().to_owned();
    // A base resource of the preview environment (a shared one, decision 5) with the same name.
    let (status, shared) = alice
        .call(Method::POST, "/v1/resources", Some(create("preview")))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shared}");
    let shared = shared["id"].as_str().unwrap().to_owned();
    let (status, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    let person = Principal::Account {
        account: me["account"]["id"].as_str().unwrap().parse().unwrap(),
        session: ever_one_core::SessionId::new(),
    };
    let slot = slot(&app);
    let request =
        |base: &str, key: &str| InstanceRequest::new(workspace, person.clone(), base, key);

    let made = slot
        .create_instance(request(&template, "pr:42").disposable())
        .await
        .unwrap();
    assert_eq!(
        slot.create_instance(request(&template, "pr:42"))
            .await
            .unwrap(),
        made,
        "one instance per template and ref"
    );
    let branch = slot
        .create_instance(request(&template, "branch:feature/x"))
        .await
        .unwrap();
    assert_ne!(branch, made);

    let (status, instance) = alice
        .call(Method::GET, &format!("/v1/resources/{made}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{instance}");
    assert_eq!(instance["environment"], "preview");
    assert_eq!(instance["name"], "web");
    assert_eq!(instance["ref_key"], "pr:42");
    assert_eq!(instance["preview_of"], template.as_str());
    assert_eq!(instance["disposable"], true);
    assert_eq!(instance["spec"], web["spec"]);
    assert_eq!(instance["labels"]["team"], "web");
    assert_eq!(instance["prevent_destroy"], false);

    // Listings keep to base resources unless they ask.
    let list = |query: &str| format!("/v1/resources?project={slug}&environment=preview{query}");
    let (status, base) = alice.call(Method::GET, &list(""), None).await;
    assert_eq!(status, StatusCode::OK, "{base}");
    assert_eq!(ids(&base), [("web".to_owned(), String::new())]);
    let (_, all) = alice
        .call(Method::GET, &list("&instances=true"), None)
        .await;
    assert_eq!(
        ids(&all),
        [
            ("web".to_owned(), String::new()),
            ("web".to_owned(), "branch:feature/x".to_owned()),
            ("web".to_owned(), "pr:42".to_owned()),
        ]
    );
    let (_, one) = alice.call(Method::GET, &list("&ref_key=pr:42"), None).await;
    assert_eq!(ids(&one), [("web".to_owned(), "pr:42".to_owned())]);

    // Only the previews plugin changes an instance.
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{made}"),
            Some(json!({ "spec": { "image": "ghcr.io/acme/shop:1.5" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body.to_string()
            .contains("change its template, or change the preview through the previews plugin"),
        "{body}"
    );
    let (status, body) = alice
        .call(Method::DELETE, &format!("/v1/resources/{made}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // What is refused: a key PreviewRef could not have written, a preview environment's own
    // resource, an instance as a template, another workspace's template.
    assert!(matches!(
        slot.create_instance(request(&template, "pr-42")).await,
        Err(OneError::Invalid(_))
    ));
    assert!(matches!(
        slot.create_instance(request(&shared, "pr:42")).await,
        Err(OneError::Invalid(_))
    ));
    assert!(matches!(
        slot.create_instance(request(&made, "pr:43")).await,
        Err(OneError::NotFound(_))
    ));
    assert!(matches!(
        slot.create_instance(InstanceRequest::new(
            WorkspaceId::new(),
            Principal::System,
            &template,
            "pr:42"
        ))
        .await,
        Err(OneError::NotFound(_))
    ));

    // Removing purges at once; again is no error; a base resource is not an instance.
    slot.remove_instance(&made).await.unwrap();
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/resources/{made}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM p_resources.resources WHERE id = $1")
        .bind(&made)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the row is purged");
    let archived: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_resources.archive WHERE subject_id = $1")
            .bind(&made)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(archived, 1, "its definition is archived");
    slot.remove_instance(&made).await.unwrap();
    assert!(matches!(
        slot.remove_instance(&template).await,
        Err(OneError::Conflict(_))
    ));
    let again = slot
        .create_instance(request(&template, "pr:42"))
        .await
        .unwrap();
    assert_ne!(again, made, "a new instance after the removal");
}

/// The plugin's schema is there, and a project without settings has the spec's defaults.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_previews_plugin_boots_with_its_schema_and_defaults() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables
          WHERE table_schema = 'p_previews' ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(tables, ["members", "previews", "settings"]);
    let mut conn = pool.acquire().await.unwrap();
    let settings =
        ever_one_plugin_previews::settings::of_project(&mut conn, WorkspaceId::new(), "prj_none")
            .await
            .unwrap();
    assert_eq!(settings, ever_one_plugin_previews::Settings::default());
}

/// A resource's deployments, newest first.
#[cfg(feature = "plugin-deploy-fake")]
async fn deployments_of(client: &mut super::Client, resource: &str) -> Vec<Value> {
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

/// Drives `preview`'s own program and every active program of its instances (pipelines,
/// rollouts, teardowns) until the preview reaches `status`; its body.
#[cfg(feature = "plugin-deploy-fake")]
async fn drive_until(
    app: &super::App,
    client: &mut super::Client,
    preview: &str,
    status: &str,
) -> Value {
    let mut last = Value::Null;
    for _ in 0..super::looks(200) {
        // Every active program of the group, oldest first: updates in a burst queue their
        // reconciles behind the one that holds the group (`OnConflict::Queue`), and the engine
        // (here, the test) runs them in turn.
        let programs: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM one_program
              WHERE subject = $1 AND status IN ('running', 'waiting')
              ORDER BY created_at",
        )
        .bind(preview)
        .fetch_all(app.inspect())
        .await
        .unwrap();
        for program in programs {
            app.drive_program(&program).await;
        }
        let (_, body) = client
            .call(Method::GET, &format!("/v1/previews/{preview}"), None)
            .await;
        for member in body["members"].as_array().cloned().unwrap_or_default() {
            let Some(instance) = member["instance"].as_str() else {
                continue;
            };
            let (_, programs) = client
                .call(
                    Method::GET,
                    &format!("/v1/programs?subject={instance}&status=active"),
                    None,
                )
                .await;
            for p in programs.as_array().cloned().unwrap_or_default() {
                if let Some(id) = p["id"].as_str() {
                    app.drive_program(id).await;
                }
            }
        }
        if body["status"] == status {
            return body;
        }
        assert_ne!(body["status"], "failed", "the preview failed: {body}");
        last = body;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    panic!("the preview never reached `{status}`: {last}");
}

/// Drives `preview`'s group until none of its programs is active: a burst of updates queues a
/// reconcile per update, and a destroy asked for then would queue behind them all.
///
/// The wait is by the clock, not by rounds. Each queued reconcile sleeps in `wait` at least once
/// (`programs::POLL`, 5 s), and the engine does not claim it before it is due. While the group
/// stays `ready` between two reconciles, `drive_until` returns at once, so a fast machine ran out
/// of rounds long before twenty reconciles had had their 5 s each (the Linux CI did; Windows was
/// slow enough to pass).
#[cfg(all(feature = "plugin-deploy-fake", feature = "plugin-vcs-fake"))]
async fn drive_idle(app: &super::App, client: &mut super::Client, preview: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        let active: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT id, kind, status, label FROM one_program
              WHERE subject = $1 AND status IN ('running', 'waiting')
              ORDER BY created_at",
        )
        .bind(preview)
        .fetch_all(app.inspect())
        .await
        .unwrap();
        if active.is_empty() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the preview's queued programs never finished: {active:?}"
        );
        drive_until(app, client, preview, "ready").await;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// A preview of a branch, asked for through the API without a pull request, copies the template
/// environment's app into the `preview` environment and deploys it; asked again with an image built
/// outside CI, it deploys that image; destroyed, its workload and its instance go.
#[cfg(feature = "plugin-deploy-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_preview_copies_deploys_and_destroys() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("previews")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Previews {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target = target["id"].as_str().unwrap().to_owned();
    let image = |c: char| {
        format!(
            "registry.ever.test/shop@sha256:{}",
            c.to_string().repeat(64)
        )
    };
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "development", "kind": "app",
                         "name": "web", "placement": { "target": target },
                         "spec": { "image": image('a'),
                                   "deploy": { "rollout": { "verify_seconds": 0 } } } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");

    // What is refused before anything starts.
    for (body, why) in [
        (
            json!({ "project": slug, "ref": "--upload-pack=x" }),
            "a ref git refuses",
        ),
        (
            json!({ "project": slug, "ref": "feature/login", "image": "registry.ever.test/shop:1" }),
            "an image by tag",
        ),
        (
            json!({ "project": slug, "ref": "feature/login", "commit": "abc" }),
            "a short commit",
        ),
    ] {
        let (status, answer) = alice.call(Method::POST, "/v1/previews", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {answer}");
    }

    let (status, made) = alice
        .call(
            Method::POST,
            "/v1/previews",
            Some(json!({ "project": slug, "ref": "feature/login" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{made}");
    assert_eq!(made["ref_key"], "branch:feature/login");
    assert_eq!(made["origin"], "manual");
    let preview = made["id"].as_str().unwrap().to_owned();
    let ready = drive_until(&app, &mut alice, &preview, "ready").await;
    let instance = ready["members"][0]["instance"].as_str().unwrap().to_owned();
    assert_eq!(ready["members"][0]["template"], web["id"]);
    let (status, copy) = alice
        .call(Method::GET, &format!("/v1/resources/{instance}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    assert_eq!(copy["environment"], "preview");
    assert_eq!(copy["ref_key"], "branch:feature/login");
    let first = deployments_of(&mut alice, &instance).await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0]["status"], "ready", "{first:?}");

    // CI pushes an image for the same ref; the preview deploys it.
    let (status, again) = alice
        .call(
            Method::POST,
            "/v1/previews",
            Some(
                json!({ "project": slug, "ref": "branch:feature/login", "image": image('b'),
                         "commit": "b".repeat(40) }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(again["id"], preview.as_str(), "the same preview, updated");
    drive_until(&app, &mut alice, &preview, "ready").await;
    let second = deployments_of(&mut alice, &instance).await;
    assert_eq!(second.len(), 2, "{second:?}");
    assert_eq!(second[0]["status"], "ready", "{second:?}");

    // Destroyed: the workload, then the instance.
    let (status, gone) = alice
        .call(
            Method::POST,
            &format!("/v1/previews/{preview}/destroy"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{gone}");
    drive_until(&app, &mut alice, &preview, "destroyed").await;
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/resources/{instance}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the instance is purged");
    let (status, list) = alice
        .call(Method::GET, &format!("/v1/previews?project={slug}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        list["previews"],
        json!([]),
        "a destroyed preview is not listed"
    );
}

/// The first object of `v`, at any depth, whose `name` is `name`.
#[cfg(feature = "plugin-deploy-fake")]
fn find<'v>(v: &'v Value, name: &str) -> Option<&'v Value> {
    match v {
        Value::Object(map) if map.get("name").and_then(Value::as_str) == Some(name) => Some(v),
        Value::Object(map) => map.values().find_map(|x| find(x, name)),
        Value::Array(items) => items.iter().find_map(|x| find(x, name)),
        _ => None,
    }
}

/// A-H12-9: an instance's `refs` read its same-ref sibling before the preview environment's base
/// resource of that name (the control: the base `api` listens on another port), and never the
/// template environment.
#[cfg(feature = "plugin-deploy-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_reads_its_own_siblings_before_the_base() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("previews")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Previews {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target = target["id"].as_str().unwrap().to_owned();
    let image = format!("registry.ever.test/shop@sha256:{}", "c".repeat(64));
    let resource_body = |environment: &str, name: &str, process: Value| {
        json!({ "project": slug, "environment": environment, "kind": "app", "name": name,
                "placement": { "target": target },
                "spec": { "image": image, "processes": [process],
                          "deploy": { "rollout": { "verify_seconds": 0 } } } })
    };
    for body in [
        resource_body(
            "development",
            "api",
            json!({ "name": "api", "ports": [{ "name": "http", "port": 8080 }] }),
        ),
        resource_body(
            "development",
            "web",
            json!({ "name": "web", "refs": { "API_PORT": "api.port" } }),
        ),
        // The preview environment's own `api`, shared by previews that have none (decision 5).
        resource_body(
            "preview",
            "api",
            json!({ "name": "api", "ports": [{ "name": "http", "port": 9090 }] }),
        ),
    ] {
        let (status, made) = alice.call(Method::POST, "/v1/resources", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
    }
    let (status, made) = alice
        .call(
            Method::POST,
            "/v1/previews",
            Some(json!({ "project": slug, "ref": "feature/x" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{made}");
    let preview = made["id"].as_str().unwrap().to_owned();
    let ready = drive_until(&app, &mut alice, &preview, "ready").await;
    let mut web = None;
    for member in ready["members"].as_array().unwrap() {
        let instance = member["instance"].as_str().unwrap();
        let (_, r) = alice
            .call(Method::GET, &format!("/v1/resources/{instance}"), None)
            .await;
        if r["name"] == "web" {
            web = Some(instance.to_owned());
        }
    }
    let web = web.expect("web's instance");
    let (status, releases) = alice
        .call(Method::GET, &format!("/v1/resources/{web}/releases"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{releases}");
    // The variable as the release holds it: a reference pinned to the output's text.
    let variable = find(&releases, "API_PORT")
        .unwrap_or_else(|| panic!("API_PORT in the release: {releases}"))
        .to_string();
    assert!(
        variable.contains("\"8080\""),
        "web reads its sibling's port: {variable}"
    );
    assert!(
        !variable.contains("9090"),
        "not the base resource's: {variable}"
    );
}

/// A project's live previews.
#[cfg(feature = "plugin-deploy-fake")]
async fn previews_of(client: &mut super::Client, slug: &str) -> Vec<Value> {
    let (status, body) = client
        .call(Method::GET, &format!("/v1/previews?project={slug}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["previews"].as_array().cloned().unwrap_or_default()
}

/// Appends a `source.branch` event (H08's per-project branch push) on `topic`.
#[cfg(feature = "plugin-deploy-fake")]
async fn branch_pushed(app: &super::App, topic: &str, data: Value) {
    let mut tx = app.inspect().begin().await.unwrap();
    ever_one_db::OutboxWriter::append(
        &mut tx,
        &ever_one_core::PendingEvent::new(topic, "source.branch", data),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    app.drain_consumers().await;
}

/// Decision 7: a push to a branch that `previews.branches` matches opens its preview, as the
/// platform; another branch, or the same event on another plugin's topic, opens nothing; the
/// branch's deletion destroys the preview.
#[cfg(feature = "plugin-deploy-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_push_opens_its_preview_and_the_deletion_destroys_it() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("previews")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Previews {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let workspace = team["id"].as_str().unwrap().to_owned();
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let (slug, project) = (
        shop["slug"].as_str().unwrap().to_owned(),
        shop["id"].as_str().unwrap().to_owned(),
    );
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": slug, "environment": "development", "kind": "app",
                         "name": "web", "placement": { "target": target["id"] },
                         "spec": { "image": format!("registry.ever.test/shop@sha256:{}", "d".repeat(64)),
                                   "deploy": { "rollout": { "verify_seconds": 0 } } } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    {
        let mut conn = app.inspect().acquire().await.unwrap();
        ever_one_plugin_previews::settings::save(
            &mut conn,
            workspace.parse().unwrap(),
            &project,
            &ever_one_plugin_previews::Settings {
                branches: vec!["feature/*".into()],
                ..ever_one_plugin_previews::Settings::default()
            },
            None,
        )
        .await
        .unwrap();
    }
    let push = |branch: &str, deleted: bool| {
        json!({ "workspace_id": workspace, "project_id": project, "branch": branch,
                "commit": (!deleted).then(|| "e".repeat(40)), "deleted": deleted,
                "delivery": ulid::Ulid::new().to_string() })
    };
    let topic = format!("sources:{workspace}");
    // Not matched, or not from the sources plugin: nothing.
    branch_pushed(&app, &topic, push("fix/typo", false)).await;
    branch_pushed(
        &app,
        &format!("other:{workspace}"),
        push("feature/login", false),
    )
    .await;
    assert_eq!(previews_of(&mut alice, &slug).await, Vec::<Value>::new());

    // Matched: the preview of the branch, made by the platform.
    branch_pushed(&app, &topic, push("feature/login", false)).await;
    let previews = previews_of(&mut alice, &slug).await;
    assert_eq!(previews.len(), 1, "{previews:?}");
    assert_eq!(previews[0]["ref_key"], "branch:feature/login");
    assert_eq!(previews[0]["origin"], "branch");
    let preview = previews[0]["id"].as_str().unwrap().to_owned();
    drive_until(&app, &mut alice, &preview, "ready").await;

    // The branch is deleted: the preview goes.
    branch_pushed(&app, &topic, push("feature/login", true)).await;
    drive_until(&app, &mut alice, &preview, "destroyed").await;
    assert_eq!(previews_of(&mut alice, &slug).await, Vec::<Value>::new());
}

/// The names `resource` receives at `phase` (`runtime`, `build`), as its owner sees them (a
/// secret's value never shows).
#[cfg(feature = "plugin-deploy-fake")]
async fn config_names(client: &mut super::Client, resource: &str, phase: &str) -> Vec<String> {
    let (status, body) = client
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{resource}/config?phase={phase}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["env"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str().map(str::to_owned))
        .collect()
}

/// How many of `resource`'s releases mention `name` (a pinned secret reference names it).
#[cfg(feature = "plugin-deploy-fake")]
async fn releases_naming(app: &super::App, resource: &str, name: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_resources.releases r
          WHERE r.resource_id = $1 AND row_to_json(r)::text LIKE '%' || $2 || '%'",
    )
    .bind(resource)
    .bind(name)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// Appends a `source.pull_request` event (H08's per-project pull request) on `topic`.
#[cfg(feature = "plugin-deploy-fake")]
async fn pull_requested(app: &super::App, topic: &str, data: Value) {
    let mut tx = app.inspect().begin().await.unwrap();
    ever_one_db::OutboxWriter::append(
        &mut tx,
        &ever_one_core::PendingEvent::new(topic, "source.pull_request", data),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    app.drain_consumers().await;
}

/// A-H12-2, A-H12-3, A-H12-4, decisions 6, 9, 10, 11: with pull-request previews on, a pull request
/// from the repository by a writer opens a trusted preview that deploys with the project's secret
/// (the control), and closing it destroys it. A fork's waits for a member's approval of its head
/// commit (an approval of another commit is refused); once approved it deploys as an untrusted
/// instance that receives no secret at build or at run time, whose release references none, and the
/// secret's value is nowhere. It waits again on a new push, whose head a writer's `/ever preview`
/// comment approves (a reader's does not, nor one for another head). A required secret fails an
/// untrusted head by name. With `untrusted: off` a fork opens nothing, and with pull-request
/// previews off nothing opens at all.
#[cfg(feature = "plugin-deploy-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_requests_open_wait_for_approval_and_close_their_previews() {
    use ever_one_plugin_previews::settings::{PullRequests, Untrusted};

    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("previews")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Previews {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let workspace = team["id"].as_str().unwrap().to_owned();
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let (slug, project) = (
        shop["slug"].as_str().unwrap().to_owned(),
        shop["id"].as_str().unwrap().to_owned(),
    );
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": slug, "environment": "development", "kind": "app",
                         "name": "web", "placement": { "target": target["id"] },
                         "spec": { "image": format!("registry.ever.test/shop@sha256:{}", "f".repeat(64)),
                                   "deploy": { "rollout": { "verify_seconds": 0 } } } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    // A secret every resource of the project inherits, at build and at run time: untrusted code
    // never receives it (decision 11), while a trusted preview does (the control).
    let planted = format!("prv_secret_{tag}_0123456789");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/secrets/variables",
            Some(
                json!({ "project": slug, "name": "PREVIEW_TOKEN", "kind": "secret",
                         "value": planted, "inherit": true, "phase": "both" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let configure = |pull_requests: PullRequests, untrusted: Untrusted| {
        let (app, workspace, project) = (&app, workspace.clone(), project.clone());
        async move {
            let mut conn = app.inspect().acquire().await.unwrap();
            ever_one_plugin_previews::settings::save(
                &mut conn,
                workspace.parse().unwrap(),
                &project,
                &ever_one_plugin_previews::Settings {
                    pull_requests,
                    untrusted,
                    ..ever_one_plugin_previews::Settings::default()
                },
                None,
            )
            .await
            .unwrap();
        }
    };
    let pr = |number: u64, action: &str, head: char, fork: bool, permission: &str| {
        json!({ "project_id": project, "number": number, "action": action,
                "head_sha": head.to_string().repeat(40), "head_ref": "feature/x",
                "base_ref": "main", "from_fork": fork, "author_login": "ada",
                "author_permission": permission, "labels": [], "draft": false,
                "delivery": ulid::Ulid::new().to_string() })
    };
    let topic = format!("sources:{workspace}");
    let by_ref = |list: &[Value], key: &str| {
        list.iter()
            .find(|p| p["ref_key"] == key)
            .cloned()
            .unwrap_or(Value::Null)
    };

    // Off by default: nothing opens.
    pull_requested(&app, &topic, pr(41, "opened", 'a', false, "write")).await;
    assert_eq!(previews_of(&mut alice, &slug).await, Vec::<Value>::new());

    configure(PullRequests::On, Untrusted::Approve).await;

    // A writer's pull request from the repository: trusted, deployed; closed, destroyed.
    pull_requested(&app, &topic, pr(42, "opened", 'a', false, "write")).await;
    let list = previews_of(&mut alice, &slug).await;
    let trusted = by_ref(&list, "pr:42");
    assert_eq!(trusted["trust"], "trusted", "{list:?}");
    assert_eq!(trusted["origin"], "pr");
    assert_eq!(trusted["number"], 42);
    let trusted = trusted["id"].as_str().unwrap().to_owned();
    let ready = drive_until(&app, &mut alice, &trusted, "ready").await;
    // The control (A-H12-4): a trusted preview receives the secret, and its release pins it.
    let instance = ready["members"][0]["instance"].as_str().unwrap().to_owned();
    for phase in ["runtime", "build"] {
        let names = config_names(&mut alice, &instance, phase).await;
        assert!(
            names.iter().any(|n| n == "PREVIEW_TOKEN"),
            "{phase}: {names:?}"
        );
    }
    assert!(releases_naming(&app, &instance, "PREVIEW_TOKEN").await > 0);
    pull_requested(&app, &topic, pr(42, "closed", 'a', false, "write")).await;
    drive_until(&app, &mut alice, &trusted, "destroyed").await;

    // A fork: it waits, with nothing made or built.
    pull_requested(&app, &topic, pr(43, "opened", 'b', true, "none")).await;
    let list = previews_of(&mut alice, &slug).await;
    let fork = by_ref(&list, "pr:43");
    assert_eq!(fork["status"], "pending_approval", "{list:?}");
    assert_eq!(fork["trust"], "untrusted");
    assert_eq!(
        fork["members"],
        json!([]),
        "nothing is made before an approval"
    );
    let fork = fork["id"].as_str().unwrap().to_owned();
    // An approval binds to the head that was shown.
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/previews/{fork}/approve"),
            Some(json!({ "head_sha": "c".repeat(40) })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/previews/{fork}/approve"),
            Some(json!({ "head_sha": "b".repeat(40) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["approved_sha"], "b".repeat(40));
    // Decision 11: the approved head deploys as an untrusted instance that receives no secret, at
    // build or at run time, and whose release references none.
    let ready = drive_until(&app, &mut alice, &fork, "ready").await;
    let instance = ready["members"][0]["instance"].as_str().unwrap().to_owned();
    let untrusted: bool =
        sqlx::query_scalar("SELECT untrusted FROM p_resources.resources WHERE id = $1")
            .bind(&instance)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(untrusted, "the fork's instance is marked untrusted");
    for phase in ["runtime", "build"] {
        let names = config_names(&mut alice, &instance, phase).await;
        assert!(
            !names.iter().any(|n| n == "PREVIEW_TOKEN"),
            "{phase}: {names:?}"
        );
    }
    let released: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_resources.releases WHERE resource_id = $1")
            .bind(&instance)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(released > 0, "the untrusted head was released");
    assert_eq!(
        releases_naming(&app, &instance, "PREVIEW_TOKEN").await,
        0,
        "the untrusted release references no secret"
    );
    for (table, column) in [
        ("one_outbox", "data::text"),
        ("p_resources.releases", "row_to_json(r)::text"),
    ] {
        let leaked: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} r WHERE {column} LIKE '%' || $1 || '%'"
        )))
        .bind(&planted)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        assert_eq!(leaked, 0, "the planted secret in {table}");
    }
    // A new push waits for a new approval.
    pull_requested(&app, &topic, pr(43, "updated", 'd', true, "none")).await;
    let (_, again) = alice
        .call(Method::GET, &format!("/v1/previews/{fork}"), None)
        .await;
    assert_eq!(again["status"], "pending_approval", "{again}");
    // `/ever preview` from a reader approves nothing; from a writer, the head the host shows.
    let comment = |head: char, login: &str, permission: &str| {
        let mut c = pr(43, "commented", head, true, "none");
        c["command"] = json!("preview");
        c["commenter_login"] = json!(login);
        c["commenter_permission"] = json!(permission);
        c
    };
    pull_requested(&app, &topic, comment('d', "eve", "read")).await;
    let (_, still) = alice
        .call(Method::GET, &format!("/v1/previews/{fork}"), None)
        .await;
    assert_eq!(still["status"], "pending_approval", "{still}");
    // A writer's comment for another head than the one waiting approves nothing either.
    pull_requested(&app, &topic, comment('f', "ada", "write")).await;
    let (_, still) = alice
        .call(Method::GET, &format!("/v1/previews/{fork}"), None)
        .await;
    assert_eq!(still["status"], "pending_approval", "{still}");
    pull_requested(&app, &topic, comment('d', "ada", "write")).await;
    let (_, approved) = alice
        .call(Method::GET, &format!("/v1/previews/{fork}"), None)
        .await;
    assert_eq!(approved["approved_sha"], "d".repeat(40), "{approved}");
    // The comment's approval deploys the head like the console's.
    drive_until(&app, &mut alice, &fork, "ready").await;

    // A required secret fails an untrusted head by name, never by value (decision 11).
    let signing = format!("prv_signing_{tag}_0123456789");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/secrets/variables",
            Some(
                json!({ "project": slug, "name": "SIGNING_KEY", "kind": "secret",
                         "value": signing, "inherit": true, "required": true }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pull_requested(&app, &topic, pr(43, "updated", 'g', true, "none")).await;
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/previews/{fork}/approve"),
            Some(json!({ "head_sha": "g".repeat(40) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let failed = drive_until(&app, &mut alice, &fork, "failed").await;
    let reason = failed["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("SIGNING_KEY") && !reason.contains(&signing),
        "{failed}"
    );

    // `untrusted: off`: a fork opens nothing.
    configure(PullRequests::On, Untrusted::Off).await;
    pull_requested(&app, &topic, pr(44, "opened", 'e', true, "none")).await;
    assert_eq!(
        by_ref(&previews_of(&mut alice, &slug).await, "pr:44"),
        Value::Null
    );
}

/// Builds refuse an untrusted build on a push registry whose grants do not narrow the credential,
/// so a fork's approved head whose template builds from source fails at the plan with
/// `untrusted-registry`, naming the registry and the ones that narrow, before any instance is made.
/// The control: a trusted preview of the same project passes the plan and gets its instance.
#[cfg(all(
    feature = "plugin-deploy-fake",
    feature = "plugin-builds",
    feature = "plugin-registry",
    feature = "plugin-registry-fake",
    feature = "plugin-builder-fake"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_head_is_refused_up_front_on_a_registry_whose_grants_do_not_narrow() {
    untrusted_head_on_a_registry_that_does_not_narrow(false).await;
}

/// An installation that builds locally (`registry: local`) pushes nowhere, so its builder refuses
/// nothing, and a fork's approved head passes the plan and gets its instance although the
/// workspace's default push registry does not narrow. Previews ask the builder (deploy-api's
/// `Builds` slot), never the registry.
#[cfg(all(
    feature = "plugin-deploy-fake",
    feature = "plugin-builds",
    feature = "plugin-registry",
    feature = "plugin-registry-fake",
    feature = "plugin-builder-fake"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_head_passes_the_plan_where_builds_run_locally() {
    untrusted_head_on_a_registry_that_does_not_narrow(true).await;
}

/// The two tests above: a workspace whose default push registry does not narrow, a trusted
/// preview as the control, then a fork's approved head. The builder is the `builds` plugin's (the
/// fake deploy's, which refuses nothing, is off), building locally when `local`.
#[cfg(all(
    feature = "plugin-deploy-fake",
    feature = "plugin-builds",
    feature = "plugin-registry",
    feature = "plugin-registry-fake",
    feature = "plugin-builder-fake"
))]
async fn untrusted_head_on_a_registry_that_does_not_narrow(local: bool) {
    use ever_one_plugin_previews::settings::{PullRequests, Untrusted};

    let mut extra = json!({ "registry-fake": { "enabled": true },
                            "builder-fake": { "enabled": true },
                            "deploy-fake": { "enabled": false } });
    if local {
        extra["builds"] = json!({ "registry": "local" });
    }
    let Some(app) = super::app_with("http://localhost:8970", extra).await else {
        return;
    };
    let tag = super::builds::tag();
    let (mut alice, workspace, slug, con) = super::builds::setup(&app, &tag).await;
    let host = format!("registry.standing-{tag}.test");
    let _standing = ever_one_plugin_registry_fake::shared().registry_with(
        &host,
        ever_one_image_registry_api::Capabilities {
            delete: true,
            referrers: true,
            token_auth: false,
            webhooks: false,
            tag_listing: true,
            scoped_grants: false,
        },
    );
    let (status, reg) = alice
        .call(
            Method::POST,
            "/v1/registry/registries",
            Some(
                json!({ "name": "Standing", "provider": "fake", "flavour": "generic",
                         "endpoint": host, "namespace": "standing", "default_push": true }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{reg}");
    super::builds::resource(&app, &mut alice, &slug, &con, "web", json!({})).await;
    let (status, project) = alice
        .call(Method::GET, &format!("/v1/projects/{slug}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{project}");
    let project = project["id"].as_str().unwrap().to_owned();
    // The app is in `production`, which previews copy only when named.
    let mut conn = app.inspect().acquire().await.unwrap();
    ever_one_plugin_previews::settings::save(
        &mut conn,
        workspace,
        &project,
        &ever_one_plugin_previews::Settings {
            pull_requests: PullRequests::On,
            untrusted: Untrusted::Approve,
            template: Some("production".into()),
            ..ever_one_plugin_previews::Settings::default()
        },
        None,
    )
    .await
    .unwrap();
    drop(conn);

    // The control: a trusted preview passes the plan, and its instance is made.
    let (status, made) = alice
        .call(
            Method::POST,
            "/v1/previews",
            Some(json!({ "project": slug, "ref": "feature/trusted" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{made}");
    let trusted = made["id"].as_str().unwrap().to_owned();
    let seen = drive_to_instance(&app, &mut alice, &trusted).await;
    assert!(
        seen["members"][0]["instance"].is_string(),
        "control: a trusted preview's instance is made: {seen}"
    );

    // A fork's head, approved: refused at the plan, by name, with nothing made.
    pull_requested(
        &app,
        &format!("sources:{workspace}"),
        json!({ "project_id": project, "number": 7, "action": "opened",
                "head_sha": "b".repeat(40), "head_ref": "feature/x", "base_ref": "main",
                "from_fork": true, "author_login": "ada", "author_permission": "none",
                "labels": [], "draft": false, "delivery": ulid::Ulid::new().to_string() }),
    )
    .await;
    let list = previews_of(&mut alice, &slug).await;
    let fork = list
        .iter()
        .find(|p| p["ref_key"] == "pr:7")
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(fork["status"], "pending_approval", "{list:?}");
    let fork = fork["id"].as_str().unwrap().to_owned();
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/previews/{fork}/approve"),
            Some(json!({ "head_sha": "b".repeat(40) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let instances = async |ref_key: &str| -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM p_resources.resources WHERE project_id = $1 AND ref_key = $2",
        )
        .bind(&project)
        .bind(ref_key)
        .fetch_one(app.inspect())
        .await
        .unwrap()
    };
    if local {
        let seen = drive_to_instance(&app, &mut alice, &fork).await;
        assert!(
            seen["members"][0]["instance"].is_string(),
            "the fork's head passes the plan where builds run locally: {seen}"
        );
        assert_eq!(instances("pr:7").await, 1, "{seen}");
        return;
    }
    let failed = drive_until(&app, &mut alice, &fork, "failed").await;
    let reason = failed["reason"].as_str().unwrap_or_default();
    assert!(reason.starts_with("untrusted-registry: "), "{failed}");
    for named in [host.as_str(), "provider `builtin`", "flavour `acr`"] {
        assert!(reason.contains(named), "{named}: {failed}");
    }
    // Nothing was made for the fork's head, deleted or not; the control's instance shows the query
    // finds one that was.
    assert_eq!(
        (
            instances("pr:7").await,
            instances("branch:feature/trusted").await
        ),
        (0, 1),
        "(the fork's head's instances, the control's): {failed}"
    );
    assert!(
        failed["members"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m.get("instance").is_none_or(Value::is_null)),
        "nothing was made: {failed}"
    );
}

/// Drives `preview`'s programs until its first member has an instance or the preview fails, for
/// about twenty seconds; the preview as last read.
#[cfg(all(
    feature = "plugin-deploy-fake",
    feature = "plugin-builds",
    feature = "plugin-registry",
    feature = "plugin-registry-fake",
    feature = "plugin-builder-fake"
))]
async fn drive_to_instance(app: &super::App, client: &mut super::Client, preview: &str) -> Value {
    let mut seen = Value::Null;
    for _ in 0..super::looks(200) {
        let programs: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM one_program
              WHERE subject = $1 AND status IN ('running', 'waiting')
              ORDER BY created_at",
        )
        .bind(preview)
        .fetch_all(app.inspect())
        .await
        .unwrap();
        for program in programs {
            app.drive_program(&program).await;
        }
        seen = client
            .call(Method::GET, &format!("/v1/previews/{preview}"), None)
            .await
            .1;
        if seen["members"][0]["instance"].is_string() || seen["status"] == "failed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    seen
}

/// Runs due jobs and consumers until `done` holds, or panics after about twelve seconds of a
/// one-second feedback interval.
#[cfg(all(feature = "plugin-deploy-fake", feature = "plugin-vcs-fake"))]
async fn feedback_until(app: &super::App, what: &str, done: impl Fn() -> bool) {
    for _ in 0..super::looks(250) {
        app.drain_jobs().await;
        app.drain_consumers().await;
        if done() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    panic!("the feedback never showed {what}");
}

/// A-H12-2's comment and status, A-H12-11: a pull request's preview reports on it through the
/// project's binding: a pending status and the marked comment while it deploys, success with its
/// page once ready, the same one comment after 20 more updates, never the project's secret, and
/// "removed" once the pull request closes.
#[cfg(all(feature = "plugin-deploy-fake", feature = "plugin-vcs-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pull_requests_preview_reports_in_one_comment_and_one_status() {
    use ever_one_plugin_previews::settings::{PullRequests, Untrusted};
    use ever_one_vcs_api::conformance::ScriptedHost as _;

    let Some(app) = super::app_with(
        "http://localhost:8970",
        json!({ "previews": { "feedback_interval_s": 1 } }),
    )
    .await
    else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("feedback")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Feedback {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let workspace = team["id"].as_str().unwrap().to_owned();
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("fb-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let (slug, project) = (
        shop["slug"].as_str().unwrap().to_owned(),
        shop["id"].as_str().unwrap().to_owned(),
    );
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let image = format!("registry.ever.test/shop@sha256:{}", "e".repeat(64));
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "development", "kind": "app",
                         "name": "web", "placement": { "target": target["id"] },
                         "spec": { "image": image,
                                   "deploy": { "rollout": { "verify_seconds": 0 } } } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let planted = format!("fb_secret_{tag}_0123456789");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/secrets/variables",
            Some(
                json!({ "project": slug, "name": "PREVIEW_TOKEN", "kind": "secret",
                         "value": planted, "inherit": true, "phase": "both" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The repository on the fake host, a pull request on it, and the project's binding there (a
    // resource of another environment, which previews do not copy).
    let host = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let repo = host
        .create_repo(&format!("fb-{tag}"), &[("README.md", "hi\n")])
        .await
        .unwrap();
    let head = host
        .commit(&repo, "feature/x", &[("x.txt", Some("x\n"))], "x")
        .await
        .unwrap();
    let number = host.open_pull(&repo, "feature/x").await.unwrap();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation",
                         "installation": ever_one_plugin_vcs_fake::INSTALLATION })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let source = json!({ "kind": "git", "connection": con["id"], "repo": repo.full_name(),
                         "ref": { "branch": "main" } });
    let (status, bound) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app",
                         "name": "docs", "spec": { "source": source } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{bound}");
    app.drain_consumers().await;

    {
        let mut conn = app.inspect().acquire().await.unwrap();
        ever_one_plugin_previews::settings::save(
            &mut conn,
            workspace.parse().unwrap(),
            &project,
            &ever_one_plugin_previews::Settings {
                pull_requests: PullRequests::On,
                untrusted: Untrusted::Approve,
                ..ever_one_plugin_previews::Settings::default()
            },
            None,
        )
        .await
        .unwrap();
    }
    let topic = format!("sources:{workspace}");
    let full = repo.full_name();
    let pr = |action: &str| {
        json!({ "project_id": project, "number": number, "action": action,
                "head_sha": head, "head_ref": "feature/x", "base_ref": "main",
                "from_fork": false, "author_login": "ada", "author_permission": "write",
                "labels": [], "draft": false, "host": "fake", "repo": full,
                "delivery": ulid::Ulid::new().to_string() })
    };
    let fake = host.fake().clone();
    let context = format!("ever/preview/{slug}");
    let status_of = || {
        fake.statuses(&repo, &head)
            .into_iter()
            .find(|s| s.context == context)
    };
    let marker = ever_one_plugin_previews::feedback::marker(&project);
    let ours = || {
        fake.pr_comments(&repo, number)
            .into_iter()
            .filter(|c| c.contains(&marker))
            .collect::<Vec<_>>()
    };

    pull_requested(&app, &topic, pr("opened")).await;
    let list = previews_of(&mut alice, &slug).await;
    let preview = list
        .iter()
        .find(|p| p["ref_key"] == format!("pr:{number}"))
        .and_then(|p| p["id"].as_str())
        .unwrap()
        .to_owned();
    feedback_until(&app, "a pending status and one comment", || {
        status_of().is_some_and(|s| s.state.as_str() == "pending") && ours().len() == 1
    })
    .await;
    assert!(ours()[0].contains("deploying."), "{:?}", ours());

    drive_until(&app, &mut alice, &preview, "ready").await;
    feedback_until(&app, "success", || {
        status_of().is_some_and(|s| s.state.as_str() == "success")
    })
    .await;
    let ready = status_of().unwrap();
    assert_eq!(ready.description, "Preview ready");
    assert!(
        ready
            .target_url
            .as_deref()
            .is_some_and(|u| u.starts_with("http")),
        "{ready:?}"
    );

    // Twenty more updates: still the one comment, and it ends ready.
    for _ in 0..20 {
        pull_requested(&app, &topic, pr("synchronize")).await;
    }
    drive_idle(&app, &mut alice, &preview).await;
    feedback_until(&app, "ready again", || {
        status_of().is_some_and(|s| s.state.as_str() == "success")
            && ours().first().is_some_and(|c| c.contains("ready."))
    })
    .await;
    let comments = fake.pr_comments(&repo, number);
    assert_eq!(
        ours().len(),
        1,
        "one comment per pull request: {comments:?}"
    );
    assert!(
        comments.iter().all(|c| !c.contains(&planted)),
        "a secret's value in a comment: {comments:?}"
    );
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_sources.pr_comments WHERE project_id = $1 AND number = $2",
    )
    .bind(&project)
    .bind(i64::try_from(number).unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(kept, 1, "the comment's ref is kept");

    pull_requested(&app, &topic, pr("closed")).await;
    drive_until(&app, &mut alice, &preview, "destroyed").await;
    feedback_until(&app, "removed", || {
        ours().first().is_some_and(|c| c.contains("removed."))
    })
    .await;
    assert_eq!(ours().len(), 1);
}

/// A project with `web` (an app), `db` and `cache` (fake-engine databases) in `environment`:
/// its id, slug and the three resources' ids.
#[cfg(all(
    feature = "plugin-deploy-fake",
    feature = "plugin-databases",
    feature = "plugin-db-fake"
))]
async fn project_with_databases(
    client: &mut super::Client,
    name: &str,
    environment: &str,
    target: &str,
) -> (String, String, Vec<String>) {
    let (status, made) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let slug = made["slug"].as_str().unwrap().to_owned();
    let mut ids = Vec::new();
    for body in [
        json!({ "project": slug, "environment": environment, "kind": "app", "name": "web",
                "placement": { "target": target },
                "spec": { "image": format!("registry.ever.test/shop@sha256:{}", "c".repeat(64)),
                          "deploy": { "rollout": { "verify_seconds": 0 } } } }),
        json!({ "project": slug, "environment": environment, "kind": "database",
                "name": "db", "spec": { "engine": "fake" } }),
        json!({ "project": slug, "environment": environment, "kind": "database",
                "name": "cache", "spec": { "engine": "fake" } }),
    ] {
        let (status, r) = client.call(Method::POST, "/v1/resources", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{r}");
        ids.push(r["id"].as_str().unwrap().to_owned());
    }
    (made["id"].as_str().unwrap().to_owned(), slug, ids)
}

/// A-H12-6 (`shared`), A-H12-5's database half:
/// - A template database the settings name `shared` is the preview's member with no instance: the
///   resource model's lookup by name reaches the template's own from the preview's ref, and from no
///   other ref. A database the settings do not name waits for H14 (`instance`, nothing made).
/// - Every instance is disposable (decision 17).
/// - Destroying the preview leaves the template database, and the lookup stops.
/// - A production template's database is never shared: the preview fails by name before
///   anything is made.
#[cfg(all(
    feature = "plugin-deploy-fake",
    feature = "plugin-databases",
    feature = "plugin-db-fake"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shared_database_is_the_templates_own_and_never_productions() {
    use ever_one_plugin_previews::settings::DatabaseMode;

    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("previews")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Previews {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let workspace: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target = target["id"].as_str().unwrap().to_owned();
    let catalog = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("previews"))
        .get::<ever_one_resources_api::slots::ResourceCatalog>()
        .unwrap();
    let (dev_project, dev_slug, dev) =
        project_with_databases(&mut alice, &format!("shop-{tag}"), "development", &target).await;
    let (prod_project, prod_slug, _) =
        project_with_databases(&mut alice, &format!("ledger-{tag}"), "production", &target).await;
    {
        let mut conn = app.inspect().acquire().await.unwrap();
        for (project, template) in [(&dev_project, None), (&prod_project, Some("production"))] {
            ever_one_plugin_previews::settings::save(
                &mut conn,
                workspace,
                project,
                &ever_one_plugin_previews::Settings {
                    template: template.map(str::to_owned),
                    databases: [("db".to_owned(), DatabaseMode::Shared)].into(),
                    ..ever_one_plugin_previews::Settings::default()
                },
                None,
            )
            .await
            .unwrap();
        }
    }

    let (status, made) = alice
        .call(
            Method::POST,
            "/v1/previews",
            Some(json!({ "project": dev_slug, "ref": "feature/db" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{made}");
    let preview = made["id"].as_str().unwrap().to_owned();
    let ready = drive_until(&app, &mut alice, &preview, "ready").await;
    let member = |template: &str| {
        ready["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["template"] == template)
            .cloned()
            .unwrap_or_else(|| panic!("no member for {template}: {ready}"))
    };
    let (web, db, cache) = (member(&dev[0]), member(&dev[1]), member(&dev[2]));
    assert_eq!(db["database"], "shared", "{db}");
    assert_eq!(cache["database"], "instance", "{cache}");
    assert!(
        db.get("instance").is_none() && cache.get("instance").is_none(),
        "a database member makes no instance: {ready}"
    );
    let instance = web["instance"].as_str().unwrap().to_owned();
    let (status, copy) = alice
        .call(Method::GET, &format!("/v1/resources/{instance}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    assert_eq!(copy["disposable"], true, "{copy}");

    // The lookup by name from the preview's instances.
    let preview_env = catalog
        .resource(workspace, &instance)
        .await
        .unwrap()
        .unwrap()
        .environment_id;
    let named = async |name: &str, ref_key: &str| {
        catalog
            .resource_named_at(workspace, &preview_env, name, ref_key)
            .await
            .unwrap()
            .map(|r| r.id)
    };
    assert_eq!(
        named("db", "branch:feature/db").await.as_deref(),
        Some(dev[1].as_str()),
        "the shared database is the template's own"
    );
    assert_eq!(
        named("cache", "branch:feature/db").await,
        None,
        "a database the settings do not name is not made"
    );
    assert_eq!(
        named("db", "branch:feature/other").await,
        None,
        "another ref shares nothing"
    );

    // Destroyed: the template database stays, and the lookup stops.
    let (status, gone) = alice
        .call(
            Method::POST,
            &format!("/v1/previews/{preview}/destroy"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{gone}");
    drive_until(&app, &mut alice, &preview, "destroyed").await;
    let (status, kept) = alice
        .call(Method::GET, &format!("/v1/resources/{}", dev[1]), None)
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the template database stays: {kept}"
    );
    assert_eq!(named("db", "branch:feature/db").await, None);

    // A production template's database is never shared.
    let (status, made) = alice
        .call(
            Method::POST,
            "/v1/previews",
            Some(json!({ "project": prod_slug, "ref": "feature/db" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{made}");
    let refused = made["id"].as_str().unwrap().to_owned();
    let failed = drive_until(&app, &mut alice, &refused, "failed").await;
    assert!(
        failed["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("shared-production-database: `db` is in `production`")),
        "{failed}"
    );
    assert!(
        failed["members"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m.get("instance").is_none()),
        "nothing was made: {failed}"
    );
}

/// Saves `seed` as the project's only preview setting.
#[cfg(feature = "plugin-deploy-fake")]
async fn set_seed(
    app: &super::App,
    workspace: WorkspaceId,
    project: &str,
    seed: ever_one_plugin_previews::settings::Seed,
) {
    let mut conn = app.inspect().acquire().await.unwrap();
    ever_one_plugin_previews::settings::save(
        &mut conn,
        workspace,
        project,
        &ever_one_plugin_previews::Settings {
            seed: Some(seed),
            ..ever_one_plugin_previews::Settings::default()
        },
        None,
    )
    .await
    .unwrap();
}

/// The labels of a deployment's phases (`pre:migrate`, `post:preview-seed`).
#[cfg(feature = "plugin-deploy-fake")]
async fn phases_of(client: &mut super::Client, deployment: &Value) -> Vec<String> {
    let id = deployment["id"].as_str().unwrap();
    let (status, row) = client
        .call(Method::GET, &format!("/v1/deployments/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{row}");
    row["phases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["label"].as_str().map(str::to_owned))
        .collect()
}

/// A-H12-7: a preview's seed is a `post` release command of one app's instance, after the
/// template's own commands, and the template keeps its spec. `created` runs it at the instance's
/// first deployment only; `every_deploy` at each. A seed that fails (here, one that outlives its
/// time limit) fails the preview `seed-failed` with the command's own words on the page; a seed
/// whose process no app runs fails it at `plan`, before anything is made.
#[cfg(feature = "plugin-deploy-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeds_run_once_or_on_every_deploy_and_a_failing_one_fails_the_preview() {
    use ever_one_plugin_previews::settings::{Seed, SeedData, SeedWhen};
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("seeds")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Seeds {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let workspace: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("seeds-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project = shop["id"].as_str().unwrap().to_owned();
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let image = |c: char| {
        format!(
            "registry.ever.test/shop@sha256:{}",
            c.to_string().repeat(64)
        )
    };
    // `jobs` serves as a long-running process, but a one-shot of it never exits (the conformance
    // image's `runs-forever`): a seed on it outlives its time limit.
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "development", "kind": "app",
                         "name": "web", "placement": { "target": target["id"] },
                         "spec": { "image": image('a'),
                                   "processes": [
                                       { "name": "web" },
                                       { "name": "jobs",
                                         "env": { "EVER_CONFORMANCE_BEHAVIOR": "runs-forever" } }
                                   ],
                                   "deploy": { "rollout": { "verify_seconds": 0 },
                                               "release_commands": [
                                       { "name": "migrate", "phase": "pre",
                                         "command": ["shop", "migrate"] }
                                   ] } } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let seed = |process: Option<&str>, when: SeedWhen, timeout_seconds: u32, data: SeedData| Seed {
        command: vec!["shop".into(), "seed".into()],
        process: process.map(str::to_owned),
        when,
        timeout_seconds,
        data,
    };
    let create = async |client: &mut super::Client, body: Value| {
        let (status, made) = client.call(Method::POST, "/v1/previews", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{made}");
        made["id"].as_str().unwrap().to_owned()
    };
    let has = |phases: &[String], label: &str| phases.iter().any(|p| p == label);

    // `created`: once, after the template's own `pre` command.
    set_seed(
        &app,
        workspace,
        &project,
        seed(
            None,
            SeedWhen::Created,
            900,
            SeedData::RepoFile {
                path: "db/seed.sql".into(),
            },
        ),
    )
    .await;
    let once = create(
        &mut alice,
        json!({ "project": slug, "ref": "feature/once" }),
    )
    .await;
    let ready = drive_until(&app, &mut alice, &once, "ready").await;
    let instance = ready["members"][0]["instance"].as_str().unwrap().to_owned();
    let (status, copy) = alice
        .call(Method::GET, &format!("/v1/resources/{instance}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    let commands = copy["spec"]["deploy"]["release_commands"].clone();
    assert_eq!(commands[0]["name"], "migrate", "{copy}");
    assert_eq!(
        commands[1],
        json!({ "name": "preview-seed", "phase": "post", "when": "first",
                "command": ["shop", "seed"], "env": { "EVER_SEED_FILE": "db/seed.sql" },
                "timeout_seconds": 900, "on_failure": "fail" }),
        "{copy}"
    );
    assert_eq!(
        copy["spec"]["deploy"]["rollout"]["verify_seconds"], 0,
        "the rest of the template's block stays: {copy}"
    );
    let (status, template) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/{}", web["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{template}");
    assert_eq!(
        template["spec"]["deploy"]["release_commands"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "the template is unchanged: {template}"
    );
    let first = deployments_of(&mut alice, &instance).await;
    assert_eq!(first.len(), 1, "{first:?}");
    let phases = phases_of(&mut alice, &first[0]).await;
    let at = |label: &str| phases.iter().position(|p| p == label);
    assert!(
        at("pre:migrate").is_some() && at("pre:migrate") < at("post:preview-seed"),
        "{phases:?}"
    );
    create(
        &mut alice,
        json!({ "project": slug, "ref": "branch:feature/once", "image": image('b'),
                 "commit": "b".repeat(40) }),
    )
    .await;
    drive_until(&app, &mut alice, &once, "ready").await;
    let second = deployments_of(&mut alice, &instance).await;
    assert_eq!(second.len(), 2, "{second:?}");
    assert_eq!(second[0]["status"], "ready", "{second:?}");
    let phases = phases_of(&mut alice, &second[0]).await;
    assert!(
        has(&phases, "pre:migrate") && !has(&phases, "post:preview-seed"),
        "a `created` seed runs once: {phases:?}"
    );

    // `every_deploy`: at each deployment, with the object's key.
    set_seed(
        &app,
        workspace,
        &project,
        seed(
            Some("web"),
            SeedWhen::EveryDeploy,
            900,
            SeedData::Object {
                key: "seeds/small.sql".into(),
            },
        ),
    )
    .await;
    let always = create(
        &mut alice,
        json!({ "project": slug, "ref": "feature/always" }),
    )
    .await;
    let ready = drive_until(&app, &mut alice, &always, "ready").await;
    let instance = ready["members"][0]["instance"].as_str().unwrap().to_owned();
    create(
        &mut alice,
        json!({ "project": slug, "ref": "branch:feature/always", "image": image('c'),
                 "commit": "c".repeat(40) }),
    )
    .await;
    drive_until(&app, &mut alice, &always, "ready").await;
    let both = deployments_of(&mut alice, &instance).await;
    assert_eq!(both.len(), 2, "{both:?}");
    for deployment in &both {
        assert_eq!(deployment["status"], "ready", "{both:?}");
        let phases = phases_of(&mut alice, deployment).await;
        assert!(has(&phases, "post:preview-seed"), "{phases:?}");
    }
    let (_, copy) = alice
        .call(Method::GET, &format!("/v1/resources/{instance}"), None)
        .await;
    assert_eq!(
        copy["spec"]["deploy"]["release_commands"][1]["env"],
        json!({ "EVER_SEED_OBJECT": "seeds/small.sql" }),
        "{copy}"
    );

    // A seed that fails fails the preview, with the command's words on its page.
    set_seed(
        &app,
        workspace,
        &project,
        seed(Some("jobs"), SeedWhen::Created, 10, SeedData::None),
    )
    .await;
    let fails = create(
        &mut alice,
        json!({ "project": slug, "ref": "feature/fails" }),
    )
    .await;
    let failed = drive_until(&app, &mut alice, &fails, "failed").await;
    let reason = failed["reason"].as_str().unwrap_or_default();
    assert!(
        reason.starts_with("seed-failed: the seed on res_") && reason.contains("(timed out)"),
        "{failed}"
    );

    // A seed no app can run fails at `plan`, before anything is made.
    set_seed(
        &app,
        workspace,
        &project,
        seed(Some("nope"), SeedWhen::Created, 900, SeedData::None),
    )
    .await;
    let nowhere = create(
        &mut alice,
        json!({ "project": slug, "ref": "feature/nowhere" }),
    )
    .await;
    let failed = drive_until(&app, &mut alice, &nowhere, "failed").await;
    assert!(
        failed["reason"].as_str().is_some_and(|r| r.starts_with(
            "seed-no-app: no app of the template environment runs the process `nope`"
        )),
        "{failed}"
    );
    assert!(
        failed["members"]
            .as_array()
            .is_none_or(|m| m.iter().all(|m| m["instance"].is_null())),
        "nothing made: {failed}"
    );
}

/// A-H12-10 (the cap and the sizes):
/// - a burst of requests for one ref deploys only its last: the reconciles it replaced end at
///   their `gate`;
/// - the instance's processes are held to the settings' size, and the template keeps its own;
/// - with `max_active: 1`, a second preview is `limited`, makes nothing, and starts once the
///   first is destroyed.
#[cfg(feature = "plugin-deploy-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_runs_at_most_its_cap_of_previews_held_to_their_size() {
    use ever_one_plugin_previews::settings::Size;
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("caps")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Caps {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let workspace: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let (status, shop) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("caps-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project = shop["id"].as_str().unwrap().to_owned();
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let image = |c: char| {
        format!(
            "registry.ever.test/shop@sha256:{}",
            c.to_string().repeat(64)
        )
    };
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "development", "kind": "app",
                         "name": "web", "placement": { "target": target["id"] },
                         "spec": { "image": image('a'),
                                   "processes": [{ "name": "web", "replicas": 3,
                                                   "cpu_millis": 2000 }],
                                   "deploy": { "rollout": { "verify_seconds": 0 } } } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    {
        let mut conn = app.inspect().acquire().await.unwrap();
        ever_one_plugin_previews::settings::save(
            &mut conn,
            workspace,
            &project,
            &ever_one_plugin_previews::Settings {
                max_active: 1,
                size: Size {
                    replicas: 2,
                    cpu_millis: 250,
                    memory_mib: 256,
                },
                ..ever_one_plugin_previews::Settings::default()
            },
            None,
        )
        .await
        .unwrap();
    }
    let create = async |client: &mut super::Client, body: Value| {
        let (status, made) = client.call(Method::POST, "/v1/previews", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{made}");
        made["id"].as_str().unwrap().to_owned()
    };

    // Four requests before anything runs; only the last deploys.
    let first = create(&mut alice, json!({ "project": slug, "ref": "feature/a" })).await;
    for c in ['b', 'c', 'd'] {
        let again = create(
            &mut alice,
            json!({ "project": slug, "ref": "branch:feature/a", "image": image(c),
                    "commit": c.to_string().repeat(40) }),
        )
        .await;
        assert_eq!(again, first, "the same preview");
    }
    let ready = drive_until(&app, &mut alice, &first, "ready").await;
    let instance = ready["members"][0]["instance"].as_str().unwrap().to_owned();
    let outcomes: Vec<Value> = sqlx::query_scalar(
        "SELECT outcome FROM one_program
          WHERE subject = $1 AND kind = 'previews.reconcile' ORDER BY created_at",
    )
    .bind(&first)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(outcomes.len(), 4, "{outcomes:?}");
    assert!(
        outcomes[..3].iter().all(|o| o["superseded"] == true),
        "{outcomes:?}"
    );
    assert_eq!(outcomes[3]["status"], "ready", "{outcomes:?}");
    let deployed = deployments_of(&mut alice, &instance).await;
    assert_eq!(
        deployed.len(),
        1,
        "one deployment, of the last head: {deployed:?}"
    );

    // Decision 21: the instance's processes are held to the size; the template keeps its own.
    let (_, copy) = alice
        .call(Method::GET, &format!("/v1/resources/{instance}"), None)
        .await;
    assert_eq!(
        copy["spec"]["processes"],
        json!([{ "name": "web", "replicas": 2, "cpu_millis": 250, "memory_mib": 256 }]),
        "{copy}"
    );
    let (_, template) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/{}", web["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(
        template["spec"]["processes"][0]["replicas"], 3,
        "{template}"
    );

    // The cap: a second preview waits, `limited`, with nothing made.
    let second = create(&mut alice, json!({ "project": slug, "ref": "feature/b" })).await;
    let limited = drive_until(&app, &mut alice, &second, "limited").await;
    assert!(
        limited["members"]
            .as_array()
            .is_none_or(|m| m.iter().all(|m| m["instance"].is_null())),
        "nothing made: {limited}"
    );

    // The first one goes: the second starts.
    let (status, gone) = alice
        .call(Method::POST, &format!("/v1/previews/{first}/destroy"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{gone}");
    drive_until(&app, &mut alice, &first, "destroyed").await;
    let started = drive_until(&app, &mut alice, &second, "ready").await;
    assert!(started["members"][0]["instance"].is_string(), "{started}");
}

/// A project with one app, `web`, in `development` on a fake target, for the lifetime tests: its
/// slug and id.
#[cfg(feature = "plugin-deploy-fake")]
async fn lifetime_project(client: &mut super::Client, tag: &str) -> (String, String) {
    let (status, shop) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("life-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let (status, target) = client
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let image = format!("registry.ever.test/shop@sha256:{}", "f".repeat(64));
    let (status, web) = client
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "development", "kind": "app",
                         "name": "web", "placement": { "target": target["id"] },
                         "spec": { "image": image,
                                   "deploy": { "rollout": { "verify_seconds": 0 } } } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    (slug, shop["id"].as_str().unwrap().to_owned())
}

/// A preview of `slug` at `reference`, driven to `ready`: its id and its first instance.
#[cfg(feature = "plugin-deploy-fake")]
async fn ready_preview(
    app: &super::App,
    client: &mut super::Client,
    slug: &str,
    reference: &str,
) -> (String, String) {
    let (status, made) = client
        .call(
            Method::POST,
            "/v1/previews",
            Some(json!({ "project": slug, "ref": reference })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{made}");
    let id = made["id"].as_str().unwrap().to_owned();
    let ready = drive_until(app, client, &id, "ready").await;
    let instance = ready["members"][0]["instance"].as_str().unwrap().to_owned();
    (id, instance)
}

/// Drives `instance`'s programs until its newest deployment has ended; its deployments.
#[cfg(feature = "plugin-deploy-fake")]
async fn settle_instance(
    app: &super::App,
    client: &mut super::Client,
    instance: &str,
) -> Vec<Value> {
    for _ in 0..super::looks(250) {
        let (_, programs) = client
            .call(
                Method::GET,
                &format!("/v1/programs?subject={instance}&status=active"),
                None,
            )
            .await;
        for p in programs.as_array().cloned().unwrap_or_default() {
            if let Some(id) = p["id"].as_str() {
                app.drive_program(id).await;
            }
        }
        let rows = deployments_of(client, instance).await;
        if rows.first().is_some_and(|r| {
            matches!(
                r["status"].as_str(),
                Some("ready" | "error" | "canceled" | "skipped" | "rolled_back" | "superseded")
            )
        }) {
            return rows;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    panic!("{instance}'s deployment never ended");
}

/// Moves one time column of a group into the past, as if that much time had gone by.
#[cfg(feature = "plugin-deploy-fake")]
async fn age(app: &super::App, preview: &str, column: &str, ago: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_previews.previews SET {column} = now() - interval '{ago}' WHERE id = $1"
    )))
    .bind(preview)
    .execute(app.inspect())
    .await
    .unwrap();
}

/// Decision 22: `previews.expire` destroys a preview past its expiry and one idle for
/// `idle_ttl_days`, as the platform with why, and keeps the rest; `previews.extend` moves an expiry
/// 30 days on and refuses a preview being destroyed.
#[cfg(feature = "plugin-deploy-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn previews_expire_when_old_or_idle_and_extend_moves_the_expiry() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("expire")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Expire {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (slug, _) = lifetime_project(&mut alice, &tag).await;
    let (old, _) = ready_preview(&app, &mut alice, &slug, "feature/old").await;
    let (idle, _) = ready_preview(&app, &mut alice, &slug, "feature/idle").await;
    let (kept, _) = ready_preview(&app, &mut alice, &slug, "feature/kept").await;

    let (_, before) = alice
        .call(Method::GET, &format!("/v1/previews/{kept}"), None)
        .await;
    let (status, extended) = alice
        .call(Method::POST, &format!("/v1/previews/{kept}/extend"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{extended}");
    let parse = |v: &Value| {
        time::OffsetDateTime::parse(
            v["expires_at"].as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
    };
    let moved = parse(&extended) - parse(&before);
    assert!(
        moved >= time::Duration::days(29) && moved <= time::Duration::days(31),
        "30 days on: {before} then {extended}"
    );

    age(&app, &old, "expires_at", "1 minute").await;
    age(&app, &idle, "last_deployed_at", "8 days").await;
    super::run_job(&app, "previews.expire").await;
    drive_until(&app, &mut alice, &old, "destroyed").await;
    drive_until(&app, &mut alice, &idle, "destroyed").await;
    let (_, still) = alice
        .call(Method::GET, &format!("/v1/previews/{kept}"), None)
        .await;
    assert_eq!(still["status"], "ready", "{still}");

    let (status, refused) = alice
        .call(Method::POST, &format!("/v1/previews/{old}/extend"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
}

/// Decision 22's sleep: a preview neither deployed nor woken for `sleep_after_hours` sleeps, its
/// instance stopped through H10's lifecycle (one more deployment, no build); `previews.wake`
/// starts it again and it does not sleep at once; waking a preview that is awake is refused.
#[cfg(feature = "plugin-deploy-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_sleeps_after_its_hours_and_wakes() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("sleep")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Sleep {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let workspace: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
    let (slug, project) = lifetime_project(&mut alice, &tag).await;
    {
        let mut conn = app.inspect().acquire().await.unwrap();
        ever_one_plugin_previews::settings::save(
            &mut conn,
            workspace,
            &project,
            &ever_one_plugin_previews::Settings {
                sleep_after_hours: Some(1),
                ..ever_one_plugin_previews::Settings::default()
            },
            None,
        )
        .await
        .unwrap();
    }
    let (preview, instance) = ready_preview(&app, &mut alice, &slug, "feature/nap").await;
    let (status, awake) = alice
        .call(Method::POST, &format!("/v1/previews/{preview}/wake"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{awake}");

    age(&app, &preview, "last_deployed_at", "2 hours").await;
    super::run_job(&app, "previews.expire").await;
    let (_, asleep) = alice
        .call(Method::GET, &format!("/v1/previews/{preview}"), None)
        .await;
    assert_eq!(asleep["status"], "sleeping", "{asleep}");
    let stopped = settle_instance(&app, &mut alice, &instance).await;
    assert_eq!(stopped.len(), 2, "a stop, no new build: {stopped:?}");

    let (status, woken) = alice
        .call(Method::POST, &format!("/v1/previews/{preview}/wake"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{woken}");
    assert_eq!(woken["status"], "ready", "{woken}");
    let started = settle_instance(&app, &mut alice, &instance).await;
    assert_eq!(started.len(), 3, "a start: {started:?}");
    super::run_job(&app, "previews.expire").await;
    let (_, still) = alice
        .call(Method::GET, &format!("/v1/previews/{preview}"), None)
        .await;
    assert_eq!(still["status"], "ready", "just woken: {still}");
}

/// A-H12-13 (decision 23): the nightly `previews.sweep`.
/// - A pull request merged on the host while its webhook was lost: the sweep asks `sources`,
///   which reads the host through the project's binding and routes it `merged`, and the preview
///   is destroyed.
/// - A destroyed preview whose instance is still there: the sweep tears it down and removes it,
///   and the group stays `destroyed`.
#[cfg(all(feature = "plugin-deploy-fake", feature = "plugin-vcs-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_nightly_sweep_ends_lost_pull_requests_and_what_was_left_behind() {
    use ever_one_plugin_previews::settings::PullRequests;
    use ever_one_vcs_api::conformance::ScriptedHost as _;

    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("sweep")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Sweep {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let workspace = team["id"].as_str().unwrap().to_owned();
    let (slug, project) = lifetime_project(&mut alice, &tag).await;

    // The repository, an open pull request, and the project's binding there (a resource of
    // another environment, which previews do not copy).
    let host = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let repo = host
        .create_repo(&format!("sweep-{tag}"), &[("README.md", "hi\n")])
        .await
        .unwrap();
    let head = host
        .commit(&repo, "feature/lost", &[("x.txt", Some("x\n"))], "x")
        .await
        .unwrap();
    let number = host.open_pull(&repo, "feature/lost").await.unwrap();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation",
                         "installation": ever_one_plugin_vcs_fake::INSTALLATION })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let source = json!({ "kind": "git", "connection": con["id"], "repo": repo.full_name(),
                         "ref": { "branch": "main" } });
    let (status, bound) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app",
                         "name": "docs", "spec": { "source": source } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{bound}");
    app.drain_consumers().await;
    {
        let mut conn = app.inspect().acquire().await.unwrap();
        ever_one_plugin_previews::settings::save(
            &mut conn,
            workspace.parse().unwrap(),
            &project,
            &ever_one_plugin_previews::Settings {
                pull_requests: PullRequests::On,
                ..ever_one_plugin_previews::Settings::default()
            },
            None,
        )
        .await
        .unwrap();
    }
    pull_requested(
        &app,
        &format!("sources:{workspace}"),
        json!({ "project_id": project, "number": number, "action": "opened",
                "head_sha": head, "head_ref": "feature/lost", "base_ref": "main",
                "from_fork": false, "author_login": "ada", "author_permission": "write",
                "labels": [], "draft": false, "host": "fake", "repo": repo.full_name(),
                "delivery": ulid::Ulid::new().to_string() }),
    )
    .await;
    let pr_preview = previews_of(&mut alice, &slug)
        .await
        .iter()
        .find(|p| p["ref_key"] == format!("pr:{number}"))
        .and_then(|p| p["id"].as_str())
        .unwrap()
        .to_owned();
    drive_until(&app, &mut alice, &pr_preview, "ready").await;

    // A preview whose destroy lost its instance.
    let (left, instance) = ready_preview(&app, &mut alice, &slug, "feature/left").await;
    sqlx::query(
        "UPDATE p_previews.previews SET status = 'destroyed', destroyed_at = now() WHERE id = $1",
    )
    .bind(&left)
    .execute(app.inspect())
    .await
    .unwrap();

    // Merged on the host; no webhook comes.
    host.fake().merge_change_request(&repo, number).unwrap();
    super::run_job(&app, "previews.sweep").await;
    app.drain_consumers().await;
    app.drain_consumers().await;
    drive_until(&app, &mut alice, &pr_preview, "destroyed").await;

    for _ in 0..super::looks(250) {
        for subject in [&left, &instance] {
            let (_, programs) = alice
                .call(
                    Method::GET,
                    &format!("/v1/programs?subject={subject}&status=active"),
                    None,
                )
                .await;
            for p in programs.as_array().cloned().unwrap_or_default() {
                if let Some(id) = p["id"].as_str() {
                    app.drive_program(id).await;
                }
            }
        }
        let (status, _) = alice
            .call(Method::GET, &format!("/v1/resources/{instance}"), None)
            .await;
        if status == StatusCode::NOT_FOUND {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/resources/{instance}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the instance left behind is removed"
    );
    let (_, group) = alice
        .call(Method::GET, &format!("/v1/previews/{left}"), None)
        .await;
    assert_eq!(group["status"], "destroyed", "{group}");
}

/// A-H12-14 (decision 24): every action is reachable over REST, `/v1/actions` and MCP, and is
/// described in `/v1/openapi.json`. The settings are read and replaced (an out-of-range value
/// refused). A preview's statuses are events on `previews:<workspace>` that carry names and states
/// only.
#[cfg(feature = "plugin-deploy-fake")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_preview_action_is_reachable_and_statuses_are_live_events() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("surfaces")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Surfaces {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let workspace = team["id"].as_str().unwrap().to_owned();
    let (slug, _) = lifetime_project(&mut alice, &tag).await;

    // The settings, over REST.
    let path = format!("/v1/previews/settings?project={slug}");
    let (status, defaults) = alice.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{defaults}");
    assert_eq!(defaults["max_active"], 5, "{defaults}");
    let (status, set) = alice
        .call(
            Method::PUT,
            &path,
            Some(json!({ "max_active": 2, "pull_requests": "on" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    let (_, now) = alice.call(Method::GET, &path, None).await;
    assert_eq!(
        (now["max_active"].clone(), now["pull_requests"].clone()),
        (json!(2), json!("on")),
        "{now}"
    );
    let (status, refused) = alice
        .call(Method::PUT, &path, Some(json!({ "max_active": 0 })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    // A preview's statuses on the topic: names and states only.
    let (preview, _) = ready_preview(&app, &mut alice, &slug, "feature/live").await;
    let events: Vec<(String, Value)> = sqlx::query_as(
        "SELECT event_type, data FROM one_outbox
          WHERE topic = $1 AND data->>'id' = $2 ORDER BY seq",
    )
    .bind(format!("previews:{workspace}"))
    .bind(&preview)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let kinds: Vec<&str> = events.iter().map(|(k, _)| k.as_str()).collect();
    assert!(
        kinds.contains(&"preview.created") && kinds.last() == Some(&"preview.ready"),
        "{kinds:?}"
    );
    let (_, ready) = events.last().unwrap();
    let mut keys: Vec<&str> = ready
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "id",
            "project_id",
            "ref_key",
            "resources_count",
            "status",
            "trust"
        ]
    );
    assert_eq!(ready["resources_count"], 1, "{ready}");

    // The same actions over `/v1/actions` and MCP.
    let (status, extended) = alice
        .call(
            Method::POST,
            "/v1/actions/previews.extend",
            Some(json!({ "input": { "preview": preview } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{extended}");
    let rpc = |id: u32, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let (status, init) = alice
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
    assert_eq!(status, StatusCode::OK, "{init}");
    let (_, tools) = alice
        .call(Method::POST, "/mcp", Some(rpc(2, "tools/list", json!({}))))
        .await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for action in [
        "list",
        "get",
        "create",
        "destroy",
        "approve",
        "wake",
        "extend",
        "settings_get",
        "settings_set",
    ] {
        assert!(
            names.contains(&format!("previews__{action}").as_str()),
            "previews__{action}: {names:?}"
        );
    }
    let (_, called) = alice
        .call(
            Method::POST,
            "/mcp",
            Some(rpc(
                3,
                "tools/call",
                json!({ "name": "previews__settings_get", "arguments": { "project": slug } }),
            )),
        )
        .await;
    assert!(
        called["result"].to_string().contains("max_active"),
        "{called}"
    );

    // And described.
    let (status, doc) = alice.call(Method::GET, "/v1/openapi.json", None).await;
    assert_eq!(status, StatusCode::OK);
    for (method, path) in [
        ("get", "/v1/previews"),
        ("put", "/v1/previews/settings"),
        ("post", "/v1/previews/{id}/wake"),
        ("post", "/v1/previews/{id}/extend"),
        ("post", "/v1/previews/{id}/approve"),
    ] {
        assert!(doc["paths"][path][method].is_object(), "{method} {path}");
    }
}
