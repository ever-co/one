//! Spec 035 / H14: the `databases` plugin's `database` kind replaces the provisional one while the
//! plugin is on (the provisional one is back when it is off), and the engine catalogue lists what
//! the engine drivers serve. A database is placed by its licence (decision 9).

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::{App, Client, app_with, unique};

const URL: &str = "http://localhost:8972";

/// A signed-in owner of a fresh team with an app project; its slug.
async fn owner(app: &App, tag: &str) -> (Client, String) {
    let (client, slug, _) = owner_in(app, tag).await;
    (client, slug)
}

/// [`owner`], with the team's id (the workspace).
async fn owner_in(app: &App, tag: &str) -> (Client, String, String) {
    let mut alice = app.sign_in(&unique("databases")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Databases {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("db-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    (
        alice,
        project["slug"].as_str().unwrap().to_owned(),
        team["id"].as_str().unwrap().to_owned(),
    )
}

async fn database_kind(client: &mut Client) -> Value {
    let (status, kinds) = client.call(Method::GET, "/v1/resources/kinds", None).await;
    assert_eq!(status, StatusCode::OK, "{kinds}");
    kinds
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["id"] == "database")
        .cloned()
        .unwrap_or_else(|| panic!("no database kind: {kinds}"))
}

async fn create(client: &mut Client, slug: &str, name: &str, spec: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "database",
                         "name": name, "spec": spec }),
            ),
        )
        .await
}

/// A-H14-17's catalogue half:
/// - With the plugin on, the `database` kind is the plugin's (not provisional) and takes the
///   spec's full schema: roles, logical databases, `url_vars`. The kind's first fields
///   (`size_mib`, `database`) still read, and an unknown field is refused.
/// - `GET /v1/databases/engines` lists the fake engine: versions with their end of life,
///   flavours with licence and class, and managed availability.
/// - A new database is refused a major past its end of life, naming the open one, and so is moving
///   one to it; another change keeps what a database runs.
/// - Control: with the plugin off the provisional kind is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_database_kind_is_the_plugins_and_the_catalogue_lists_its_engines() {
    let Some(app) = app_with(
        URL,
        json!({ "databases": { "enabled": true }, "db-fake": { "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let tag = &ulid::Ulid::new().to_string().to_lowercase()[20..];
    let (mut alice, slug) = owner(&app, tag).await;
    let kind = database_kind(&mut alice).await;
    assert_eq!(kind["provisional"], json!(false), "{kind}");

    let (status, main) = create(
        &mut alice,
        &slug,
        "main",
        json!({ "engine": "fake", "storage_gib": 2,
                "databases": [{ "name": "shop" }],
                "roles": [{ "name": "owner", "kind": "owner" }, { "name": "app", "kind": "app" },
                          { "name": "worker", "kind": "worker", "conn_limit": 4 }],
                "url_vars": { "worker": "WORKER_DATABASE_URL" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{main}");
    let (status, legacy) = create(
        &mut alice,
        &slug,
        "legacy",
        json!({ "engine": "fake", "size_mib": 512, "database": "old" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{legacy}");
    let (status, bad) = create(
        &mut alice,
        &slug,
        "bad",
        json!({ "engine": "fake", "replicas": 3 }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");

    let (status, old) = create(
        &mut alice,
        &slug,
        "old",
        json!({ "engine": "fake", "version": "1" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{old}");
    let text = old.to_string();
    assert!(
        text.contains("end of life") && text.contains("use 2"),
        "{old}"
    );
    let id = main["id"].as_str().unwrap();
    let (status, moved) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": { "engine": "fake", "version": "1" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{moved}");
    assert!(moved.to_string().contains("end of life"), "{moved}");
    let (status, grown) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{id}"),
            Some(json!({ "spec": { "engine": "fake", "storage_gib": 3 } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{grown}");

    let (status, engines) = alice.call(Method::GET, "/v1/databases/engines", None).await;
    assert_eq!(status, StatusCode::OK, "{engines}");
    let fake = engines["engines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["engine"] == "fake")
        .unwrap_or_else(|| panic!("the fake engine: {engines}"));
    assert_eq!(fake["class"], "permissive");
    assert_eq!(fake["managed"], true);
    assert!(
        fake["versions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["major"] == "1" && v["open"] == false),
        "an EOL major is listed closed: {fake}"
    );
    let (status, by_action) = alice
        .call(
            Method::POST,
            "/v1/actions/databases.engines.list",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{by_action}");
    assert_eq!(by_action["engines"], engines["engines"]);

    let Some(off) = app_with(URL, json!({ "databases": { "enabled": false } })).await else {
        return;
    };
    let (mut bob, _) = owner(&off, &format!("{tag}off")).await;
    let kind = database_kind(&mut bob).await;
    assert_eq!(kind["provisional"], json!(true), "{kind}");
}

/// A fake target of the caller's workspace; its id.
async fn own_target(client: &mut Client, name: &str) -> String {
    let (status, target) = client
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": name, "config": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    target["id"].as_str().unwrap().to_owned()
}

async fn place(
    client: &mut Client,
    slug: &str,
    name: &str,
    spec: Value,
    target: &str,
) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "database",
                         "name": name, "spec": spec, "placement": { "target": target } }),
            ),
        )
        .await
}

/// The placement hook and A-H14-2 on the fake engine (decision 9):
/// - A service-restricted flavour (`sspl`) on a platform target is refused with
///   `licence_restricted_on_managed_capacity`, naming the flavour that runs there; a custom
///   image on a platform target is refused with `custom_image_on_managed_capacity`.
/// - On the workspace's own target the same flavour is refused with
///   `licence_needs_acknowledgement` naming `SSPL-1.0`, until a workspace admin acknowledges it
///   (`POST /v1/databases/licences`); then it is placed. The acknowledgement is listed and is the
///   workspace's own: another workspace is still refused.
/// - A network-copyleft flavour (`agpl`) runs anywhere from the upstream image, and is refused
///   everywhere with an `image_override`.
/// - Only a service-restricted id an installed catalogue names takes an acknowledgement, stored
///   in the catalogue's spelling (an unknown id or a whole expression is refused).
/// - Controls: the `standard` flavour on the platform target, the unmodified `agpl` there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one matrix: platform and own targets, before and after an acknowledgement"
)]
async fn a_database_is_placed_by_its_licence() {
    let Some(app) = app_with(
        URL,
        json!({ "databases": { "enabled": true }, "db-fake": { "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let tag = &ulid::Ulid::new().to_string().to_lowercase()[20..];
    let (mut alice, slug, workspace) = owner_in(&app, tag).await;
    let own = own_target(&mut alice, &format!("own-{tag}")).await;
    let mut sam = super::targets::staff(&app).await;
    let (status, created) = sam
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": format!("managed-{tag}"), "scope": "platform" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let managed = created["id"].as_str().unwrap().to_owned();
    let (status, offered) = sam
        .call(
            Method::POST,
            &format!("/v1/compute/targets/{managed}/offers"),
            Some(json!({ "workspace": workspace })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{offered}");

    let sspl = json!({ "engine": "fake", "flavour": "sspl" });
    let custom = format!("registry.example/me/db@sha256:{}", "4".repeat(64));

    // Ever-managed capacity: never a service-restricted licence, never a custom image.
    let (status, refused) = place(&mut alice, &slug, "restricted", sspl.clone(), &managed).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let text = refused.to_string();
    assert!(
        text.contains("licence_restricted_on_managed_capacity")
            && text.contains("flavour `standard`"),
        "{refused}"
    );
    let (status, refused) = place(
        &mut alice,
        &slug,
        "custom",
        json!({ "engine": "fake", "image_override": custom }),
        &managed,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("custom_image_on_managed_capacity"),
        "{refused}"
    );
    // The controls on the platform target: a permissive flavour, an unmodified network-copyleft one.
    let (status, placed) = place(
        &mut alice,
        &slug,
        "plain",
        json!({ "engine": "fake" }),
        &managed,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
    let (status, placed) = place(
        &mut alice,
        &slug,
        "agpl",
        json!({ "engine": "fake", "flavour": "agpl" }),
        &managed,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
    // A modified network-copyleft image: refused on the workspace's own target too.
    let (status, refused) = place(
        &mut alice,
        &slug,
        "agpl-mod",
        json!({ "engine": "fake", "flavour": "agpl", "image_override": custom }),
        &own,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("licence_modified_network_copyleft"),
        "{refused}"
    );

    // The workspace's own target: after an acknowledgement of the one SPDX id.
    let (status, refused) = place(&mut alice, &slug, "restricted", sspl.clone(), &own).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let text = refused.to_string();
    assert!(
        text.contains("licence_needs_acknowledgement") && text.contains("`SSPL-1.0`"),
        "{refused}"
    );
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/databases/licences",
            Some(json!({ "spdx": "MIT" })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "only a restricted licence: {refused}"
    );
    // An id no catalogue names, and a whole expression: `classify` calls both restricted (it fails
    // closed), but only an id a catalogue names takes an acknowledgement.
    for asked in ["Not-A-Licence-1.0", "(MIT) AND (SSPL-1.0)"] {
        let (status, refused) = alice
            .call(
                Method::POST,
                "/v1/databases/licences",
                Some(json!({ "spdx": asked })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{asked}: {refused}");
    }
    let (status, acked) = alice
        .call(
            Method::POST,
            "/v1/databases/licences",
            Some(json!({ "spdx": "sspl-1.0" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{acked}");
    assert_eq!(
        acked["spdx"], "SSPL-1.0",
        "the catalogue's spelling: {acked}"
    );
    assert_eq!(acked["class"], "service-restricted", "{acked}");
    let (status, again) = alice
        .call(
            Method::POST,
            "/v1/databases/licences",
            Some(json!({ "spdx": "SSPL-1.0" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        again["accepted_at"], acked["accepted_at"],
        "the first one stays"
    );
    let (status, listed) = alice
        .call(Method::GET, "/v1/databases/licences", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["licences"][0]["spdx"], "SSPL-1.0", "{listed}");
    assert_eq!(
        listed["licences"].as_array().map(Vec::len),
        Some(1),
        "nothing refused was kept: {listed}"
    );
    let (status, placed) = place(&mut alice, &slug, "restricted", sspl.clone(), &own).await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
    // Still never on the platform target.
    let (status, refused) = place(&mut alice, &slug, "restricted2", sspl.clone(), &managed).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    // Another workspace's acknowledgements are its own.
    let (mut bob, bob_slug, _) = owner_in(&app, &format!("{tag}b")).await;
    let bobs = own_target(&mut bob, &format!("own-{tag}b")).await;
    let (status, refused) = place(&mut bob, &bob_slug, "restricted", sspl, &bobs).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("licence_needs_acknowledgement"),
        "{refused}"
    );
}

/// A manifest with one worker and one database of `engine`.
fn ledger(engine: &str) -> Value {
    json!({
        "schema_version": 2, "id": "ledger", "name": "Ledger", "modes": ["global"],
        "images": { "ledger": "registry.example.com/acme/ledger" },
        "processes": [{ "name": "worker", "image": "ledger",
            "replicas": { "dev": 1, "stage": 1, "prod": 1 },
            "resources": { "requests": { "cpu": "50m", "memory": "64Mi" },
                           "limits": { "cpu": "250m", "memory": "128Mi" } } }],
        "databases": [{ "name": "db", "engine": engine }]
    })
}

/// A database a manifest declares is placed on its environment's default placement only as `create`
/// would place it. A manifest import never stores that placement unchecked.
/// - The default placement is a target without volumes: the database (its data volume) is refused
///   naming the capability, and no such database exists.
/// - Control: on a target that has every capability the same manifest imports, and the database
///   is placed there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declared_database_is_placed_as_a_created_one() {
    let Some(app) = app_with(
        URL,
        json!({ "databases": { "enabled": true }, "db-fake": { "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let tag = &ulid::Ulid::new().to_string().to_lowercase()[20..];
    let (mut alice, slug) = owner(&app, tag).await;
    let (status, narrow) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(
                json!({ "kind": "fake", "name": format!("narrow-{tag}"), "config": {
                "capabilities": { "arch": ["x86_64"], "protocols": { "tcp": true, "http": true },
                                  "max_replicas": 2 } } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{narrow}");
    let full = own_target(&mut alice, &format!("full-{tag}")).await;
    let (status, envs) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{envs}");
    let production = envs
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "production")
        .unwrap_or_else(|| panic!("{envs}"))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let default_on = |target: &str| json!({ "default_placement": { "target": target } });
    let import = json!({ "project": slug, "manifest": ledger("fake"), "plan": false });

    let (status, env) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/environments/{production}"),
            Some(default_on(narrow["id"].as_str().unwrap())),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{env}");
    let (status, refused) = alice
        .call(Method::POST, "/v1/resources/import", Some(import.clone()))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("capability `volumes`"),
        "{refused}"
    );
    let databases = |listed: &Value| -> Vec<Value> {
        listed
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter(|r| r["kind"] == "database" && r["environment"] == "production")
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    let (status, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/resources?project={slug}&environment=production"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(databases(&listed).is_empty(), "{listed}");

    let (status, env) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/environments/{production}"),
            Some(default_on(&full)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{env}");
    let (status, applied) = alice
        .call(Method::POST, "/v1/resources/import", Some(import))
        .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let (status, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/resources?project={slug}&environment=production"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let placed = databases(&listed);
    assert_eq!(placed.len(), 1, "{listed}");
    assert_eq!(placed[0]["placement"]["target"], full, "{listed}");
}

/// `db-postgres` is on by default.
/// - `GET /v1/databases/engines` lists `postgres`: 15 to 18 with 18 the default, its four
///   flavours with their classes (`postgis` copyleft), all on Ever-managed capacity.
/// - A `vector` database placed on the workspace's own target compiles through the driver (the
///   placement holds its workload, a data volume and a container option, against the target), and a
///   rollout's release keeps its `postgresql.conf` and `pg_hba.conf`.
/// - A version the catalogue lacks names the ones it has; `timescale` on 15 is refused the same
///   way, placed or not, and so is an extension its flavour lacks, naming the one that carries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_postgres_database_compiles_through_its_driver() {
    let Some(app) = app_with(URL, json!({ "databases": { "enabled": true } })).await else {
        return;
    };
    let tag = &ulid::Ulid::new().to_string().to_lowercase()[20..];
    let (mut alice, slug) = owner(&app, tag).await;
    let (status, engines) = alice.call(Method::GET, "/v1/databases/engines", None).await;
    assert_eq!(status, StatusCode::OK, "{engines}");
    let postgres = engines["engines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["engine"] == "postgres")
        .unwrap_or_else(|| panic!("postgres: {engines}"));
    assert_eq!(postgres["default_version"], "18", "{postgres}");
    let flavours: Vec<&str> = postgres["flavours"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert_eq!(flavours, ["standard", "postgis", "vector", "timescale"]);
    assert_eq!(postgres["flavours"][1]["class"], "copyleft", "{postgres}");
    assert!(
        postgres["flavours"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["managed"] == true),
        "{postgres}"
    );

    let own = own_target(&mut alice, &format!("own-{tag}")).await;
    let (status, placed) = place(
        &mut alice,
        &slug,
        "vectors",
        json!({ "engine": "postgres", "flavour": "vector", "storage_gib": 5,
                "databases": [{ "name": "search", "extensions": ["vector"] }] }),
        &own,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
    // Its release keeps the driver's files through the configuration binding.
    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": placed["id"] })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let release = started["deployment"]["releaseId"].as_str().unwrap();
    let (status, r) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/releases/{release}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{r}");
    let files = r["workload"]["processes"][0]["files"].as_array().unwrap();
    let paths: Vec<&str> = files
        .iter()
        .map(|f| f["mount_path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "/etc/postgresql/pg_hba.conf",
            "/etc/postgresql/postgresql.conf"
        ],
        "{r}"
    );
    assert!(
        files[1]["content"]
            .as_str()
            .unwrap()
            .contains("shared_preload_libraries = 'pg_stat_statements'"),
        "{r}"
    );
    // Spec 035 decision 11: the release also carries what an operator runs it from on a cluster,
    // its Secrets by reference only.
    let kinds: Vec<&str> = r["workload"]["cluster_objects"]
        .as_array()
        .unwrap_or_else(|| panic!("cluster objects: {r}"))
        .iter()
        .map(|o| o["kind"].as_str().unwrap())
        .collect();
    assert!(
        kinds.contains(&"Cluster") && kinds.contains(&"Secret"),
        "{kinds:?}"
    );
    for (spec, why) in [
        (
            json!({ "engine": "postgres", "version": "14" }),
            "a major the catalogue lacks",
        ),
        (
            json!({ "engine": "postgres", "version": "15", "flavour": "timescale" }),
            "TimescaleDB from 16",
        ),
    ] {
        let (status, refused) = place(&mut alice, &slug, "nope", spec.clone(), &own).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {refused}");
        assert!(refused.to_string().contains("/version"), "{why}: {refused}");
        let (status, refused) = create(&mut alice, &slug, "nope", spec).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{why}, unplaced: {refused}"
        );
        assert!(
            refused.to_string().contains("/version"),
            "{why}, unplaced: {refused}"
        );
    }
    let (status, ext) = create(
        &mut alice,
        &slug,
        "nope",
        json!({ "engine": "postgres", "databases": [{ "name": "geo", "extensions": ["postgis"] }] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{ext}");
    assert!(ext.to_string().contains("`postgis` carries it"), "{ext}");
}

/// Credentials and outputs:
/// - After a postgres database is created, the `databases.credentials` consumer writes its
///   credentials; an app's `${{ main.url }}` is secret in the app's configuration, and its pinned
///   piece materializes to `app`'s URL on the environment's internal host, with a 40-character
///   alphanumeric password. `main.host`, `main.port`, `main.database` and `main.user` are plain.
/// - The database's release pins its superuser's password to the database's own slot, and holds
///   no value: the URL's password appears nowhere in it.
/// - A change of the database writes nothing anew: the URL materializes to the same value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_databases_credentials_are_made_and_its_outputs_resolve() {
    use ever_one_secrets_api::config::{ConfigResolver, ResolveRequest};

    let Some(app) = app_with(URL, json!({ "databases": { "enabled": true } })).await else {
        return;
    };
    let tag = &ulid::Ulid::new().to_string().to_lowercase()[20..];
    let (mut alice, slug, team) = owner_in(&app, tag).await;
    let own = own_target(&mut alice, &format!("own-{tag}")).await;
    let (status, db) = place(
        &mut alice,
        &slug,
        "main",
        json!({ "engine": "postgres", "storage_gib": 5 }),
        &own,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{db}");
    app.drain_consumers().await;

    let digest = format!("sha256:{}", "a".repeat(64));
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": slug, "environment": "production", "kind": "app", "name": "web",
                         "spec": { "image": format!("ghcr.io/acme/web@{digest}"),
                                   "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }] } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    for (name, value) in [
        ("DATABASE_URL", "${{ main.url }}"),
        ("DB_HOST", "${{ main.host }}"),
        ("DB_PORT", "${{ main.port }}"),
        ("DB_NAME", "${{ main.database }}"),
        ("DB_USER", "${{ main.user }}"),
    ] {
        let (status, set) = alice
            .call(
                Method::POST,
                "/v1/secrets/variables",
                Some(json!({ "resource": web, "name": name, "value": value })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{name}: {set}");
    }
    let (status, config) = alice
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{web}/config?phase=runtime"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{config}");
    let shown = |name: &str| {
        config["env"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .map_or_else(
                || panic!("{name}: {config}"),
                |v| v["value"].as_str().unwrap().to_owned(),
            )
    };
    assert_eq!(
        shown("DATABASE_URL"),
        "<set>",
        "a secret output stays secret"
    );
    assert_eq!(shown("DB_HOST"), "main.production.internal");
    assert_eq!(shown("DB_PORT"), "5432");
    assert_eq!(shown("DB_NAME"), "main");
    assert_eq!(shown("DB_USER"), "main_app_a");

    let resolver = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ConfigResolver>()
        .unwrap();
    let workspace = team.parse().unwrap();
    let url = || async {
        let config = resolver
            .resolve(&ResolveRequest::runtime(workspace, web.clone()))
            .await
            .unwrap();
        let pieces = &config.get("DATABASE_URL").unwrap().secret;
        resolver
            .materialize(workspace, pieces)
            .await
            .unwrap()
            .expose()
            .to_owned()
    };
    let first = url().await;
    let password = first
        .strip_prefix("postgresql://main_app_a:")
        .and_then(|rest| rest.strip_suffix("@main.production.internal:5432/main"))
        .unwrap_or_else(|| panic!("app's URL: {} characters", first.len()));
    assert_eq!(password.len(), 40);
    assert!(password.bytes().all(|b| b.is_ascii_alphanumeric()));

    // The database's release names its superuser's password by address, never by value.
    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": db["id"] })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let release = started["deployment"]["releaseId"].as_str().unwrap();
    let (status, r) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/releases/{release}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{r}");
    let admin = r["workload"]["processes"][0]["env"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "POSTGRES_PASSWORD")
        .cloned()
        .unwrap_or_else(|| panic!("no POSTGRES_PASSWORD: {r}"));
    let address = admin["secret_ref"]["pinned"][0]["secret"]["address"]
        .as_str()
        .unwrap_or_else(|| panic!("pinned: {admin}"));
    assert!(address.ends_with(".production.main/_/ADMIN"), "{address}");
    assert!(!r.to_string().contains(password), "no value in a release");

    let (status, grown) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{}", db["id"].as_str().unwrap()),
            Some(json!({ "spec": { "engine": "postgres", "storage_gib": 6 } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{grown}");
    app.drain_consumers().await;
    assert_eq!(url().await, first, "made once");
}

/// Where `needle` is stored in the clear among the places A-H14-6 names: releases, resources,
/// variables, program state, and this workspace's events. Each table is read in one pass, a row
/// as its text.
/// Moves resource `id` onto target `to`.
async fn move_to(client: &mut Client, id: &str, to: &str) {
    let (status, moved) = client
        .call(
            Method::POST,
            &format!("/v1/resources/{id}/move"),
            Some(json!({ "placement": { "target": to } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
}

async fn held_in(app: &App, workspace: &str, needle: &str) -> Vec<&'static str> {
    let mut found = Vec::new();
    for (table, scope) in [
        ("p_resources.releases", ""),
        ("p_resources.resources", ""),
        ("p_secrets.variables", ""),
        ("public.one_program", ""),
        ("public.one_program_event", ""),
        ("public.one_outbox", " AND strpos(r.topic, $2) > 0"),
    ] {
        let (schema, name) = table.split_once('.').unwrap();
        let held: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM \"{schema}\".\"{name}\" r \
              WHERE strpos((r.*)::text, $1) > 0{scope}"
        )))
        .bind(needle)
        .bind(workspace)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        if held > 0 {
            found.push(table);
        }
    }
    found
}

/// `databases.create` and A-H14-6:
/// - Through `/v1/actions/databases.create`, a postgres database without a version is stored
///   naming major 18 and the `standard` flavour; the answer is the resource with its outputs as
///   references (`${{ main.url }}`); the same `request_key` answers the same database.
/// - Its credentials are made before the answer: an app's `DATABASE_URL` set from the answer's
///   reference materializes with no consumer run.
/// - A-H14-6: after a rollout of the database and the consumers' run, neither the password nor
///   the URL is held in the clear in releases, resources, variables, program state or the
///   workspace's events; a password planted in a label is found (the scan's control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_database_made_through_databases_create_names_its_major_and_holds_no_password() {
    use ever_one_secrets_api::config::{ConfigResolver, ResolveRequest};

    let Some(app) = app_with(URL, json!({ "databases": { "enabled": true } })).await else {
        return;
    };
    let tag = &ulid::Ulid::new().to_string().to_lowercase()[20..];
    let (mut alice, slug, team) = owner_in(&app, tag).await;
    let own = own_target(&mut alice, &format!("own-{tag}")).await;
    let input = json!({ "input": {
        "project": slug, "environment": "production", "name": "main",
        "spec": { "engine": "postgres", "storage_gib": 5 },
        "placement": { "target": own }, "request_key": format!("create-{tag}") } });
    let (status, db) = alice
        .call(
            Method::POST,
            "/v1/actions/databases.create",
            Some(input.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{db}");
    assert_eq!(db["spec"]["version"], "18", "{db}");
    assert_eq!(db["spec"]["flavour"], "standard", "{db}");
    assert_eq!(db["outputs"]["url"], "${{ main.url }}", "{db}");
    for output in ["host", "port", "database", "user", "password", "owner_url"] {
        assert_eq!(
            db["outputs"][output],
            format!("${{{{ main.{output} }}}}"),
            "{db}"
        );
    }
    let (status, again) = alice
        .call(Method::POST, "/v1/actions/databases.create", Some(input))
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        again["id"], db["id"],
        "the same request key, the same database"
    );

    let digest = format!("sha256:{}", "a".repeat(64));
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": slug, "environment": "production", "kind": "app", "name": "web",
                         "spec": { "image": format!("ghcr.io/acme/web@{digest}"),
                                   "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }] } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    let (status, set) = alice
        .call(
            Method::POST,
            "/v1/secrets/variables",
            Some(json!({ "resource": web, "name": "DATABASE_URL", "value": db["outputs"]["url"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    let resolver = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ConfigResolver>()
        .unwrap();
    let workspace = team.parse().unwrap();
    let config = resolver
        .resolve(&ResolveRequest::runtime(workspace, web.clone()))
        .await
        .unwrap();
    let url = resolver
        .materialize(workspace, &config.get("DATABASE_URL").unwrap().secret)
        .await
        .unwrap()
        .expose()
        .to_owned();
    let password = url
        .strip_prefix("postgresql://main_app_a:")
        .and_then(|rest| rest.strip_suffix("@main.production.internal:5432/main"))
        .unwrap_or_else(|| panic!("made before the answer: {} characters", url.len()))
        .to_owned();
    assert_eq!(password.len(), 40);

    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": db["id"] })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    app.drain_consumers().await;
    for (what, needle) in [("the password", &password), ("the URL", &url)] {
        let held = held_in(&app, &team, needle).await;
        assert!(held.is_empty(), "{what} in the clear in {held:?}");
    }

    // The scan's control: a password planted in a label is found.
    let (status, planted) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{web}"),
            Some(json!({ "labels": { "planted": password } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{planted}");
    assert!(
        held_in(&app, &team, &password)
            .await
            .contains(&"p_resources.resources"),
        "the scan finds a planted value"
    );
}

/// The values and kept versions in a database's credential slot.
async fn slot_rows(app: &App, workspace: &str, slot: &str) -> (i64, i64) {
    let count = |table: &'static str| {
        sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM p_secrets_ever.{table} WHERE workspace_id::text = $1 AND scope = $2"
        )))
        .bind(workspace)
        .bind(slot)
        .fetch_one(app.inspect())
    };
    (
        count("secret_values").await.unwrap(),
        count("secret_versions").await.unwrap(),
    )
}

/// A purged database's credentials are erased from the backend, versions included; a deleted one (a
/// tombstone that may be restored) keeps them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_purged_databases_credentials_are_erased() {
    let Some(app) = app_with(URL, json!({ "databases": { "enabled": true } })).await else {
        return;
    };
    let tag = &ulid::Ulid::new().to_string().to_lowercase()[20..];
    let (mut alice, slug, team) = owner_in(&app, tag).await;
    // A data-bearing resource in a protected environment refuses destroy unless told otherwise.
    let (status, db) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "database",
                         "name": "gone", "spec": { "engine": "postgres" },
                         "prevent_destroy": false }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{db}");
    app.drain_consumers().await;
    let id = db["id"].as_str().unwrap().to_owned();
    let slot = format!("db_{}.production.gone", db["project_id"].as_str().unwrap());
    let (values, _) = slot_rows(&app, &team, &slot).await;
    assert!(values >= 6, "made: {values}");

    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    app.drain_consumers().await;
    assert_eq!(
        slot_rows(&app, &team, &slot).await.0,
        values,
        "a tombstone keeps them"
    );

    // Its grace period over, and its destroy confirmed (a data-bearing tombstone is purged only
    // with a confirmation recorded).
    sqlx::query(
        "UPDATE p_resources.resources
            SET purge_after = now() - interval '1 minute',
                destroy_confirmed = '{\"by\": \"e2e\"}'::jsonb
          WHERE id = $1",
    )
    .bind(&id)
    .execute(app.inspect())
    .await
    .unwrap();
    super::run_job(&app, "resources.purge").await;
    app.drain_consumers().await;
    assert_eq!(slot_rows(&app, &team, &slot).await, (0, 0), "erased");
}

/// A database placed on an attached cluster answers at its operator's read-write Service in the
/// namespace an apply uses. Made unplaced, its URL names `main.production.internal` (the control);
/// placed on the cluster, `main.host` names `main-rw.<namespace>.svc`, `main.port` stays 5432, and
/// the stored URL is rewritten to that host with its login and password kept. An app in the same
/// namespace takes the database's address outputs; on another cluster it is refused them (`host`,
/// `url`) by name, at resolution and at release, while `port` still crosses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_a_cluster_a_database_answers_at_its_operators_service() {
    use ever_one_k8s_apply::testing::FakeApiServer;
    use ever_one_secrets_api::config::{ConfigResolver, ResolveRequest};

    use super::kubernetes::{PLANTED, cluster, enterprise_team, kubeconfig, published};

    let Some(app) = app_with(
        URL,
        json!({ "databases": { "enabled": true },
                "kubernetes": { "allow_private_api_servers": true } }),
    )
    .await
    else {
        return;
    };
    // A cluster that runs the operator (discovery names it by the group it serves).
    let fake = FakeApiServer::new();
    let small = cluster(published(&[]));
    fake.answer_with(move |call| {
        if call.path == "/apis" {
            return Some((
                StatusCode::OK,
                json!({ "groups": [{ "name": "apps" }, { "name": "autoscaling" },
                                   { "name": "metrics.k8s.io" }, { "name": "gateway.networking.k8s.io" },
                                   { "name": "postgresql.cnpg.io" }] }),
            ));
        }
        small(call)
    });
    let (server, ca) = fake.serve_tls().await;
    let mut alice = app.sign_in(&unique("dbcluster")).await;
    let team = enterprise_team(&app, &mut alice).await;
    let tag = &ulid::Ulid::new().to_string().to_lowercase()[20..];
    let (status, attached) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": format!("pg-{tag}"),
                         "kubeconfig": kubeconfig(&server, &ca, PLANTED) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{attached}");
    let target = attached["id"].as_str().unwrap().to_owned();
    app.drive_program(attached["program"].as_str().unwrap())
        .await;
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("dbc-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, db) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "database",
                         "name": "main", "spec": { "engine": "postgres", "storage_gib": 5 } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{db}");
    let db = db["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;

    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app", "name": "web",
                         "spec": { "image": format!("ghcr.io/acme/web@sha256:{}", "b".repeat(64)),
                                   "processes": [{ "name": "web" }] } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    for (name, value) in [
        ("DATABASE_URL", "${{ main.url }}"),
        ("DB_HOST", "${{ main.host }}"),
        ("DB_PORT", "${{ main.port }}"),
    ] {
        let (status, set) = alice
            .call(
                Method::POST,
                "/v1/secrets/variables",
                Some(json!({ "resource": web, "name": name, "value": value })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{name}: {set}");
    }
    let resolver = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ConfigResolver>()
        .unwrap();
    let workspace = team.parse().unwrap();
    let url = || async {
        let config = resolver
            .resolve(&ResolveRequest::runtime(workspace, web.clone()))
            .await
            .unwrap();
        resolver
            .materialize(workspace, &config.get("DATABASE_URL").unwrap().secret)
            .await
            .unwrap()
            .expose()
            .to_owned()
    };
    let before = url().await;
    let password = before
        .strip_prefix("postgresql://main_app_a:")
        .and_then(|rest| rest.strip_suffix("@main.production.internal:5432/main"))
        .unwrap_or_else(|| panic!("unplaced: {} characters", before.len()))
        .to_owned();

    let (status, placed) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{db}/move"),
            Some(json!({ "placement": { "target": target } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{placed}");
    app.drain_consumers().await;
    let (status, config) = alice
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{web}/config?phase=runtime"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{config}");
    let shown = |name: &str| {
        config["env"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .map_or_else(
                || panic!("{name}: {config}"),
                |v| v["value"].as_str().unwrap().to_owned(),
            )
    };
    let host = shown("DB_HOST");
    assert!(
        host.strip_prefix("main-rw.ever-")
            .and_then(|rest| rest.strip_suffix(".svc"))
            .is_some(),
        "the operator's read-write Service in the environment's namespace: {host}"
    );
    assert_eq!(shown("DB_PORT"), "5432");

    let after = url().await;
    assert_eq!(
        after,
        format!("postgresql://main_app_a:{password}@{host}:5432/main"),
        "the stored URL is rewritten to the same host, its login and password kept"
    );

    // A consumer in the database's namespace takes its address outputs.
    move_to(&mut alice, &web, &target).await;
    app.drain_consumers().await;
    assert_eq!(url().await, after, "the same namespace of the same cluster");

    // One on another cluster is refused them by name, with where each side runs; a plain value
    // (`port`) still crosses.
    let other_fake = FakeApiServer::new();
    let other_cluster = cluster(published(&[]));
    other_fake.answer_with(move |call| other_cluster(call));
    let (other_server, other_ca) = other_fake.serve_tls().await;
    let (status, other) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({ "name": format!("apps-{tag}"),
                         "kubeconfig": kubeconfig(&other_server, &other_ca, PLANTED) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{other}");
    let elsewhere = other["id"].as_str().unwrap().to_owned();
    app.drive_program(other["program"].as_str().unwrap()).await;
    move_to(&mut alice, &web, &elsewhere).await;
    app.drain_consumers().await;
    let (status, refused) = alice
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{web}/config?phase=runtime"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let why = refused.to_string();
    for output in ["main.url", "main.host"] {
        assert!(
            why.contains(&format!(
                "out-of-cluster: `{output}` answers only inside namespace `"
            )) && why.contains("runs on another target"),
            "{output}: {why}"
        );
    }
    assert!(!why.contains("`main.port`"), "a plain value crosses: {why}");

    // At release: a spec whose `refs` name an address output, placed on the other cluster.
    let (status, api) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app", "name": "api",
                         "placement": { "target": elsewhere },
                         "spec": { "image": format!("ghcr.io/acme/api@sha256:{}", "c".repeat(64)),
                                   "processes": [{ "name": "api",
                                                   "refs": { "DB_HOST": "main.host",
                                                             "DB_PORT": "main.port" } }] } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{api}");
    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();
    let release = |id: String| {
        let releases = releases.clone();
        async move {
            releases
                .create_from_spec(ever_one_resources_api::slots::SpecRelease {
                    resource_id: id,
                    reason: Some("deploy".into()),
                    ..ever_one_resources_api::slots::SpecRelease::default()
                })
                .await
        }
    };
    let why = release(api["id"].as_str().unwrap().to_owned())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        why.contains("out-of-cluster: `main.host` answers only inside namespace `")
            && !why.contains("main.port"),
        "{why}"
    );
    // The control: the same spec on the database's cluster releases.
    move_to(&mut alice, api["id"].as_str().unwrap(), &target).await;
    release(api["id"].as_str().unwrap().to_owned())
        .await
        .unwrap();
}
