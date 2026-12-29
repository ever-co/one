//! Sources end to end (spec 029 / H08) on the assembled app, the fake Git host and real Postgres.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::{App, Client, app, unique};

/// A signed-in team owner with a fresh team and an app project; `(client, account, slug)`.
async fn owner_with_project(app: &App, tag: &str) -> (Client, String, String) {
    let mut alice = app.sign_in(&unique("sources")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Sources {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("src-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    (alice, account, slug)
}

/// A repository on the fake host holding `files` on `main` (the process's one fake host).
pub(super) fn create_fake_repo(name: &str, files: &[(&str, &str)]) {
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with("fake-org", name, files)
        .expect("a fresh repository");
}

pub(super) async fn push(
    client: &mut Client,
    repo: &str,
    branch: &str,
    files: Value,
    message: &str,
    extra: Value,
) -> String {
    let mut body = json!({ "owner": "fake-org", "repo": repo, "branch": branch, "files": files,
                           "message": message });
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        b.extend(e.clone());
    }
    let (status, out) = client
        .call(Method::POST, "/v1/vcs-fake/push", Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    out["head"].as_str().unwrap().to_owned()
}

/// The `source.*` events appended for a resource, oldest first: `(type, data)`.
async fn source_events(pool: &sqlx::PgPool, resource: &str) -> Vec<(String, Value)> {
    sqlx::query_as::<_, (String, Value)>(
        "SELECT event_type, data FROM one_outbox
          WHERE topic LIKE 'sources:%' AND event_type LIKE 'source.%'
            AND data->>'resource_id' = $1 ORDER BY created_at, id",
    )
    .bind(resource)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn changed_commits(pool: &sqlx::PgPool, resource: &str) -> Vec<String> {
    source_events(pool, resource)
        .await
        .into_iter()
        .filter(|(t, _)| t == "source.changed")
        .map(|(_, d)| d["commit"].as_str().unwrap().to_owned())
        .collect()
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

pub(super) async fn create_resource(
    client: &mut Client,
    slug: &str,
    name: &str,
    source: Value,
) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app",
                         "name": name, "spec": { "source": source } }),
            ),
        )
        .await
}

/// A-H08-5: linking needs the host's proof (an installation the person's token does not list is
/// refused; a listed one is the control), the credential is sealed and never shown, and a source
/// through another workspace's connection is refused at the API (and so at the action layer, which
/// the route runs).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connections_need_proof_and_serve_only_their_workspace() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, account, _slug) = owner_with_project(&app, &tag).await;

    // The person's token lists another installation only: refused, nothing stored.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/installations",
            Some(json!({ "account": account, "installations": ["someone-else"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refused["reason"], "link-refused", "{refused}");
    let (_, listed) = alice
        .call(Method::GET, "/v1/sources/connections", None)
        .await;
    assert_eq!(listed, json!([]), "a refused link stores nothing");

    // Control: the installation listed links.
    alice
        .call(
            Method::POST,
            "/v1/vcs-fake/installations",
            Some(json!({ "account": account, "installations": ["fake-installation"] })),
        )
        .await;
    let con = connect_fake(&mut alice).await;
    assert!(ever_one_resources_api::ids::is_id(&con, "con"), "{con}");
    let (status, again) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert_eq!(again["reason"], "already-linked");

    // A token connection: the credential is sealed, and no surface shows it. (A token must see
    // a repository: the test makes one rather than count on another test's.)
    create_fake_repo(
        &format!("proof-{}", ulid::Ulid::new().to_string().to_lowercase()),
        &[("a.txt", "a")],
    );
    let secret = format!("tok-{}", ulid::Ulid::new());
    let (status, token_con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "token", "token": secret, "label": "CI bot" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{token_con}");
    assert!(!token_con.to_string().contains(&secret), "{token_con}");
    let (_, listed) = alice
        .call(Method::GET, "/v1/sources/connections", None)
        .await;
    assert!(!listed.to_string().contains(&secret));
    assert_eq!(listed.as_array().unwrap().len(), 2, "{listed}");
    let stored: Option<String> =
        sqlx::query_scalar("SELECT credential_sealed FROM p_sources.connections WHERE id = $1")
            .bind(token_con["id"].as_str().unwrap())
            .fetch_one(pool)
            .await
            .unwrap();
    let stored = stored.expect("a token is kept sealed");
    assert!(!stored.contains(&secret), "sealed, not plain");
    let leaked: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM one_outbox WHERE strpos(data::text, $1) > 0)
              + (SELECT count(*) FROM one_audit WHERE strpos(data::text, $1) > 0)",
    )
    .bind(&secret)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(leaked, 0, "the token is in no event and no audit row");
    // A token the host refuses is not linked.
    let (status, bad) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "token", "token": "fake-bad-token" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{bad}");

    // Another workspace cannot bind through alice's connection; its own connection is the control.
    let other = format!("{tag}b");
    let (mut bob, _, bob_slug) = owner_with_project(&app, &other).await;
    let repo = format!("cross-{tag}");
    create_fake_repo(&repo, &[("README.md", "x")]);
    let source = |c: &str| json!({ "kind": "git", "connection": c, "repo": format!("fake-org/{repo}"), "ref": { "branch": "main" } });
    let (status, refused) = create_resource(&mut bob, &bob_slug, "web", source(&con)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused["detail"]
            .as_str()
            .unwrap()
            .contains("/source/connection"),
        "{refused}"
    );
    let (status, browse) = bob
        .call(
            Method::GET,
            &format!("/v1/sources/connections/{con}/branches?repo=fake-org/{repo}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{browse}");
    let bob_con = connect_fake(&mut bob).await;
    let (status, ok) = create_resource(&mut bob, &bob_slug, "web", source(&bob_con)).await;
    assert_eq!(status, StatusCode::CREATED, "{ok}");

    // Alice browses through her connection.
    let (status, branches) = alice
        .call(
            Method::GET,
            &format!("/v1/sources/connections/{con}/branches?repo=fake-org/{repo}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{branches}");
    assert_eq!(branches[0]["name"], "main", "{branches}");
    let (status, tree) = alice
        .call(
            Method::GET,
            &format!("/v1/sources/connections/{con}/tree?repo=fake-org/{repo}&ref=main"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tree}");
    assert_eq!(tree[0]["path"], "README.md", "{tree}");
    let (status, found) = alice
        .call(
            Method::GET,
            &format!("/v1/sources/connections/{con}/repos?query={repo}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found.as_array().unwrap().len(), 1, "{found}");

    // A connection in use cannot be unlinked; an unused one can.
    app.drain_consumers().await;
    let (status, in_use) = bob
        .call(
            Method::DELETE,
            &format!("/v1/sources/connections/{bob_con}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{in_use}");
    assert_eq!(in_use["reason"], "connection-in-use");
    let tid = token_con["id"].as_str().unwrap();
    let (status, gone) = alice
        .call(
            Method::DELETE,
            &format!("/v1/sources/connections/{tid}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    let erased: Option<String> =
        sqlx::query_scalar("SELECT credential_sealed FROM p_sources.connections WHERE id = $1")
            .bind(tid)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(
        erased.is_none(),
        "an unlinked connection keeps no credential"
    );
}

/// A-H08-3 on the existing fake host, A-H08-4: the monorepo scenario — a push touching only the api
/// changes only `api`; skip markers suppress an automatic trigger but not a manual resolution; a
/// redelivery triggers once; a truncated payload uses compare, and compare unavailable counts as
/// changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pushes_route_by_watch_paths_and_skip_markers() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("mono-{tag}");
    create_fake_repo(
        &repo,
        &[
            ("apps/api/src/main.rs", "fn main() {}"),
            ("apps/web/index.ts", "x"),
            ("packages/ui/button.tsx", "b"),
        ],
    );
    let git = |root: &str, watch: Value| {
        json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                "ref": { "branch": "main" }, "root_dir": root, "watch_paths": watch })
    };
    let (status, api) = create_resource(&mut alice, &slug, "api", git("apps/api", json!([]))).await;
    assert_eq!(status, StatusCode::CREATED, "{api}");
    let (status, web) = create_resource(
        &mut alice,
        &slug,
        "web",
        git("apps/web", json!(["apps/web/**", "packages/ui/**"])),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let (api, web) = (
        api["id"].as_str().unwrap().to_owned(),
        web["id"].as_str().unwrap().to_owned(),
    );
    app.drain_consumers().await;
    let (status, check) = alice
        .call(Method::GET, &format!("/v1/sources/resources/{web}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{check}");
    assert_eq!(check["health"], "ok", "{check}");
    assert!(
        check["repo_external_id"].is_string(),
        "bound by the host's id: {check}"
    );

    // Only the api changed.
    let c1 = push(
        &mut alice,
        &repo,
        "main",
        json!({ "apps/api/src/main.rs": "fn main() { 1; }" }),
        "api",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(changed_commits(pool, &api).await, std::slice::from_ref(&c1));
    assert!(
        changed_commits(pool, &web).await.is_empty(),
        "web is not touched"
    );
    let (_, ev) = &source_events(pool, &api).await[0];
    assert_eq!(ev["matched_paths"], json!(["apps/api/src/main.rs"]), "{ev}");
    assert_eq!(ev["ref"], "refs/heads/main");

    // A shared package changes web only.
    let c2 = push(
        &mut alice,
        &repo,
        "main",
        json!({ "packages/ui/button.tsx": "c" }),
        "ui",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(changed_commits(pool, &web).await, std::slice::from_ref(&c2));
    assert_eq!(changed_commits(pool, &api).await, std::slice::from_ref(&c1));

    // A skip marker: no automatic trigger…
    let c3 = push(
        &mut alice,
        &repo,
        "main",
        json!({ "apps/api/src/main.rs": "v3" }),
        "chore [skip deploy]",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &api).await,
        std::slice::from_ref(&c1),
        "suppressed"
    );
    // …while a manual deploy still resolves the head (the control).
    let resolver = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_vcs_api::SourceResolver>()
        .unwrap();
    let workspace: ever_one_core::WorkspaceId = {
        let w: String = sqlx::query_scalar(
            "SELECT workspace_id FROM p_sources.bindings WHERE resource_id = $1",
        )
        .bind(&api)
        .fetch_one(pool)
        .await
        .unwrap();
        w.parse().unwrap()
    };
    let head = resolver.head(workspace, &api).await.unwrap();
    assert_eq!(head.commit, c3, "manual deploys ignore markers");
    // A marker in a payload without details is read from the host.
    let c4 = push(
        &mut alice,
        &repo,
        "main",
        json!({ "apps/api/x.rs": "x" }),
        "fix [ever skip]",
        json!({ "plain": true }),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &api).await,
        std::slice::from_ref(&c1),
        "{c4} suppressed too"
    );

    // A redelivery of a commit already routed triggers nothing new.
    let c5 = push(
        &mut alice,
        &repo,
        "main",
        json!({ "apps/api/y.rs": "y" }),
        "y",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/redeliver",
            Some(json!({ "owner": "fake-org", "repo": repo, "sha": c5 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    app.drain_consumers().await;
    assert_eq!(changed_commits(pool, &api).await, [c1.clone(), c5.clone()]);

    // A truncated payload: compare decides (only web's paths changed → api untouched).
    let c6 = push(
        &mut alice,
        &repo,
        "main",
        json!({ "apps/web/index.ts": "y" }),
        "web",
        json!({ "truncate": true }),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(changed_commits(pool, &web).await, [c2.clone(), c6.clone()]);
    assert_eq!(changed_commits(pool, &api).await, [c1.clone(), c5.clone()]);

    // Compare unavailable: a truncated push counts as changed for both (the conservative rule).
    alice
        .call(
            Method::POST,
            "/v1/vcs-fake/faults",
            Some(json!({ "compare_unavailable": true })),
        )
        .await;
    let c7 = push(
        &mut alice,
        &repo,
        "main",
        json!({ "README.md": "r" }),
        "docs",
        json!({ "truncate": true }),
    )
    .await;
    app.drain_consumers().await;
    alice
        .call(
            Method::POST,
            "/v1/vcs-fake/faults",
            Some(json!({ "compare_unavailable": false })),
        )
        .await;
    assert_eq!(changed_commits(pool, &api).await.last(), Some(&c7));
    assert_eq!(changed_commits(pool, &web).await.last(), Some(&c7));

    // The topic shows no file path or message.
    let fields: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE topic LIKE 'sources:%' AND data->>'resource_id' = $1",
    )
    .bind(&api)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(
        fields.iter().any(|d| d.get("matched_paths").is_some()),
        "consumers get the paths"
    );
}

/// A-H08-17: a `tag` binding with glob `v*` triggers on `v1.2.0` and not on `release-1` or a branch
/// push; a `commit` binding never triggers automatically while a manual resolution of a commit the
/// repository has works (control) and an unknown one is refused. A-H08-1: a tag is `vcs.tag`,
/// never `vcs.push`. A deleted branch appends `source.ref_deleted`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tags_commits_and_deleted_branches_route_by_their_rules() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("rel-{tag}");
    create_fake_repo(&repo, &[("a.txt", "a")]);
    let full = format!("fake-org/{repo}");
    let (status, rel) = create_resource(
        &mut alice,
        &slug,
        "api",
        json!({ "kind": "git", "connection": con, "repo": full, "ref": { "tag": "v*" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{rel}");
    let rel = rel["id"].as_str().unwrap().to_owned();
    let first = push(
        &mut alice,
        &repo,
        "main",
        json!({ "b.txt": "b" }),
        "b",
        json!({}),
    )
    .await;
    let (status, pinned) = create_resource(
        &mut alice,
        &slug,
        "pinned",
        json!({ "kind": "git", "connection": con, "repo": full, "ref": { "commit": first } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{pinned}");
    let pinned = pinned["id"].as_str().unwrap().to_owned();
    let (status, refused) = create_resource(
        &mut alice,
        &slug,
        "auto-pin",
        json!({ "kind": "git", "connection": con, "repo": full, "ref": { "commit": first }, "auto": "push" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a pinned commit cannot auto-deploy: {refused}"
    );
    let (status, feature) = create_resource(
        &mut alice,
        &slug,
        "feature",
        json!({ "kind": "git", "connection": con, "repo": full, "ref": { "branch": "feature/x" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{feature}");
    let feature = feature["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;

    // A branch push does not trigger the tag binding or the pinned one.
    let second = push(
        &mut alice,
        &repo,
        "main",
        json!({ "c.txt": "c" }),
        "c",
        json!({}),
    )
    .await;
    let tag_at =
        |name: &str| json!({ "owner": "fake-org", "repo": repo, "name": name, "sha": second });
    for name in ["release-1", "v1.2.0"] {
        let (status, body) = alice
            .call(Method::POST, "/v1/vcs-fake/tag", Some(tag_at(name)))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    app.drain_consumers().await;
    let events = source_events(pool, &rel).await;
    let changed: Vec<&Value> = events
        .iter()
        .filter(|(t, _)| t == "source.changed")
        .map(|(_, d)| d)
        .collect();
    assert_eq!(changed.len(), 1, "only v1.2.0: {events:?}");
    assert_eq!(changed[0]["ref"], "refs/tags/v1.2.0");
    assert_eq!(changed[0]["commit"], second.as_str());
    assert!(
        changed_commits(pool, &pinned).await.is_empty(),
        "a pinned commit never triggers"
    );
    // A-H08-1: the tag went out as `vcs.tag` only.
    let as_push: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE event_type = 'vcs.push' AND data->>'repo' = $1
            AND data->>'ref' LIKE 'refs/tags/%'",
    )
    .bind(&repo)
    .fetch_one(pool)
    .await
    .unwrap();
    let as_tag: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE event_type = 'vcs.tag' AND data->>'repo' = $1",
    )
    .bind(&repo)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((as_push, as_tag), (0, 2));

    // Manual resolution of a pinned binding: a commit the repository has works, another is refused.
    let resolver = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_vcs_api::SourceResolver>()
        .unwrap();
    let workspace: ever_one_core::WorkspaceId = {
        let w: String = sqlx::query_scalar(
            "SELECT workspace_id FROM p_sources.bindings WHERE resource_id = $1",
        )
        .bind(&pinned)
        .fetch_one(pool)
        .await
        .unwrap();
        w.parse().unwrap()
    };
    assert_eq!(
        resolver
            .commit(workspace, &pinned, &second)
            .await
            .unwrap()
            .commit,
        second
    );
    assert!(
        resolver
            .commit(workspace, &pinned, &"e".repeat(40))
            .await
            .is_err()
    );
    assert_eq!(
        resolver.head(workspace, &rel).await.unwrap().git_ref,
        "refs/tags/v1.2.0"
    );

    // A feature branch: created, pushed, deleted.
    let f1 = push(
        &mut alice,
        &repo,
        "feature/x",
        json!({ "f.txt": "f" }),
        "f",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(changed_commits(pool, &feature).await, [f1]);
    push(
        &mut alice,
        &repo,
        "feature/x",
        json!({}),
        "",
        json!({ "delete": true }),
    )
    .await;
    app.drain_consumers().await;
    let deleted: Vec<String> = source_events(pool, &feature)
        .await
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert_eq!(deleted, ["source.changed", "source.ref_deleted"]);
}

/// A-H08-13 (fake host): a renamed repository keeps its binding (matched by the host's id), and
/// revoked access sets the binding unavailable and pauses its triggers until a check finds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renames_keep_bindings_and_revoked_access_pauses_them() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("ren-{tag}");
    create_fake_repo(&repo, &[("a.txt", "a")]);
    let (status, res) = create_resource(
        &mut alice,
        &slug,
        "web",
        json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"), "ref": { "branch": "main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let res = res["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;

    let renamed = format!("{repo}-renamed");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/rename",
            Some(json!({ "owner": "fake-org", "repo": repo, "new_repo": renamed })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let c1 = push(
        &mut alice,
        &renamed,
        "main",
        json!({ "b.txt": "b" }),
        "b",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &res).await,
        [c1],
        "found by id after the rename"
    );
    let name: String =
        sqlx::query_scalar("SELECT repo_name FROM p_sources.bindings WHERE resource_id = $1")
            .bind(&res)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(name, renamed, "the new name is recorded");

    // Access revoked: a truncated push needs the host, the host refuses, the binding pauses.
    alice
        .call(
            Method::POST,
            "/v1/vcs-fake/revoke",
            Some(json!({ "owner": "fake-org", "repo": renamed })),
        )
        .await;
    push(
        &mut alice,
        &renamed,
        "main",
        json!({ "c.txt": "c" }),
        "c",
        json!({ "truncate": true, "plain": true }),
    )
    .await;
    app.drain_consumers().await;
    let types: Vec<String> = source_events(pool, &res)
        .await
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert_eq!(types, ["source.changed", "source.unavailable"]);
    let c3 = push(
        &mut alice,
        &renamed,
        "main",
        json!({ "d.txt": "d" }),
        "d",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &res).await.len(),
        1,
        "paused: {c3} does not trigger"
    );
    let (_, check) = alice
        .call(Method::GET, &format!("/v1/sources/resources/{res}"), None)
        .await;
    assert_eq!(check["health"], "unavailable", "{check}");

    // Access back: a check finds the repository again and triggers resume.
    alice
        .call(
            Method::POST,
            "/v1/vcs-fake/revoke",
            Some(json!({ "owner": "fake-org", "repo": renamed, "revoked": false })),
        )
        .await;
    let (_, check) = alice
        .call(Method::GET, &format!("/v1/sources/resources/{res}"), None)
        .await;
    assert_eq!(check["health"], "ok", "{check}");
    let c4 = push(
        &mut alice,
        &renamed,
        "main",
        json!({ "e.txt": "e" }),
        "e",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(changed_commits(pool, &res).await.last(), Some(&c4));

    // Unbinding: a resource whose source is no longer Git loses its binding.
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{res}"),
            Some(json!({ "spec": { "source": { "kind": "none" } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drain_consumers().await;
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_sources.bindings WHERE resource_id = $1")
            .bind(&res)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
}

/// The workspace a binding belongs to (the slots take it).
async fn workspace_of(pool: &sqlx::PgPool, resource: &str) -> ever_one_core::WorkspaceId {
    let w: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_sources.bindings WHERE resource_id = $1")
            .bind(resource)
            .fetch_one(pool)
            .await
            .unwrap();
    w.parse().unwrap()
}

/// A-H08-12 on the fake host, decision 22: a pull request is forwarded once per project with
/// bindings on the repository, with `from_fork` and the author's permission, asked of the host once
/// per head commit and author.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_requests_are_forwarded_per_project_with_the_authors_permission() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("prs-{tag}");
    create_fake_repo(&repo, &[("a.txt", "a")]);
    let full = format!("fake-org/{repo}");
    for name in ["api", "web"] {
        let (status, body) = create_resource(
            &mut alice,
            &slug,
            name,
            json!({ "kind": "git", "connection": con, "repo": full, "ref": { "branch": "main" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    app.drain_consumers().await;
    let project: String = sqlx::query_scalar(
        "SELECT DISTINCT project_id FROM p_sources.bindings WHERE repo_name = $1",
    )
    .bind(&repo)
    .fetch_one(pool)
    .await
    .unwrap();
    let calls = |c: &Value| c["author_permission"].as_u64().unwrap();
    let (_, before) = alice.call(Method::GET, "/v1/vcs-fake/calls", None).await;

    push(
        &mut alice,
        &repo,
        "feature/cart",
        json!({ "b.txt": "b" }),
        "b",
        json!({}),
    )
    .await;
    let pull = |number: u64, action: &str, head: &str, extra: Value| {
        let mut body = json!({ "owner": "fake-org", "repo": repo, "number": number,
                               "action": action, "head": head, "labels": ["preview"] });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        body
    };
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/pull",
            Some(pull(7, "opened", "feature/cart", json!({}))),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The same head again (a label change): the permission comes from the cache.
    alice
        .call(
            Method::POST,
            "/v1/vcs-fake/pull",
            Some(pull(7, "labeled", "feature/cart", json!({}))),
        )
        .await;
    // A fork's pull request by an outsider.
    alice
        .call(
            Method::POST,
            "/v1/vcs-fake/pull",
            Some(pull(
                8,
                "opened",
                "main",
                json!({ "from_fork": true, "author": "mallory" }),
            )),
        )
        .await;
    app.drain_consumers().await;
    let events: Vec<Value> = sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE event_type = 'source.pull_request'
            AND data->>'project_id' = $1 ORDER BY created_at, id",
    )
    .bind(&project)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        events.len(),
        3,
        "one per delivery for the one project: {events:?}"
    );
    assert_eq!(events[0]["number"], 7);
    assert_eq!(events[0]["action"], "opened");
    assert_eq!(events[0]["ref"], "pr:7");
    assert_eq!(events[0]["from_fork"], false);
    assert_eq!(events[0]["author_permission"], "admin");
    assert_eq!(
        events[0]["resource_ids"].as_array().unwrap().len(),
        2,
        "both resources"
    );
    assert_eq!(events[2]["from_fork"], true);
    assert_eq!(events[2]["author_permission"], "read");
    let (_, after) = alice.call(Method::GET, "/v1/vcs-fake/calls", None).await;
    // The counter is the process's (other tests may ask too): at least the two new heads, and
    // the label change asked nothing new.
    assert!(calls(&after) - calls(&before) >= 2);
    let cached: i64 = sqlx::query_scalar(
        // By this test's own connection too: the fake host numbers its repositories from the
        // same start in every process, so an earlier run's rows share the repository key.
        "SELECT count(*) FROM p_sources.pr_permissions p
          WHERE (p.connection_id, p.repo_key) IN (
                SELECT connection_id, repo_external_id FROM p_sources.bindings
                 WHERE repo_name = $1)",
    )
    .bind(&repo)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(cached, 2, "one cached answer per head commit and author");
}

/// Spec H12 (decision 10) through H08: a `/ever …` comment is forwarded with the pull request as
/// the host has it now (a comment delivery carries no head), the command and the writer's
/// permission, asked of the host; a comment on a pull request the host shows closed forwards
/// nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ever_comments_are_forwarded_with_the_hosts_head_and_the_writers_permission() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("cmt-{tag}");
    create_fake_repo(&repo, &[("a.txt", "a")]);
    let (status, body) = create_resource(
        &mut alice,
        &slug,
        "api",
        json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                "ref": { "branch": "main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    app.drain_consumers().await;
    let project: String = sqlx::query_scalar(
        "SELECT DISTINCT project_id FROM p_sources.bindings WHERE repo_name = $1",
    )
    .bind(&repo)
    .fetch_one(pool)
    .await
    .unwrap();
    let head = push(
        &mut alice,
        &repo,
        "feature/x",
        json!({ "b.txt": "b" }),
        "b",
        json!({}),
    )
    .await;
    // The fake host's permissions are the process's: logins unique to this test.
    let (writer, reader) = (format!("ada-{tag}"), format!("eve-{tag}"));
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/permission",
            Some(json!({ "login": writer, "permission": "write" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pull = |action: &str, comment: Value| {
        json!({ "owner": "fake-org", "repo": repo, "number": 9, "action": action,
                "head": "feature/x", "from_fork": true, "author": format!("mallory-{tag}"),
                "comment": comment })
    };
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/pull",
            Some(pull("opened", Value::Null)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for login in [&writer, &reader] {
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/vcs-fake/pull",
                Some(pull(
                    "commented",
                    json!({ "login": login, "body": "/ever preview" }),
                )),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    app.drain_consumers().await;
    let comments = || async {
        sqlx::query_scalar::<_, Value>(
            "SELECT data FROM one_outbox WHERE event_type = 'source.pull_request'
                AND data->>'project_id' = $1 AND data->>'action' = 'commented'
              ORDER BY created_at, id",
        )
        .bind(&project)
        .fetch_all(pool)
        .await
        .unwrap()
    };
    let events = comments().await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["command"], "preview");
    assert_eq!(events[0]["commenter_login"], writer.as_str());
    assert_eq!(events[0]["commenter_permission"], "write");
    assert_eq!(events[0]["head_sha"], head.as_str(), "the host's head");
    assert_eq!(events[0]["head_ref"], "feature/x");
    assert_eq!(events[0]["from_fork"], true);
    assert_eq!(events[0]["ref"], "pr:9");
    assert_eq!(events[1]["commenter_login"], reader.as_str());
    assert_eq!(events[1]["commenter_permission"], "read");
    // Closed on the host: a comment forwards nothing.
    alice
        .call(
            Method::POST,
            "/v1/vcs-fake/pull",
            Some(pull("closed", Value::Null)),
        )
        .await;
    alice
        .call(
            Method::POST,
            "/v1/vcs-fake/pull",
            Some(pull(
                "commented",
                json!({ "login": writer, "body": "/ever preview" }),
            )),
        )
        .await;
    app.drain_consumers().await;
    assert_eq!(comments().await.len(), 2);
}

/// A-H08-6, A-H08-18 in part: a checkout names the bound ref's head (or a commit the repository
/// has) with the clone options, and a clone credential for one repository, read-only, at most 60
/// minutes, which appears in no `p_sources` row, event or audit entry (a planted copy is the
/// control that the scan finds one).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkouts_lease_one_repository_read_only_and_store_nothing() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("lease-{tag}");
    create_fake_repo(&repo, &[("a.txt", "a")]);
    let (status, res) = create_resource(
        &mut alice,
        &slug,
        "web",
        json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                "ref": { "branch": "main" }, "root_dir": "apps/web",
                "clone": { "depth": 0, "submodules": "recursive", "lfs": true, "keep_git_dir": true } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let res = res["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    let first = push(
        &mut alice,
        &repo,
        "main",
        json!({ "apps/web/x.ts": "x" }),
        "x",
        json!({}),
    )
    .await;
    let head = push(
        &mut alice,
        &repo,
        "main",
        json!({ "apps/web/y.ts": "y" }),
        "y",
        json!({}),
    )
    .await;
    let workspace = workspace_of(pool, &res).await;
    let slot = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_vcs_api::SourceCheckout>()
        .unwrap();

    let lease = slot.checkout(workspace, &res, None).await.unwrap();
    assert_eq!(lease.commit, head);
    assert_eq!(lease.git_ref, "refs/heads/main");
    assert_eq!(lease.root_dir, "apps/web");
    assert_eq!(
        (lease.depth, lease.lfs, lease.keep_git_dir),
        (0, true, true)
    );
    assert_eq!(lease.submodules, ever_one_vcs_api::Submodules::Recursive);
    assert_eq!(lease.credential.repository, format!("fake-org/{repo}"));
    assert!(lease.credential.read_only);
    let ttl = lease.credential.expires_at.unwrap() - time::OffsetDateTime::now_utc();
    assert!(ttl <= time::Duration::minutes(60), "{ttl}");
    let (_, leases) = alice.call(Method::GET, "/v1/vcs-fake/leases", None).await;
    assert!(
        leases
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["repository"] == format!("fake-org/{repo}")
                && l["read_only"] == true
                && l["ttl_seconds"].as_i64().unwrap() <= 3600),
        "{leases}"
    );
    // An older commit the repository has works (a manual deploy); an unknown one is refused, and
    // another workspace gets nothing.
    assert_eq!(
        slot.checkout(workspace, &res, Some(&first))
            .await
            .unwrap()
            .commit,
        first
    );
    assert!(
        slot.checkout(workspace, &res, Some(&"e".repeat(40)))
            .await
            .is_err()
    );
    assert!(
        slot.checkout(ever_one_core::WorkspaceId::new(), &res, None)
            .await
            .is_err()
    );

    // The planted-token scan: the token is nowhere; a planted copy is found (the control).
    let ever_one_vcs_api::CloneAuth::Header { value, .. } = &lease.credential.auth else {
        panic!("the fake leases a header");
    };
    let token = value.trim_start_matches("Bearer ").to_owned();
    let holding = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT (SELECT count(*) FROM one_outbox WHERE strpos(data::text, $1) > 0)
                  + (SELECT count(*) FROM one_audit WHERE strpos(data::text, $1) > 0)
                  + (SELECT count(*) FROM p_sources.bindings b WHERE strpos((b.*)::text, $1) > 0)
                  + (SELECT count(*) FROM p_sources.connections c WHERE strpos((c.*)::text, $1) > 0)
                  + (SELECT count(*) FROM p_sources.pr_permissions p WHERE strpos((p.*)::text, $1) > 0)",
        )
        .bind(&token)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(holding().await, 0, "the clone token is stored nowhere");
    sqlx::query(
        "INSERT INTO p_sources.pr_permissions (connection_id, repo_key, head_sha, login, permission)
         VALUES ('planted', 'planted', 'planted', $1, 'none')",
    )
    .bind(&token)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(holding().await, 1, "the scan finds a planted copy");
    sqlx::query("DELETE FROM p_sources.pr_permissions WHERE connection_id = 'planted'")
        .execute(pool)
        .await
        .unwrap();
}

/// The newest program of `kind` for `subject`.
async fn program_of(pool: &sqlx::PgPool, kind: &str, subject: &str) -> String {
    sqlx::query_scalar::<_, String>(
        "SELECT id FROM one_program WHERE kind = $1 AND subject = $2
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(kind)
    .bind(subject)
    .fetch_optional(pool)
    .await
    .unwrap()
    .unwrap_or_else(|| panic!("no {kind} program for {subject}"))
}

async fn check(client: &mut Client, resource: &str) -> Value {
    let (status, body) = client
        .call(
            Method::GET,
            &format!("/v1/sources/resources/{resource}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn hooks_of(pool: &sqlx::PgPool, connection: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM p_sources.hooks WHERE connection_id = $1")
        .bind(connection)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Decisions 8 and 21, plan §3: a binding's (connection, repository) pair is provisioned by the
/// durable program `sources.hook_install` (the webhook, then the clone credential), shared by
/// every binding on the pair, and released by `sources.hook_remove` only when the last binding
/// goes (the pair still in use is the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bindings_are_provisioned_and_released_with_their_repository() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let con = connect_fake(&mut alice).await;
    let repo = format!("prov-{tag}");
    create_fake_repo(&repo, &[("a.txt", "a")]);
    let source = json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                         "ref": { "branch": "main" } });
    let (status, web) = create_resource(&mut alice, &slug, "web", source.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    assert_eq!(check(&mut alice, &web).await["delivery"], "pending");

    let subject = format!("{con}:fake-org/{repo}");
    let install = program_of(pool, "sources.hook_install", &subject).await;
    app.drive_program(&install).await;
    let state = check(&mut alice, &web).await;
    assert_eq!(state["delivery"], "webhook", "{state}");
    assert_eq!(state["webhook"]["state"], "installed", "{state}");
    assert_eq!(state["clone"]["narrowed"], true, "{state}");
    assert_eq!(hooks_of(pool, &con).await, 1);
    // The hook's secret is sealed, and the program's state carries none.
    let (sealed, program_state): (String, Value) = sqlx::query_as(
        "SELECT h.secret_sealed, p.state FROM p_sources.hooks h, one_program p
          WHERE h.connection_id = $1 AND p.id = $2",
    )
    .bind(&con)
    .bind(&install)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(sealed.len() > 40 && !sealed.contains(&repo), "{sealed}");
    assert_eq!(
        program_state.as_object().unwrap().len(),
        5,
        "{program_state}"
    );

    // A second resource on the same repository shares the pair: still one hook.
    let (status, api) = create_resource(&mut alice, &slug, "api", source).await;
    assert_eq!(status, StatusCode::CREATED, "{api}");
    let api = api["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    let again = program_of(pool, "sources.hook_install", &subject).await;
    assert_ne!(again, install);
    app.drive_program(&again).await;
    assert_eq!(hooks_of(pool, &con).await, 1);
    assert_eq!(check(&mut alice, &api).await["delivery"], "webhook");

    // The first resource leaves: the pair is still used, so nothing is removed (the control).
    let unbind = json!({ "spec": { "source": { "kind": "none" } } });
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{web}"),
            Some(unbind.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drain_consumers().await;
    let remove = program_of(pool, "sources.hook_remove", &subject).await;
    app.drive_program(&remove).await;
    assert_eq!(hooks_of(pool, &con).await, 1, "the pair is still bound");

    // The last one leaves: the hook goes with it.
    let (status, body) = alice
        .call(Method::PATCH, &format!("/v1/resources/{api}"), Some(unbind))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drain_consumers().await;
    let last = program_of(pool, "sources.hook_remove", &subject).await;
    assert_ne!(last, remove);
    app.drive_program(&last).await;
    assert_eq!(hooks_of(pool, &con).await, 0);
    let outcome: Value = sqlx::query_scalar("SELECT outcome FROM one_program WHERE id = $1")
        .bind(&last)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(outcome["removed"], true, "{outcome}");
}

/// A-H08-18: with `clone.submodules: recursive` the lease also opens the private submodules of the
/// same connection that `.gitmodules` names at that commit; one the connection cannot see is
/// refused by name before anything is minted, and a submodule on another host is left out. Without
/// `recursive` nothing rides along (the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submodules_of_the_connection_ride_on_the_lease_or_are_refused_by_name() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let con = connect_fake(&mut alice).await;
    let (repo, lib) = (format!("mono-{tag}"), format!("lib-{tag}"));
    create_fake_repo(&lib, &[("l.txt", "l")]);
    let good = format!(
        "[submodule \"libs/ui\"]\n\tpath = libs/ui\n\turl = ../{lib}.git\n[submodule \"docs\"]\n\tpath = docs\n\turl = https://example.com/acme/docs.git\n"
    );
    create_fake_repo(&repo, &[("a.txt", "a"), (".gitmodules", good.as_str())]);
    let source = |submodules: &str| {
        json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                "ref": { "branch": "main" }, "clone": { "submodules": submodules } })
    };
    let (status, web) = create_resource(&mut alice, &slug, "web", source("recursive")).await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    let (status, plain) = create_resource(&mut alice, &slug, "plain", source("none")).await;
    assert_eq!(status, StatusCode::CREATED, "{plain}");
    let plain = plain["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    let workspace = workspace_of(pool, &web).await;
    let slot = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_vcs_api::SourceCheckout>()
        .unwrap();

    let lease = slot.checkout(workspace, &web, None).await.unwrap();
    assert_eq!(lease.submodules, ever_one_vcs_api::Submodules::Recursive);
    assert_eq!(
        lease.credential.submodules,
        [format!("fake-org/{lib}")],
        "the private submodule of the same connection; the other host's is left out"
    );
    assert_eq!(lease.credential.repository, format!("fake-org/{repo}"));
    // Control: without `recursive` the same repository's lease opens nothing else.
    let single = slot.checkout(workspace, &plain, None).await.unwrap();
    assert!(single.credential.submodules.is_empty());

    // A submodule the connection cannot see is refused by name.
    let missing = format!("vendored-{tag}");
    let bad = format!("{good}[submodule \"vendor\"]\n\tpath = vendor\n\turl = ../{missing}.git\n");
    push(
        &mut alice,
        &repo,
        "main",
        json!({ ".gitmodules": bad }),
        "vendor a private library",
        json!({}),
    )
    .await;
    let refused = slot.checkout(workspace, &web, None).await.unwrap_err();
    let why = refused.to_string();
    assert!(
        why.contains("submodule-outside-connection") && why.contains(&missing),
        "{why}"
    );
    // The same commit without `recursive` still checks out (the refusal is about submodules).
    assert!(slot.checkout(workspace, &plain, None).await.is_ok());
}

/// A-H08-13: removing a repository from the app installation, or suspending or deleting the
/// installation, makes the bindings through it `unavailable` and pauses their triggers; adding it
/// back resumes them. A binding on another repository of the same installation is the control.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installation_changes_pause_and_resume_their_sources() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, account, slug) = owner_with_project(&app, &tag).await;
    // An installation of this test's own: suspending the fake host's shared one would pause
    // every other test's bindings, exactly as it should.
    let installed = format!("installation-{tag}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/installations",
            Some(json!({ "account": account, "installations": [installed] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": installed })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let con = con["id"].as_str().unwrap().to_owned();
    let (shop, other) = (format!("shop-{tag}"), format!("other-{tag}"));
    create_fake_repo(&shop, &[("a.txt", "a")]);
    create_fake_repo(&other, &[("a.txt", "a")]);
    let source = |repo: &str| {
        json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                "ref": { "branch": "main" } })
    };
    let (_, web) = create_resource(&mut alice, &slug, "web", source(&shop)).await;
    let web = web["id"].as_str().unwrap().to_owned();
    let (_, api) = create_resource(&mut alice, &slug, "api", source(&other)).await;
    let api = api["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;

    let installation = |action: &str, removed: Value, added: Value| {
        let data = json!({ "host": "fake", "installation": installed,
                           "action": action, "repos": added, "removed": removed });
        async move {
            let mut tx = pool.begin().await.unwrap();
            ever_one_db::OutboxWriter::append(
                &mut tx,
                &ever_one_core::PendingEvent::new(
                    "vcs:fake",
                    ever_one_vcs_api::INSTALLATION_EVENT,
                    data,
                ),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
    };
    let health = |resource: String| async move {
        sqlx::query_scalar::<_, String>(
            "SELECT health FROM p_sources.bindings WHERE resource_id = $1",
        )
        .bind(resource)
        .fetch_one(pool)
        .await
        .unwrap()
    };

    // The repository leaves the installation: its binding pauses, the other one does not.
    installation("removed", json!([["fake-org", shop]]), json!([])).await;
    app.drain_consumers().await;
    assert_eq!(health(web.clone()).await, "unavailable");
    assert_eq!(health(api.clone()).await, "ok", "the control");
    let events = source_events(pool, &web).await;
    assert!(
        events.iter().any(|(t, d)| t == "source.unavailable"
            && d["reason"] == "the repository was removed from the app installation"),
        "{events:?}"
    );
    let ignored = push(
        &mut alice,
        &shop,
        "main",
        json!({ "b.txt": "b" }),
        "b",
        json!({}),
    )
    .await;
    let routed = push(
        &mut alice,
        &other,
        "main",
        json!({ "b.txt": "b" }),
        "b",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    assert!(!changed_commits(pool, &web).await.contains(&ignored));
    assert_eq!(changed_commits(pool, &api).await, [routed]);

    // Added back: triggers resume.
    installation("added", json!([]), json!([["fake-org", shop]])).await;
    app.drain_consumers().await;
    assert_eq!(health(web.clone()).await, "ok");
    let resumed = push(
        &mut alice,
        &shop,
        "main",
        json!({ "c.txt": "c" }),
        "c",
        json!({}),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(changed_commits(pool, &web).await.last(), Some(&resumed));

    // The whole installation is suspended, then deleted: every binding through it pauses and
    // the connection is revoked.
    installation("suspend", json!([]), json!([])).await;
    app.drain_consumers().await;
    assert_eq!(health(web.clone()).await, "unavailable");
    assert_eq!(health(api.clone()).await, "unavailable");
    installation("unsuspend", json!([]), json!([])).await;
    app.drain_consumers().await;
    assert_eq!(health(api.clone()).await, "ok");
    installation("deleted", json!([]), json!([])).await;
    app.drain_consumers().await;
    assert_eq!(health(api).await, "unavailable");
    let status: String =
        sqlx::query_scalar("SELECT status FROM p_sources.connections WHERE id = $1")
            .bind(&con)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(status, "revoked");
    // Another host's topic cannot speak for this one.
    let mut tx = pool.begin().await.unwrap();
    ever_one_db::OutboxWriter::append(
        &mut tx,
        &ever_one_core::PendingEvent::new(
            "vcs:someone-else",
            ever_one_vcs_api::INSTALLATION_EVENT,
            json!({ "host": "fake", "installation": installed, "action": "unsuspend",
                    "repos": [] }),
        ),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    app.drain_consumers().await;
    assert_eq!(health(web).await, "unavailable");
}

/// GitLab (decision 8; A-H08-3 and A-H08-6) against the stand-in GitLab API: a token connection is
/// linked, a binding installs the webhook with One's own secret and a project deploy token;
/// deliveries are verified with that secret (a wrong or missing one is refused and counted, with no
/// event; the right one is the control), pushes route, tags and merge requests are normalised,
/// clones use the deploy token, and neither secret is stored in the clear. A connection without
/// Maintainer falls back to polling and to its own token, and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gitlab_connections_install_hooks_and_deploy_tokens_and_verify_deliveries() {
    use axum::body::Body;
    use axum::http::{Request, header};
    use ever_one_plugin_vcs_gitlab::standin;
    use tower::ServiceExt as _;

    let (gitlab, host) = standin::serve().await.unwrap();
    let scratch = std::env::temp_dir().join(format!("one-gitlab-src-{}", ulid::Ulid::new()));
    let Some(app) = super::served_app(
        &scratch,
        json!({ "vcs-gitlab": { "client_id": "cid", "client_secret": "cs", "url": gitlab } }),
    )
    .await
    else {
        return;
    };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let shop = format!("shop-{tag}");
    let project = host.host.create("acme/platform", &shop, &[("a.txt", "a")]);
    let first = project.resolve("main").unwrap();
    let connect =
        |token: &'static str| json!({ "host": "gitlab", "kind": "token", "token": token });
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(connect(standin::MAINTAINER)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    assert_eq!(con["label"], "gl-maintainer");
    let con = con["id"].as_str().unwrap().to_owned();
    let repo_path = format!("acme/platform/{shop}");
    let (status, web) = create_resource(
        &mut alice,
        &slug,
        "web",
        json!({ "kind": "git", "connection": con, "repo": repo_path, "ref": { "branch": "main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    let subject = format!("{con}:{repo_path}");
    app.drive_program(&program_of(pool, "sources.hook_install", &subject).await)
        .await;

    // The host has one hook with our secret and the three event kinds, and one deploy token for
    // this project, read-only.
    let hooks = host.hooks();
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    let hook = &hooks[0];
    assert_eq!(hook.project, project.id);
    for flag in ["push_events", "tag_push_events", "merge_requests_events"] {
        assert_eq!(hook.body[flag], true, "{flag}");
    }
    let secret = hook.body["token"].as_str().unwrap().to_owned();
    let hook_url = hook.body["url"].as_str().unwrap().to_owned();
    let hook_path = hook_url[hook_url.find("/v1/hooks/gitlab/hk_").unwrap()..].to_owned();
    let tokens = host.deploy_tokens();
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].scopes, ["read_repository"]);
    assert_eq!(tokens[0].project, project.id);
    let state = check(&mut alice, &web).await;
    assert_eq!(state["delivery"], "webhook", "{state}");
    assert_eq!(state["clone"]["narrowed"], true, "{state}");
    assert_eq!(state["clone"]["credential"], "deploy_token", "{state}");

    // Neither secret is stored in the clear (a planted copy of each is the control).
    let holding = |needle: String| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT (SELECT count(*) FROM one_outbox WHERE strpos(data::text, $1) > 0)
                  + (SELECT count(*) FROM one_audit WHERE strpos(data::text, $1) > 0)
                  + (SELECT count(*) FROM one_program WHERE strpos(state::text, $1) > 0)
                  + (SELECT count(*) FROM p_sources.hooks h WHERE strpos((h.*)::text, $1) > 0)
                  + (SELECT count(*) FROM p_sources.clone_credentials c WHERE strpos((c.*)::text, $1) > 0)
                  + (SELECT count(*) FROM p_sources.bindings b WHERE strpos((b.*)::text, $1) > 0)
                  + (SELECT count(*) FROM p_sources.connections c WHERE strpos((c.*)::text, $1) > 0)",
        )
        .bind(needle)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(holding(secret.clone()).await, 0, "the hook's secret");
    assert_eq!(
        holding(tokens[0].token.clone()).await,
        0,
        "the deploy token"
    );
    sqlx::query("UPDATE p_sources.hooks SET state_reason = $1 WHERE connection_id = $2")
        .bind(format!("planted {secret}"))
        .bind(&con)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        holding(secret.clone()).await,
        1,
        "the scan finds a planted copy"
    );
    sqlx::query("UPDATE p_sources.hooks SET state_reason = NULL WHERE connection_id = $1")
        .bind(&con)
        .execute(pool)
        .await
        .unwrap();

    // Deliveries (A-H08-3).
    let head = host
        .host
        .commit(
            "acme/platform",
            &shop,
            "main",
            &[("b.txt", Some("b"))],
            "add b",
        )
        .unwrap();
    let push_body = json!({
        "object_kind": "push", "ref": "refs/heads/main", "before": first, "after": head,
        "checkout_sha": head,
        "project": { "id": project.id, "path_with_namespace": repo_path },
        "commits": [{ "id": head, "message": "add b", "added": ["b.txt"], "modified": [],
                      "removed": [] }],
        "total_commits_count": 1,
    });
    let deliver =
        |path: String, event: &'static str, token: Option<String>, uuid: String, body: Value| {
            let mut request = Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-gitlab-event", event)
                .header("x-gitlab-event-uuid", uuid);
            if let Some(token) = token {
                request = request.header("x-gitlab-token", token);
            }
            let router = app.assembled.router.clone();
            async move {
                router
                    .oneshot(request.body(Body::from(body.to_string())).unwrap())
                    .await
                    .unwrap()
                    .status()
            }
        };
    let uuid = ulid::Ulid::new().to_string();
    let events_of = |uuid: String| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM one_outbox WHERE topic = 'vcs:gitlab' AND data->>'delivery' = $1",
        )
        .bind(uuid)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    for bad in [Some("wrong".to_owned()), None] {
        assert_eq!(
            deliver(
                hook_path.clone(),
                "Push Hook",
                bad,
                uuid.clone(),
                push_body.clone()
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        deliver(
            "/v1/hooks/gitlab/hk_00000000000000000000000000".into(),
            "Push Hook",
            Some(secret.clone()),
            uuid.clone(),
            push_body.clone()
        )
        .await,
        StatusCode::UNAUTHORIZED,
        "an unknown hook looks like a bad secret"
    );
    assert_eq!(
        events_of(uuid.clone()).await,
        0,
        "no event for a refused delivery"
    );
    let failures: i32 =
        sqlx::query_scalar("SELECT failures FROM p_sources.hooks WHERE connection_id = $1")
            .bind(&con)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(failures, 2, "refused deliveries are counted");
    // The control: the right secret is accepted, once per delivery, for this workspace only.
    for _ in 0..2 {
        assert_eq!(
            deliver(
                hook_path.clone(),
                "Push Hook",
                Some(secret.clone()),
                uuid.clone(),
                push_body.clone()
            )
            .await,
            StatusCode::OK
        );
    }
    assert_eq!(events_of(uuid.clone()).await, 1, "one event per delivery");
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &web).await,
        std::slice::from_ref(&head)
    );
    let state = check(&mut alice, &web).await;
    assert_eq!(state["webhook"]["failed_deliveries"], 0, "{state}");
    assert!(state["webhook"]["last_delivery_at"].is_string(), "{state}");
    // Another project's event through this hook is not this hook's.
    let mut foreign = push_body.clone();
    foreign["project"]["id"] = json!(project.id + 500);
    let foreign_uuid = ulid::Ulid::new().to_string();
    assert_eq!(
        deliver(
            hook_path.clone(),
            "Push Hook",
            Some(secret.clone()),
            foreign_uuid.clone(),
            foreign
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(events_of(foreign_uuid).await, 0);

    // A tag push is `vcs.tag`, never `vcs.push` (A-H08-1).
    let tag_uuid = ulid::Ulid::new().to_string();
    let tag_body = json!({
        "object_kind": "tag_push", "ref": "refs/tags/v1.0.0",
        "before": "0000000000000000000000000000000000000000", "after": "f".repeat(40),
        "checkout_sha": head,
        "project": { "id": project.id, "path_with_namespace": repo_path },
        "commits": [], "total_commits_count": 0,
    });
    assert_eq!(
        deliver(
            hook_path.clone(),
            "Tag Push Hook",
            Some(secret.clone()),
            tag_uuid.clone(),
            tag_body
        )
        .await,
        StatusCode::OK
    );
    let (kind, tagged): (String, String) = sqlx::query_as(
        "SELECT event_type, data->>'head_sha' FROM one_outbox
          WHERE topic = 'vcs:gitlab' AND data->>'delivery' = $1",
    )
    .bind(&tag_uuid)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((kind.as_str(), tagged.as_str()), ("vcs.tag", head.as_str()));

    // A merge request is forwarded to the project, normalised.
    let mr_uuid = ulid::Ulid::new().to_string();
    let mr_body = json!({
        "object_kind": "merge_request",
        "user": { "id": 4, "username": "ada" },
        "project": { "id": project.id, "path_with_namespace": repo_path },
        "object_attributes": {
            "iid": 7, "action": "open", "author_id": 4, "source_branch": "feature/cart",
            "target_branch": "main", "source_project_id": project.id,
            "target_project_id": project.id, "last_commit": { "id": head },
            "source": { "path_with_namespace": repo_path },
        },
        "labels": [{ "title": "preview" }],
    });
    assert_eq!(
        deliver(
            hook_path.clone(),
            "Merge Request Hook",
            Some(secret.clone()),
            mr_uuid.clone(),
            mr_body
        )
        .await,
        StatusCode::OK
    );
    app.drain_consumers().await;
    let forwarded: Value = sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE event_type = 'source.pull_request'
            AND data->>'delivery' = $1",
    )
    .bind(&mr_uuid)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(forwarded["ref"], "pr:7", "{forwarded}");
    assert_eq!(forwarded["from_fork"], false, "{forwarded}");
    assert_eq!(forwarded["author_login"], "ada", "{forwarded}");
    assert_eq!(forwarded["labels"], json!(["preview"]), "{forwarded}");

    // Clones use the deploy token (that project, read-only), not the connection's token.
    let workspace = workspace_of(pool, &web).await;
    let slot = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_vcs_api::SourceCheckout>()
        .unwrap();
    let lease = slot.checkout(workspace, &web, None).await.unwrap();
    assert!(lease.credential.narrowed && lease.credential.read_only);
    assert_eq!(lease.commit, head);
    assert_eq!(lease.credential.url, format!("{gitlab}/{repo_path}.git"));
    let ever_one_vcs_api::CloneAuth::Header { value, .. } = &lease.credential.auth else {
        panic!("a deploy token is a header");
    };
    {
        use base64::Engine as _;
        let basic = base64::engine::general_purpose::STANDARD
            .decode(value.trim_start_matches("Basic "))
            .unwrap();
        assert_eq!(
            String::from_utf8(basic).unwrap(),
            format!("{}:{}", tokens[0].username, tokens[0].token)
        );
    }

    // Without Maintainer: no hook (polling instead) and no deploy token (the connection's own
    // token, said so); the binding still works.
    let api_repo = format!("api-{tag}");
    let _ = host
        .host
        .create("acme/platform", &api_repo, &[("a.txt", "a")]);
    let (status, dev) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(connect(standin::DEVELOPER)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{dev}");
    let dev = dev["id"].as_str().unwrap().to_owned();
    let api_path = format!("acme/platform/{api_repo}");
    let (status, api) = create_resource(
        &mut alice,
        &slug,
        "api",
        json!({ "kind": "git", "connection": dev, "repo": api_path, "ref": { "branch": "main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{api}");
    let api = api["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    app.drive_program(
        &program_of(pool, "sources.hook_install", &format!("{dev}:{api_path}")).await,
    )
    .await;
    let state = check(&mut alice, &api).await;
    assert_eq!(state["delivery"], "poll", "{state}");
    assert!(
        state["delivery_reason"]
            .as_str()
            .unwrap()
            .contains("Maintainer"),
        "{state}"
    );
    assert_eq!(state["webhook"]["state"], "refused", "{state}");
    assert_eq!(state["clone"]["narrowed"], false, "{state}");
    assert!(
        state["clone"]["warning"]
            .as_str()
            .unwrap()
            .contains("Maintainer"),
        "{state}"
    );
    assert_eq!(host.hooks().len(), 1, "no second hook");
    assert_eq!(host.deploy_tokens().len(), 1, "no second deploy token");
    let fallback = slot.checkout(workspace, &api, None).await.unwrap();
    assert!(!fallback.credential.narrowed);

    // Unbinding the first resource removes its hook and revokes its deploy token on the host.
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{web}"),
            Some(json!({ "spec": { "source": { "kind": "none" } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drain_consumers().await;
    app.drive_program(&program_of(pool, "sources.hook_remove", &subject).await)
        .await;
    assert!(host.hooks().is_empty());
    assert!(host.deploy_tokens()[0].revoked);
    assert_eq!(
        deliver(
            hook_path,
            "Push Hook",
            Some(secret),
            ulid::Ulid::new().to_string(),
            push_body
        )
        .await,
        StatusCode::UNAUTHORIZED,
        "a removed hook's secret opens nothing"
    );
}

/// Makes a resource's binding due for a poll now (the poll job is shared by every test of the
/// run: another test's run may already have polled this binding and set its next time).
async fn due_now(pool: &sqlx::PgPool, resource: &str) {
    sqlx::query("UPDATE p_sources.bindings SET next_poll_at = now() WHERE resource_id = $1")
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
}

/// Decisions 11, 21 and 25 (A-H08-11, A-H08-16) against a stand-in Git server: a repository on any
/// Git server is bound through a connection that names the server; with no hook to install it is
/// polled (`sources.git_poll`), and its generic webhook only asks for a poll: a forged body is
/// ignored, the remote's head decides. Twenty calls that do not verify block the hook (the
/// twenty-first answers 429, a valid one included) until its secret is rotated. A private
/// repository without a credential says what it needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generic_git_sources_are_polled_and_their_webhook_only_asks_for_a_poll() {
    use axum::body::Body;
    use axum::http::{Request, header};
    use ever_one_plugin_vcs_git::standin;
    use tower::ServiceExt as _;

    let (server, repos) = standin::serve().await.unwrap();
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let name = format!("app-{tag}.git");
    let repo = repos.create("team", &name, &[("a.txt", "a")]);
    let first = repo.resolve("main").unwrap();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(
                json!({ "host": "git", "kind": "basic", "user": standin::USER,
                         "password": standin::PASSWORD, "base_url": server }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let con = con["id"].as_str().unwrap().to_owned();
    let repo_path = format!("team/{name}");
    let (status, web) = create_resource(
        &mut alice,
        &slug,
        "web",
        json!({ "kind": "git", "connection": con, "repo": repo_path, "ref": { "branch": "main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    app.drive_program(
        &program_of(pool, "sources.hook_install", &format!("{con}:{repo_path}")).await,
    )
    .await;
    let state = check(&mut alice, &web).await;
    assert_eq!(state["delivery"], "poll", "{state}");
    assert_eq!(state["last_seen_commit"], first.as_str(), "{state}");
    assert_eq!(state["clone"]["narrowed"], false, "{state}");
    // Branches are read from Git's own protocol.
    let (status, branches) = alice
        .call(
            Method::GET,
            &format!("/v1/sources/connections/{con}/branches?repo={repo_path}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{branches}");
    assert_eq!(branches[0]["name"], "main");
    assert_eq!(branches[0]["sha"], first.as_str());

    // A new commit is found by the poll, once.
    let second = repos
        .commit("team", &name, "main", &[("b.txt", Some("b"))], "b")
        .unwrap();
    due_now(pool, &web).await;
    super::run_job(&app, "sources.git_poll").await;
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &web).await,
        std::slice::from_ref(&second)
    );
    // Not due again for its interval: another commit waits (the control of the claim).
    let third = repos
        .commit("team", &name, "main", &[("c.txt", Some("c"))], "c")
        .unwrap();
    super::run_job(&app, "sources.git_poll").await;
    assert_eq!(
        changed_commits(pool, &web).await,
        std::slice::from_ref(&second)
    );

    // The generic webhook: created once, its secret shown once.
    let hooks_path = format!("/v1/sources/resources/{web}/hooks");
    let (status, hook) = alice.call(Method::POST, &hooks_path, None).await;
    assert_eq!(status, StatusCode::CREATED, "{hook}");
    let secret = hook["secret"].as_str().unwrap().to_owned();
    let url = hook["url"].as_str().unwrap().to_owned();
    let hook_path = url[url.find("/v1/hooks/git/hk_").unwrap()..].to_owned();
    let (status, again) = alice.call(Method::POST, &hooks_path, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert_eq!(again["reason"], "hook-exists");
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_sources.hooks h WHERE strpos((h.*)::text, $1) > 0",
    )
    .bind(&secret)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(stored, 0, "the secret is sealed");
    // Spec 081: the secret carries its prefix, so typed into the chat it is kept as a label.
    assert!(secret.starts_with("oswh_"), "{hook}");
    #[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
    {
        super::say(&mut alice, &format!("the hook secret is {secret}")).await;
        assert_eq!(super::assistant_rows_with(&app, &secret).await, 0);
        // Nor in any other table, as itself or as hex.
        let found = super::proofs::stored(app.inspect(), std::slice::from_ref(&secret)).await;
        assert!(found.is_empty(), "{found:?}");
    }

    let call = |token: Option<String>, signature: Option<String>, body: String| {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(hook_path.as_str())
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            request = request.header("x-ever-token", token);
        }
        if let Some(signature) = signature {
            request = request.header("x-ever-signature-256", signature);
        }
        let router = app.assembled.router.clone();
        async move {
            router
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap()
                .status()
        }
    };
    // A forged body names a commit the repository does not have: only the poll is asked for.
    let forged = json!({ "ref": "refs/heads/main", "after": "f".repeat(40) }).to_string();
    assert_eq!(
        call(Some("wrong".into()), None, forged.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(None, None, forged.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(Some(secret.clone()), None, forged.clone()).await,
        StatusCode::ACCEPTED
    );
    super::run_job(&app, "sources.git_poll").await;
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &web).await,
        [second.clone(), third.clone()],
        "the remote's head, not the body's commit"
    );
    // The same secret as an HMAC of the body.
    let fourth = repos
        .commit("team", &name, "main", &[("d.txt", Some("d"))], "d")
        .unwrap();
    let signed = format!(
        "sha256={}",
        ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), forged.as_bytes())
    );
    assert_eq!(
        call(None, Some(signed.clone()), "another body".into()).await,
        StatusCode::UNAUTHORIZED,
        "a signature of another body"
    );
    assert_eq!(
        call(None, Some(signed), forged.clone()).await,
        StatusCode::ACCEPTED
    );
    super::run_job(&app, "sources.git_poll").await;
    app.drain_consumers().await;
    assert_eq!(changed_commits(pool, &web).await.last(), Some(&fourth));

    // Twenty failures within ten minutes block the hook: the twenty-first call answers 429,
    // and so does a valid one, until the secret is rotated.
    for n in 1..=20 {
        assert_eq!(
            call(Some(format!("guess-{n}")), None, forged.clone()).await,
            StatusCode::UNAUTHORIZED,
            "failure {n}"
        );
    }
    assert_eq!(
        call(Some("guess-21".into()), None, forged.clone()).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        call(Some(secret.clone()), None, forged.clone()).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'sources.hook_blocked' AND target = $1",
    )
    .bind(&web)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 1, "the block is a security event, once");
    let (status, rotated) = alice
        .call(Method::POST, &format!("{hooks_path}/rotate"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    let fresh = rotated["secret"].as_str().unwrap().to_owned();
    assert_ne!(fresh, secret);
    assert_eq!(
        call(Some(secret), None, forged.clone()).await,
        StatusCode::UNAUTHORIZED,
        "the old secret stopped working"
    );
    assert_eq!(call(Some(fresh), None, forged).await, StatusCode::ACCEPTED);

    // A private repository without a credential is refused naming the fix; a public one needs none.
    let (status, open) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "git", "kind": "none", "base_url": server })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{open}");
    let open = open["id"].as_str().unwrap().to_owned();
    let (status, refused) = alice
        .call(
            Method::GET,
            &format!("/v1/sources/connections/{open}/branches?repo={repo_path}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused.to_string().contains("needs-credential"),
        "{refused}"
    );
    repos.update("team", &name, |r| r.private = false);
    let (status, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/sources/connections/{open}/branches?repo={repo_path}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    // An address that is not an https (or, here, a loopback) URL is refused when linking.
    let (status, bad) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "git", "kind": "none", "base_url": "http://git.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    assert_eq!(bad["reason"], "network-refused", "{bad}");
}

/// Gitea and Forgejo (decision 10; A-H08-2, A-H08-3) against a stand-in API: a token connection
/// names its instance, a binding installs the webhook with One's own secret, and a delivery is
/// accepted only with a valid HMAC of its body (Gitea's header or Forgejo's; a bad or missing
/// signature is refused and counted, with no event), once per delivery. Without admin rights the
/// binding is polled instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gitea_connections_install_hooks_and_verify_signed_deliveries() {
    use axum::body::Body;
    use axum::http::{Request, header};
    use ever_one_plugin_vcs_gitea::standin;
    use tower::ServiceExt as _;

    let (gitea, host) = standin::serve().await.unwrap();
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let shop = format!("shop-{tag}");
    let project = host.host.create("acme", &shop, &[("a.txt", "a")]);
    let first = project.resolve("main").unwrap();
    let connect = |token: &'static str| json!({ "host": "gitea", "kind": "token", "token": token, "base_url": gitea });
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(connect(standin::ADMIN)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let con = con["id"].as_str().unwrap().to_owned();
    let repo_path = format!("acme/{shop}");
    let (status, web) = create_resource(
        &mut alice,
        &slug,
        "web",
        json!({ "kind": "git", "connection": con, "repo": repo_path, "ref": { "branch": "main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    let subject = format!("{con}:{repo_path}");
    app.drive_program(&program_of(pool, "sources.hook_install", &subject).await)
        .await;
    let hooks: Vec<_> = host
        .hooks()
        .into_iter()
        .filter(|h| h.repository == project.id)
        .collect();
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    let secret = hooks[0].body["config"]["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    let hook_url = hooks[0].body["config"]["url"].as_str().unwrap().to_owned();
    let hook_path = hook_url[hook_url.find("/v1/hooks/gitea/hk_").unwrap()..].to_owned();
    let state = check(&mut alice, &web).await;
    assert_eq!(state["delivery"], "webhook", "{state}");
    assert_eq!(state["clone"]["narrowed"], false, "{state}");

    let head = host
        .host
        .commit("acme", &shop, "main", &[("b.txt", Some("b"))], "add b")
        .unwrap();
    let push = json!({
        "ref": "refs/heads/main", "before": first, "after": head, "total_commits": 1,
        "commits": [{ "id": head, "message": "add b", "added": ["b.txt"], "removed": [],
                      "modified": [] }],
        "repository": { "id": project.id, "name": shop, "full_name": repo_path,
                        "owner": { "login": "acme" } },
    })
    .to_string();
    let deliver = |signature_header: &'static str,
                   signature: Option<String>,
                   event: &'static str,
                   delivery: String,
                   body: String| {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(hook_path.as_str())
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-gitea-event", event)
            .header("x-gitea-delivery", delivery);
        if let Some(signature) = signature {
            request = request.header(signature_header, signature);
        }
        let router = app.assembled.router.clone();
        async move {
            router
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap()
                .status()
        }
    };
    let sign = |body: &str| ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), body.as_bytes());
    let events_of = |delivery: String| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM one_outbox WHERE topic = 'vcs:gitea' AND data->>'delivery' = $1",
        )
        .bind(delivery)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let delivery = ulid::Ulid::new().to_string();
    // A signature of another body, a missing one: refused, counted, no event.
    assert_eq!(
        deliver(
            "x-gitea-signature",
            Some(sign("{}")),
            "push",
            delivery.clone(),
            push.clone()
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        deliver(
            "x-gitea-signature",
            None,
            "push",
            delivery.clone(),
            push.clone()
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(events_of(delivery.clone()).await, 0);
    assert_eq!(
        check(&mut alice, &web).await["webhook"]["failed_deliveries"],
        2
    );
    // The control: the right signature, once per delivery.
    for _ in 0..2 {
        assert_eq!(
            deliver(
                "x-gitea-signature",
                Some(sign(&push)),
                "push",
                delivery.clone(),
                push.clone()
            )
            .await,
            StatusCode::OK
        );
    }
    assert_eq!(events_of(delivery).await, 1);
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &web).await,
        std::slice::from_ref(&head)
    );

    // Forgejo signs with its own header; a pull request is forwarded to the project.
    let pr = json!({
        "action": "opened", "number": 7,
        "pull_request": {
            "number": 7, "title": "Cart", "state": "open", "merged": false,
            "user": { "login": "ada" }, "labels": [{ "name": "preview" }],
            "head": { "ref": "feature/cart", "sha": head,
                      "repo": { "id": project.id, "full_name": repo_path } },
            "base": { "ref": "main", "repo": { "id": project.id, "full_name": repo_path } },
        },
        "repository": { "id": project.id, "name": shop, "full_name": repo_path,
                        "owner": { "login": "acme" } },
    })
    .to_string();
    let pr_delivery = ulid::Ulid::new().to_string();
    assert_eq!(
        deliver(
            "x-forgejo-signature",
            Some(sign(&pr)),
            "pull_request",
            pr_delivery.clone(),
            pr
        )
        .await,
        StatusCode::OK
    );
    app.drain_consumers().await;
    let forwarded: Value = sqlx::query_scalar(
        "SELECT data FROM one_outbox WHERE event_type = 'source.pull_request'
            AND data->>'delivery' = $1",
    )
    .bind(&pr_delivery)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(forwarded["ref"], "pr:7", "{forwarded}");
    assert_eq!(forwarded["from_fork"], false, "{forwarded}");
    assert_eq!(forwarded["author_login"], "ada", "{forwarded}");

    // A token without admin rights cannot add a hook: the binding is polled instead.
    let api = format!("api-{tag}");
    let _ = host.host.create("acme", &api, &[("a.txt", "a")]);
    let (status, reader) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(connect(standin::READER)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{reader}");
    let reader = reader["id"].as_str().unwrap().to_owned();
    let api_path = format!("acme/{api}");
    let (status, res) = create_resource(
        &mut alice,
        &slug,
        "api",
        json!({ "kind": "git", "connection": reader, "repo": api_path, "ref": { "branch": "main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let res = res["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    app.drive_program(
        &program_of(
            pool,
            "sources.hook_install",
            &format!("{reader}:{api_path}"),
        )
        .await,
    )
    .await;
    let state = check(&mut alice, &res).await;
    assert_eq!(state["delivery"], "poll", "{state}");
    assert!(
        state["delivery_reason"].as_str().unwrap().contains("admin"),
        "{state}"
    );
    let polled = host
        .host
        .commit("acme", &api, "main", &[("b.txt", Some("b"))], "b")
        .unwrap();
    due_now(pool, &res).await;
    super::run_job(&app, "sources.git_poll").await;
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &res).await,
        std::slice::from_ref(&polled)
    );
}

/// `sources.authorize` on a connection: the instance's page and the callback.
async fn authorize(client: &mut Client, connection: &str) -> Value {
    let (status, started) = client
        .call(
            Method::POST,
            &format!("/v1/sources/connections/{connection}/authorize"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    started
}

/// The person consents on the instance's authorization page: the path of this installation the
/// instance sends them back to (the callback, with its code and state).
async fn consent(page: &str) -> String {
    let back = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(page)
        .send()
        .await
        .unwrap();
    assert_eq!(back.status(), reqwest::StatusCode::FOUND, "{page}");
    let location = url::Url::parse(back.headers()["location"].to_str().unwrap()).unwrap();
    format!(
        "{}?{}",
        location.path(),
        location.query().unwrap_or_default()
    )
}

/// Decision 10: a workspace's OAuth application on a Gitea instance. The connection waits for a
/// person to authorize it (every read says so); `sources.authorize` answers the instance's page,
/// the person consents and the instance sends them back to the callback, which exchanges the code
/// (PKCE) and proves the grant. Nobody else completes a person's authorization, and a state is
/// spent once used. A grant about to lapse is renewed on use; one the instance stops renewing marks
/// the connection for a person to authorize again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gitea_oauth_applications_are_authorized_renewed_and_reconnected() {
    use ever_one_plugin_vcs_gitea::standin;

    let (gitea, host) = standin::serve().await.unwrap();
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, _) = owner_with_project(&app, &tag).await;
    let shop = format!("shop-{tag}");
    let created = host.host.create("acme", &shop, &[("a.txt", "a")]);
    assert_eq!(created.name, shop);

    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(
                json!({ "host": "gitea", "kind": "oauth_app", "base_url": gitea,
                         "client_id": standin::OAUTH_CLIENT,
                         "client_secret": standin::OAUTH_SECRET }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    assert_eq!(con["kind"], "oauth_app");
    assert_eq!(con["status"], "needs_reconnect", "{con}");
    assert!(!con.to_string().contains(standin::OAUTH_SECRET), "{con}");
    let id = con["id"].as_str().unwrap().to_owned();
    let repos = format!("/v1/sources/connections/{id}/repos");
    let (status, refused) = alice.call(Method::GET, &repos, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "needs-reconnect", "{refused}");

    // A declined authorization lands on the connections page with the instance's word.
    let (status, to) = alice
        .redirect("/v1/sources/oauth/callback?error=access_denied&state=x")
        .await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(to.starts_with("/settings/git?error="), "{to}");

    let started = authorize(&mut alice, &id).await;
    let page = started["url"].as_str().unwrap().to_owned();
    assert!(
        page.starts_with(&format!("{gitea}/login/oauth/authorize?")),
        "{page}"
    );
    assert!(
        started["redirect_uri"]
            .as_str()
            .unwrap()
            .ends_with("/v1/sources/oauth/callback"),
        "{started}"
    );
    let theirs = consent(&page).await;
    let mine = consent(authorize(&mut alice, &id).await["url"].as_str().unwrap()).await;

    // Someone else cannot complete alice's authorization.
    let mut eve = app.sign_in(&unique("eve")).await;
    let (status, to) = eve.redirect(&theirs).await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(to.contains("error="), "{to}");

    let (status, to) = alice.redirect(&mine).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(to, format!("/settings/git?connection={id}"));
    let (_, listed) = alice
        .call(Method::GET, "/v1/sources/connections", None)
        .await;
    let row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["status"], "ok", "{row}");
    assert_eq!(row["login"], "gt-admin", "{row}");
    let (status, found) = alice.call(Method::GET, &repos, None).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert!(found.to_string().contains(&shop), "{found}");
    // A state is spent once used.
    let (_, to) = alice.redirect(&mine).await;
    assert!(to.contains("error="), "{to}");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'sources.authorize' AND target = $1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);

    // Grants that lapse within two minutes are renewed when the connection is used.
    host.set_token_life(60);
    let again = consent(authorize(&mut alice, &id).await["url"].as_str().unwrap()).await;
    let (_, to) = alice.redirect(&again).await;
    assert_eq!(to, format!("/settings/git?connection={id}"));
    let before = host.refreshes();
    let (status, found) = alice.call(Method::GET, &repos, None).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert!(host.refreshes() > before);

    // The instance stops renewing: the connection waits for a person to authorize it again.
    host.revoke_grants();
    let (status, refused) = alice.call(Method::GET, &repos, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "needs-reconnect", "{refused}");
    let (status, refused) = alice.call(Method::GET, &repos, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused.to_string().contains("sources.authorize"),
        "{refused}"
    );
}

/// Decision 13: a Gitea connection given its instance's SSH host key provisions a read-only deploy
/// key for each bound repository (made by the platform, added by the instance's API); checkouts
/// clone over SSH with that key and the server's `known_hosts` line, narrowed to the one
/// repository; unbinding removes the key from the instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gitea_deploy_keys_are_added_for_bindings_and_removed_after() {
    use ever_one_plugin_vcs_gitea::standin;
    use ever_one_vcs_api::CloneAuth;

    let server_key = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBL2pDxWr18SoiDJCGZ5LmxPygTlPu+cCKSkpqkvCyQzl5xmIMeKNdfdBpfbCGDPoZQghePzFZkKJNR/v9Win3Sc=";
    let (gitea, host) = standin::serve().await.unwrap();
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let shop = format!("shop-{tag}");
    let project = host.host.create("acme", &shop, &[("a.txt", "a")]);
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(
                json!({ "host": "gitea", "kind": "token", "token": standin::ADMIN,
                         "base_url": gitea, "host_key": server_key }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    assert_eq!(
        con["host_key_fingerprint"], "SHA256:T9FYDEHELhVkulEKKwge5aVhVTbqCW0MIRwAfpARs/E",
        "{con}"
    );
    let con = con["id"].as_str().unwrap().to_owned();
    let repo_path = format!("acme/{shop}");
    let (status, web) = create_resource(
        &mut alice,
        &slug,
        "web",
        json!({ "kind": "git", "connection": con, "repo": repo_path, "ref": { "branch": "main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    let subject = format!("{con}:{repo_path}");
    app.drive_program(&program_of(pool, "sources.hook_install", &subject).await)
        .await;
    let keys: Vec<_> = host
        .keys()
        .into_iter()
        .filter(|k| k.repository == project.id)
        .collect();
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert_eq!(keys[0].body["read_only"], true);
    let state = check(&mut alice, &web).await;
    assert_eq!(state["clone"]["narrowed"], true, "{state}");
    assert_eq!(state["clone"]["credential"], "deploy_key", "{state}");

    let workspace = workspace_of(pool, &web).await;
    let slot = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_vcs_api::SourceCheckout>()
        .unwrap();
    let lease = slot.checkout(workspace, &web, None).await.unwrap();
    assert_eq!(
        lease.credential.url,
        format!("ssh://git@gitea.example:2222/{repo_path}.git")
    );
    assert!(lease.credential.narrowed);
    let CloneAuth::SshKey {
        private,
        known_hosts,
    } = &lease.credential.auth
    else {
        panic!("an SSH lease");
    };
    assert!(private.contains("OPENSSH PRIVATE KEY"));
    assert_eq!(
        known_hosts.as_deref(),
        Some(format!("[gitea.example]:2222 {server_key}").as_str())
    );

    // Unbinding the resource removes its key from the instance.
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{web}"),
            Some(json!({ "spec": { "source": { "kind": "none" } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drain_consumers().await;
    app.drive_program(&program_of(pool, "sources.hook_remove", &subject).await)
        .await;
    assert!(
        host.keys().iter().all(|k| k.repository != project.id),
        "the key is removed"
    );
}

/// `sources.app_register` on the fake host: the form to post and the App reserved.
async fn register_app(client: &mut Client, tag: &str) -> Value {
    let (status, started) = client
        .call(
            Method::POST,
            "/v1/sources/apps",
            Some(json!({ "host": "fake", "name": format!("Acme {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    started
}

/// Decision 7: a workspace registers its own App through the host's manifest flow. The form names
/// this installation's webhook (`/v1/hooks/<host>/happ_…`) and callback; the person's return
/// converts the code once and seals the App's secrets; the list shows the App with where to install
/// it and never a secret; only the person who started a registration completes it, once; the hooks
/// registry verifies the App's deliveries with its own secret, for its workspace; removing the App
/// erases its secrets and refuses its deliveries.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_apps_are_registered_through_the_manifest_flow() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, _) = owner_with_project(&app, &tag).await;
    let state_of = |started: &Value| {
        url::Url::parse(started["post_url"].as_str().unwrap())
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned()
    };
    let theirs = register_app(&mut alice, &tag).await;
    let id = theirs["app"].as_str().unwrap().to_owned();
    assert!(id.starts_with("happ_"), "{theirs}");
    let manifest: Value = serde_json::from_str(theirs["manifest"].as_str().unwrap()).unwrap();
    assert!(
        manifest["hook_attributes"]["url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/v1/hooks/fake/{id}")),
        "{manifest}"
    );
    assert!(
        manifest["redirect_url"]
            .as_str()
            .unwrap()
            .ends_with("/v1/sources/apps/callback")
    );

    // Someone else cannot complete alice's registration.
    let code = format!("fake-app-code-{tag}");
    let mut eve = app.sign_in(&unique("eve")).await;
    let (status, to) = eve
        .redirect(&format!(
            "/v1/sources/apps/callback?code={code}&state={}",
            state_of(&theirs)
        ))
        .await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(to.contains("error="), "{to}");

    let mine = register_app(&mut alice, &tag).await;
    let id = mine["app"].as_str().unwrap().to_owned();
    let callback = format!(
        "/v1/sources/apps/callback?code={code}&state={}",
        state_of(&mine)
    );
    let (status, to) = alice.redirect(&callback).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(to, format!("/settings/git?app={id}"));
    let (status, listed) = alice.call(Method::GET, "/v1/sources/apps", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(
        !listed.to_string().contains("secret-"),
        "no secret: {listed}"
    );
    let ready = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == id.as_str())
        .unwrap()
        .clone();
    assert_eq!(ready["status"], "ready", "{ready}");
    assert_eq!(ready["external_id"], format!("42-{tag}"));
    assert!(
        ready["install_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/apps/fake-app-{tag}/installations/new")),
        "{ready}"
    );
    let sealed: String =
        sqlx::query_scalar("SELECT webhook_secret_sealed FROM p_sources.apps WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!sealed.contains("fake-webhook-secret"));
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'sources.app_register' AND target = $1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
    // A state is spent once used.
    let (_, to) = alice.redirect(&callback).await;
    assert!(to.contains("error="), "{to}");

    // The App's deliveries are verified with its own secret, for its workspace only.
    let hooks = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_vcs_api::SourceHooks>()
        .unwrap();
    let found = hooks.find("fake", &id).await.unwrap().unwrap();
    assert_eq!(found.secret, format!("fake-webhook-secret-{tag}"));
    let workspace: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_sources.apps WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(found.workspace.to_string(), workspace);
    assert!(hooks.find("github", &id).await.unwrap().is_none());

    let (status, body) = alice
        .call(Method::DELETE, &format!("/v1/sources/apps/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(hooks.find("fake", &id).await.unwrap().is_none());
    let erased: Option<String> =
        sqlx::query_scalar("SELECT webhook_secret_sealed FROM p_sources.apps WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(erased.is_none());
}

/// Decision 7: a connection through an installation of the workspace's own App names the App, is
/// proved through it (`<happ>:<id>`), and keeps the App from being removed while it is linked;
/// another workspace cannot name the App.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connections_go_through_a_workspace_app() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, _) = owner_with_project(&app, &tag).await;
    let started = register_app(&mut alice, &tag).await;
    let happ = started["app"].as_str().unwrap().to_owned();
    let state = url::Url::parse(started["post_url"].as_str().unwrap())
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let (_, to) = alice
        .redirect(&format!(
            "/v1/sources/apps/callback?code=fake-app-code-{tag}&state={state}"
        ))
        .await;
    assert_eq!(to, format!("/settings/git?app={happ}"));
    let connect = |app_id: &str| {
        json!({ "host": "fake", "kind": "installation",
                "installation": ever_one_plugin_vcs_fake::INSTALLATION, "app": app_id })
    };
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(connect(&happ)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    assert_eq!(con["app_id"], happ.as_str());
    assert_eq!(
        con["external_ref"],
        format!("{happ}:{}", ever_one_plugin_vcs_fake::INSTALLATION)
    );
    let (status, refused) = alice
        .call(Method::DELETE, &format!("/v1/sources/apps/{happ}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "connection-in-use", "{refused}");

    // Another workspace cannot name it.
    let (mut bob, _, _) = owner_with_project(&app, &format!("{tag}b")).await;
    let (status, _) = bob
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(connect(&happ)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let con = con["id"].as_str().unwrap();
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/sources/connections/{con}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = alice
        .call(Method::DELETE, &format!("/v1/sources/apps/{happ}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Decisions 23-24, A-H08-10: a resource tracking `^11.2` of an image in a workspace registry is
/// watched. The first resolution records the digest without an event; a newer matching tag appends
/// `source.image_updated` once (with the previous digest), a tag outside the range never does, a
/// moved tag does once per digest, and the registry webhook only makes the watch due.
/// `sources.check` shows the watch.
#[cfg(all(feature = "plugin-registry", feature = "plugin-registry-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracked_images_announce_each_new_digest_once() {
    use ever_one_image_registry_api::{ImageRegistry as _, Platform, RepoScope};

    let Some(app) = super::app_with(
        "http://localhost:8970",
        json!({ "registry-fake": { "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let endpoint = format!("images-{tag}.example");
    let (status, registry) = alice
        .call(
            Method::POST,
            "/v1/registry/registries",
            Some(json!({ "name": format!("images-{tag}"), "provider": "fake",
                         "flavour": "generic", "endpoint": endpoint })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{registry}");
    let registry_id = registry["id"].as_str().unwrap().to_owned();
    let fake = ever_one_plugin_registry_fake::shared().registry(&endpoint);
    let grant = fake
        .grant(
            &[RepoScope::push("grafana/grafana")],
            std::time::Duration::from_secs(300),
        )
        .await
        .unwrap();
    let push = |version: &str, salt: &str| {
        fake.push(
            &grant,
            "grafana/grafana",
            version,
            &[Platform::linux("amd64"), Platform::linux("arm64")],
            salt,
        )
        .unwrap()
        .to_string()
    };
    let first = push("11.2.0", "a");

    let (status, web) = create_resource(
        &mut alice,
        &slug,
        "grafana",
        json!({ "kind": "image", "registry": registry_id, "repository": "grafana/grafana",
                "track": { "mode": "semver", "value": "^11.2" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    let look = || super::run_job(&app, "sources.image_poll");
    let due = || async {
        sqlx::query(
            "UPDATE p_sources.image_watches SET next_poll_at = now() WHERE resource_id = $1",
        )
        .bind(&web)
        .execute(pool)
        .await
        .unwrap();
    };
    look().await;
    let images = || async {
        source_events(pool, &web)
            .await
            .into_iter()
            .filter(|(kind, _)| kind == "source.image_updated")
            .map(|(_, data)| data)
            .collect::<Vec<_>>()
    };
    assert!(
        images().await.is_empty(),
        "the first digest is only recorded"
    );
    let state = check(&mut alice, &web).await;
    assert_eq!(state["kind"], "image", "{state}");
    assert_eq!(state["image"]["tag"], "11.2.0", "{state}");
    assert_eq!(state["image"]["digest"], first.as_str(), "{state}");

    // A newer matching tag: once. The registry webhook makes the watch due.
    let newer = push("11.3.1", "b");
    let (status, hook) = alice
        .call(
            Method::POST,
            &format!("/v1/sources/resources/{web}/image-hook"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{hook}");
    let url = hook["url"].as_str().unwrap();
    let path = &url[url.find("/v1/hooks/registry/").unwrap()..];
    // Spec 081: the token carries its prefix, so typed into the chat (the whole URL) it is kept as
    // a label.
    let token = &path["/v1/hooks/registry/".len()..];
    assert!(token.starts_with("orgh_"), "{hook}");
    #[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
    {
        super::say(&mut alice, &format!("the registry calls {url}")).await;
        assert_eq!(super::assistant_rows_with(&app, token).await, 0);
        // Nor in any other table, as itself or as hex (it rests as its hash).
        let found = super::proofs::stored(app.inspect(), &[token.to_owned()]).await;
        assert!(found.is_empty(), "{found:?}");
    }
    // An older token (no prefix) still makes the watch due: the hook is found by the hash of the
    // whole token. Then the new one again.
    let old = ever_one_auth::tokens::generate();
    sqlx::query(
        "UPDATE p_sources.image_watches SET hook_token_sha256 = encode(sha256($2::bytea), 'hex')
          WHERE resource_id = $1",
    )
    .bind(&web)
    .bind(old.as_bytes())
    .execute(pool)
    .await
    .unwrap();
    let (status, _) = alice
        .call(Method::POST, &format!("/v1/hooks/registry/{old}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "an older token without the prefix"
    );
    sqlx::query(
        "UPDATE p_sources.image_watches SET hook_token_sha256 = encode(sha256($2::bytea), 'hex')
          WHERE resource_id = $1",
    )
    .bind(&web)
    .bind(token.as_bytes())
    .execute(pool)
    .await
    .unwrap();
    let (status, _) = alice.call(Method::POST, path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, _) = alice
        .call(Method::POST, "/v1/hooks/registry/not-a-token", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    look().await;
    due().await;
    look().await;
    let seen = images().await;
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0]["tag"], "11.3.1");
    assert_eq!(seen[0]["digest"], newer.as_str());
    assert_eq!(seen[0]["previous_digest"], first.as_str());

    // Outside the range: never.
    push("12.0.0", "c");
    due().await;
    look().await;
    assert_eq!(images().await.len(), 1);

    // The tag moves to another image: once per digest.
    let moved = push("11.3.1", "d");
    due().await;
    look().await;
    due().await;
    look().await;
    let seen = images().await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[1]["digest"], moved.as_str());
}

/// A tar of `entries` (`(name, content)`; a name ending in `/` is a folder), names written as
/// given so hostile ones can be made.
fn tar_of(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (name, content) in entries {
        let mut h = tar::Header::new_ustar();
        let bytes = h.as_mut_bytes();
        bytes[..100].fill(0);
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        let dir = name.ends_with('/');
        h.set_entry_type(if dir {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        h.set_size(if dir { 0 } else { content.len() as u64 });
        h.set_mode(if dir { 0o755 } else { 0o644 });
        h.set_cksum();
        b.append(&h, content.as_bytes()).unwrap();
    }
    b.into_inner().unwrap()
}

fn zst(bytes: &[u8]) -> Vec<u8> {
    ruzstd::encoding::compress_to_vec(bytes, ruzstd::encoding::CompressionLevel::Fastest)
}

/// The entries of a normalised upload copied to `path`: `(name, content)` of its files.
fn files_of(path: &std::path::Path) -> Vec<(String, String)> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).unwrap();
    let mut archive = tar::Archive::new(ruzstd::decoding::StreamingDecoder::new(file).unwrap());
    let mut out = Vec::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        if entry.header().entry_type() != tar::EntryType::Regular {
            continue;
        }
        let name = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
        let mut body = String::new();
        entry.read_to_string(&mut body).unwrap();
        out.push((name, body));
    }
    out
}

/// Uploads `bytes` for `resource` in one request; the upload's view (202).
async fn upload_bytes(client: &mut Client, resource: &str, bytes: Vec<u8>) -> Value {
    let (status, body) = client
        .call_bytes(
            Method::POST,
            &format!("/v1/sources/resources/{resource}/uploads"),
            "application/octet-stream",
            bytes,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "validating", "{body}");
    body
}

/// Runs an upload's validation program; its view afterwards.
async fn validated(app: &App, client: &mut Client, upload: &str) -> Value {
    let program = program_of(app.inspect(), "sources.upload_validate", upload).await;
    app.drive_program(&program).await;
    let (status, body) = client
        .call(Method::GET, &format!("/v1/sources/uploads/{upload}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// A resource's workspace, whatever its source (a Git one also has a binding row).
async fn workspace_of_resource(pool: &sqlx::PgPool, resource: &str) -> ever_one_core::WorkspaceId {
    let w: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_resources.resources WHERE id = $1")
            .bind(resource)
            .fetch_one(pool)
            .await
            .unwrap();
    w.parse().unwrap()
}

fn checkout_slot(app: &App) -> ever_one_vcs_api::SourceCheckout {
    app.assembled
        .composition
        .host
        .resources()
        .get::<ever_one_vcs_api::SourceCheckout>()
        .unwrap()
}

/// Decision 26, A-H08-9 through the API: an archive sent for a resource is validated by
/// `sources.upload_validate`, stripped of its one top-level folder and kept normalised with its
/// SHA-256; a resource may then name it as its source and a build reads it back. Uploads no
/// resource names expire after 7 days; a named one is kept (the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uploads_are_validated_normalised_and_become_a_build_source() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let (status, res) = create_resource(&mut alice, &slug, "site", json!({ "kind": "none" })).await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let res = res["id"].as_str().unwrap().to_owned();

    let archive = zst(&tar_of(&[
        ("site/", ""),
        ("site/Dockerfile", "FROM scratch\nCOPY . /\n"),
        ("site/public/index.html", "<h1>hi</h1>\n"),
    ]));
    let sent = upload_bytes(&mut alice, &res, archive).await;
    assert_eq!(sent["via"], "direct");
    let id = sent["id"].as_str().unwrap().to_owned();
    let ready = validated(&app, &mut alice, &id).await;
    assert_eq!(ready["status"], "ready", "{ready}");
    assert_eq!(ready["format"], "tar.zst");
    assert_eq!(ready["stripped"], "site");
    assert_eq!(
        ready["entries"], 2,
        "the stripped folder itself is not kept: {ready}"
    );
    assert_eq!(ready["sha256"].as_str().unwrap().len(), 64);
    assert!(ready.get("storage_key").is_none(), "{ready}");
    // The archive as received is gone; the normalised one is kept.
    let (raw, kept): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT raw_key, storage_key FROM p_sources.uploads WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(raw, None);
    assert!(kept.unwrap().ends_with(".tar.zst"));
    let (_, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/sources/resources/{res}/uploads"),
            None,
        )
        .await;
    assert_eq!(listed["uploads"][0]["id"], id.as_str(), "{listed}");

    // The resource builds from it.
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{res}"),
            Some(json!({ "spec": { "source": { "kind": "upload", "upload_id": id } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drain_consumers().await;
    let workspace = workspace_of_resource(pool, &res).await;
    let slot = checkout_slot(&app);
    let ever_one_vcs_api::BuildSource::Upload(built) =
        slot.build_source(workspace, &res, None).await.unwrap()
    else {
        panic!("an upload source builds from its upload");
    };
    assert_eq!(built.upload_id, id);
    assert_eq!(built.sha256, ready["sha256"].as_str().unwrap());
    let copy = std::env::temp_dir().join(format!("one-upload-{id}.tar.zst"));
    let size = slot.upload_to_file(workspace, &id, &copy).await.unwrap();
    assert_eq!(size, built.size_bytes);

    // The local builder receives only a short-lived archive lease, with no user session.
    let lease = slot.upload_url(workspace, &built).await.unwrap();
    let (endpoint, token) = lease.split_once("#one-upload=").unwrap();
    let path = "/v1/sources/checkout";
    assert!(endpoint.ends_with(path));
    let mut anonymous = app.client();
    let (status, _) = anonymous.call(Method::GET, path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let response = anonymous
        .send(Method::GET, path, None, &[("x-one-upload", token)])
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), std::fs::read(&copy).unwrap());
    assert!(
        slot.upload_url(ever_one_core::WorkspaceId::new(), &built)
            .await
            .is_err()
    );
    let mut wrong = built.clone();
    wrong.sha256 = "0".repeat(64);
    assert!(slot.upload_url(workspace, &wrong).await.is_err());
    wrong = built.clone();
    wrong.resource_id = ever_one_resources_api::ids::new_id("res");
    assert!(slot.upload_url(workspace, &wrong).await.is_err());
    assert_eq!(
        files_of(&copy),
        [
            (
                "Dockerfile".to_owned(),
                "FROM scratch\nCOPY . /\n".to_owned()
            ),
            ("public/index.html".to_owned(), "<h1>hi</h1>\n".to_owned()),
        ]
    );
    let _ = std::fs::remove_file(&copy);

    // An upload no resource names expires; the named one is kept.
    let spare = upload_bytes(&mut alice, &res, tar_of(&[("a.txt", "a")])).await;
    let spare = spare["id"].as_str().unwrap().to_owned();
    assert_eq!(validated(&app, &mut alice, &spare).await["status"], "ready");
    sqlx::query(
        "UPDATE p_sources.uploads SET expires_at = now() - interval '1 minute' WHERE id = ANY($1)",
    )
    .bind(vec![id.clone(), spare.clone()])
    .execute(pool)
    .await
    .unwrap();
    super::run_job(&app, "sources.uploads_expire").await;
    let status_of = |upload: String| async move {
        sqlx::query_scalar::<_, String>("SELECT status FROM p_sources.uploads WHERE id = $1")
            .bind(upload)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    assert_eq!(status_of(spare.clone()).await, "expired");
    assert_eq!(
        status_of(id.clone()).await,
        "ready",
        "a named upload is kept"
    );
    assert!(slot.upload_to_file(workspace, &spare, &copy).await.is_err());
    wrong = built.clone();
    wrong.upload_id = spare.clone();
    assert!(slot.upload_url(workspace, &wrong).await.is_err());
    // An expired upload cannot become a source again.
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{res}"),
            Some(json!({ "spec": { "source": { "kind": "upload", "upload_id": spare } } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("/source/upload_id"), "{body}");

    // Detaching the source revokes existing local checkout URLs as well as future ones.
    let (status, body) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/{res}"),
            Some(json!({ "spec": { "source": { "kind": "none" } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(slot.upload_url(workspace, &built).await.is_err());
    let response = anonymous
        .send(Method::GET, path, None, &[("x-one-upload", token)])
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// A-H08-9 through the API: hostile archives are refused with a named reason (as a form upload
/// too), a refused upload cannot be a source, and the archive as received is not kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_uploads_are_refused_by_name() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let (_, res) = create_resource(&mut alice, &slug, "site", json!({ "kind": "none" })).await;
    let res = res["id"].as_str().unwrap().to_owned();

    for (bytes, reason) in [
        (tar_of(&[("../../etc/cron.d/x", "x")]), "path-traversal"),
        (tar_of(&[("/etc/passwd", "x")]), "absolute-path"),
        (b"not an archive at all".to_vec(), "unsupported-format"),
    ] {
        let sent = upload_bytes(&mut alice, &res, bytes).await;
        let id = sent["id"].as_str().unwrap().to_owned();
        let done = validated(&app, &mut alice, &id).await;
        assert_eq!(done["status"], "refused", "{done}");
        assert!(
            done["refused_reason"].as_str().unwrap().starts_with(reason),
            "{done}"
        );
        let raw: Option<String> =
            sqlx::query_scalar("SELECT raw_key FROM p_sources.uploads WHERE id = $1")
                .bind(&id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(raw, None);
        let (status, body) = alice
            .call(
                Method::PATCH,
                &format!("/v1/resources/{res}"),
                Some(json!({ "spec": { "source": { "kind": "upload", "upload_id": id } } })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    // The same through a browser's form.
    let boundary = "one-test-boundary";
    let mut form = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"archive\"; filename=\"x.tar\"\r\nContent-Type: application/x-tar\r\n\r\n"
    )
    .into_bytes();
    form.extend(tar_of(&[("ok.txt", "fine")]));
    form.extend(format!("\r\n--{boundary}--\r\n").into_bytes());
    let (status, sent) = alice
        .call_bytes(
            Method::POST,
            &format!("/v1/sources/resources/{res}/uploads"),
            &format!("multipart/form-data; boundary={boundary}"),
            form,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let id = sent["id"].as_str().unwrap().to_owned();
    assert_eq!(validated(&app, &mut alice, &id).await["status"], "ready");
    // Another workspace sees none of it.
    let (mut bob, _, _) = owner_with_project(&app, &format!("{tag}b")).await;
    let (status, _) = bob
        .call(Method::GET, &format!("/v1/sources/uploads/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = bob
        .call_bytes(
            Method::POST,
            &format!("/v1/sources/resources/{res}/uploads"),
            "application/octet-stream",
            tar_of(&[("a", "a")]),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Decision 26: an upload of a declared size goes to a presigned address when the store can
/// presign, else through the platform up to 100 MiB (this installation's local disk cannot): the
/// size must be the declared one, and the address takes one archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declared_uploads_go_through_the_platform_when_the_store_cannot_presign() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let (_, res) = create_resource(&mut alice, &slug, "site", json!({ "kind": "none" })).await;
    let res = res["id"].as_str().unwrap().to_owned();
    let path = format!("/v1/sources/resources/{res}/uploads");

    let (status, body) = alice
        .call(
            Method::POST,
            &path,
            Some(json!({ "size_bytes": 200u64 << 20 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["reason"], "too-large", "{body}");

    let archive = tar_of(&[("index.html", "<p>x</p>")]);
    let (status, started) = alice
        .call(
            Method::POST,
            &path,
            Some(json!({ "size_bytes": archive.len() })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert_eq!(started["upload"]["via"], "direct");
    let url = started["put"]["url"].as_str().unwrap();
    assert!(url.ends_with("/content"), "{started}");
    let content = url
        .split_once("/v1/")
        .map(|(_, p)| format!("/v1/{p}"))
        .unwrap();
    let id = started["upload"]["id"].as_str().unwrap().to_owned();
    // Completing before sending is refused; a wrong size is refused.
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/sources/uploads/{id}/complete"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = alice
        .call_bytes(
            Method::PUT,
            &content,
            "application/octet-stream",
            archive[..10].to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["reason"], "size-mismatch", "{body}");
    let (status, body) = alice
        .call_bytes(
            Method::PUT,
            &content,
            "application/octet-stream",
            archive.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = alice
        .call_bytes(Method::PUT, &content, "application/octet-stream", archive)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "not-uploadable", "{body}");
    assert_eq!(validated(&app, &mut alice, &id).await["status"], "ready");
}

/// A Compose document nested 30,000 levels deep (60 KB, under the schema's 65,536 characters) is
/// refused at `/source/compose` when the resource is created, on the server's own worker stack:
/// the check never reads it with a loader that recurses once per level, which overflowed the
/// stack and aborted the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deeply_nested_compose_document_is_refused_not_a_crash() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let deep = format!("{}x", "- ".repeat(30_000));
    let (status, body) = create_resource(
        &mut alice,
        &slug,
        "deep",
        json!({ "kind": "inline", "compose": deep }),
    )
    .await;
    let shown: String = body.to_string().chars().take(2000).collect();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{shown}");
    let detail = body["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("/source/compose"), "{shown}");
    assert!(detail.contains("nests deeper than 128 levels"), "{shown}");
}

/// Decisions 18 and 28, A-H08-14: an inline Dockerfile's context and a Compose document are checked
/// at write time and reach the build as they are; a Git source's overlays reach the checkout, and
/// bad ones are refused naming the field.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_sources_and_overlays_reach_the_build() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let slot = checkout_slot(&app);

    let (status, body) = create_resource(
        &mut alice,
        &slug,
        "bad-compose",
        json!({ "kind": "inline", "compose": "services:\n  web:\n    ports: [80]\n" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("/source/compose"), "{body}");
    let (status, body) = create_resource(
        &mut alice,
        &slug,
        "bad-context",
        json!({ "kind": "inline", "dockerfile": "FROM x\n",
                "files": [{ "path": "../outside", "content": "x" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("/source/files/0/path"), "{body}");

    let (status, inline) = create_resource(
        &mut alice,
        &slug,
        "tool",
        json!({ "kind": "inline", "dockerfile": "FROM busybox\nCOPY run.sh /\n",
                "files": [{ "path": "run.sh", "content": "echo hi\n" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{inline}");
    let inline = inline["id"].as_str().unwrap().to_owned();
    let workspace = workspace_of_resource(pool, &inline).await;
    let ever_one_vcs_api::BuildSource::Inline(built) =
        slot.build_source(workspace, &inline, None).await.unwrap()
    else {
        panic!("an inline source builds as it is");
    };
    assert_eq!(
        built.dockerfile.as_deref(),
        Some("FROM busybox\nCOPY run.sh /\n")
    );
    assert_eq!(built.files[0].path, "run.sh");
    let (status, stack) = create_resource(
        &mut alice,
        &slug,
        "stack",
        json!({ "kind": "inline",
                "compose": "services:\n  web:\n    image: nginx\n  cache:\n    image: valkey/valkey\n" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{stack}");

    // Overlays: refused by field, then carried by the checkout.
    let con = connect_fake(&mut alice).await;
    let repo = format!("overlay-{tag}");
    create_fake_repo(&repo, &[("config/app.toml", "port = 80\n")]);
    let git = |overlays: Value| {
        json!({ "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                "ref": { "branch": "main" }, "overlays": overlays })
    };
    for (overlays, pointer) in [
        (
            json!([{ "path": "/etc/hosts", "op": "replace", "content": "x" }]),
            "/source/overlays/0/path",
        ),
        (
            json!([{ "path": ".git/config", "op": "replace", "content": "x" }]),
            "/source/overlays/0/path",
        ),
        (
            json!([{ "path": "a", "op": "create", "content": "x" },
                   { "path": "a", "op": "delete" }]),
            "/source/overlays/1/path",
        ),
    ] {
        let (status, body) = create_resource(&mut alice, &slug, "bad-overlay", git(overlays)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.to_string().contains(pointer), "{pointer}: {body}");
    }
    let wanted = json!([{ "path": "config/app.toml", "op": "replace", "content": "port = 8080\n" },
                        { "path": "README.md", "op": "delete" }]);
    let (status, web) = create_resource(&mut alice, &slug, "web", git(wanted.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    let ever_one_vcs_api::BuildSource::Git(lease) =
        slot.build_source(workspace, &web, None).await.unwrap()
    else {
        panic!("a Git source builds from a checkout");
    };
    let overlays: Vec<ever_one_vcs_api::Overlay> = serde_json::from_value(wanted).unwrap();
    assert_eq!(lease.overlays, overlays);
    // A source with nothing to build says so.
    let (_, none) = create_resource(&mut alice, &slug, "db", json!({ "kind": "none" })).await;
    let none = none["id"].as_str().unwrap().to_owned();
    let refused = slot.build_source(workspace, &none, None).await.unwrap_err();
    assert!(refused.to_string().contains("no-build-source"), "{refused}");
}

/// Decision 27: a folder packed by `ever-one deploy --dir` (ignore rules applied, `.env` left out)
/// is an archive the platform accepts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_packed_folder_is_an_upload_the_platform_accepts() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let (_, res) = create_resource(&mut alice, &slug, "site", json!({ "kind": "none" })).await;
    let res = res["id"].as_str().unwrap().to_owned();
    let dir = std::env::temp_dir().join(format!("one-deploy-dir-{tag}"));
    for (rel, body) in [
        ("index.html", "<h1>hi</h1>\n"),
        ("assets/app.js", "console.log(1)\n"),
        (".env", "SECRET=1\n"),
        (".gitignore", "build/\n"),
        ("build/out.bin", "x"),
        (".git/HEAD", "ref: refs/heads/main\n"),
    ] {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    let out = std::env::temp_dir().join(format!("one-deploy-dir-{tag}.tar.zst"));
    let packed = crate::deploy_dir::pack(&dir, false, &out).unwrap();
    assert_eq!(packed.paths, [".gitignore", "assets/app.js", "index.html"]);
    let sent = upload_bytes(&mut alice, &res, std::fs::read(&out).unwrap()).await;
    let id = sent["id"].as_str().unwrap().to_owned();
    let ready = validated(&app, &mut alice, &id).await;
    assert_eq!(ready["status"], "ready", "{ready}");
    assert_eq!(
        ready["stripped"],
        Value::Null,
        "two top-level entries: nothing stripped"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&out);
}

/// Bitbucket (decision 9, A-H08-3) against a stand-in API: a token connection links, a binding
/// installs the webhook with One's own secret, and a push delivery is accepted only with a valid
/// `X-Hub-Signature` (a bad or missing one is refused and counted, with no event); each ref change
/// of the delivery is one event, once, and the push routes by comparing (Bitbucket lists no files).
/// A pull request is forwarded to the project.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bitbucket_connections_install_hooks_and_route_each_ref_change_once() {
    use axum::body::Body;
    use axum::http::{Request, header};
    use ever_one_plugin_vcs_bitbucket::standin;
    use tower::ServiceExt as _;

    let (bitbucket, host) = standin::serve().await.unwrap();
    let scratch = std::env::temp_dir().join(format!("one-bitbucket-{}", ulid::Ulid::new()));
    let Some(app) = super::served_app(
        &scratch,
        json!({ "vcs-bitbucket": { "api_url": format!("{bitbucket}/2.0"), "web_url": bitbucket } }),
    )
    .await
    else {
        return;
    };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let shop = format!("shop-{tag}");
    let project = host.host.create("acme", &shop, &[("a.txt", "a")]);
    let first = project.resolve("main").unwrap();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "bitbucket", "kind": "token", "token": standin::ADMIN })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    assert_eq!(con["label"], "bb-admin on Bitbucket");
    let con = con["id"].as_str().unwrap().to_owned();
    let repo_path = format!("acme/{shop}");
    let (status, web) = create_resource(
        &mut alice,
        &slug,
        "web",
        json!({ "kind": "git", "connection": con, "repo": repo_path, "ref": { "branch": "main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    let subject = format!("{con}:{repo_path}");
    app.drive_program(&program_of(pool, "sources.hook_install", &subject).await)
        .await;
    let hooks: Vec<_> = host
        .hooks()
        .into_iter()
        .filter(|h| h.repository == project.id)
        .collect();
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    let secret = hooks[0].body["secret"].as_str().unwrap().to_owned();
    let hook_url = hooks[0].body["url"].as_str().unwrap().to_owned();
    let hook_path = hook_url[hook_url.find("/v1/hooks/bitbucket/hk_").unwrap()..].to_owned();
    let state = check(&mut alice, &web).await;
    assert_eq!(state["delivery"], "webhook", "{state}");
    // An admin's token also adds a read-only access key: clones go over SSH, narrowed.
    assert_eq!(state["clone"]["narrowed"], true, "{state}");
    assert_eq!(state["clone"]["credential"], "deploy_key", "{state}");
    assert_eq!(
        host.keys()
            .iter()
            .filter(|k| k.repository == project.id)
            .count(),
        1
    );

    let head = host
        .host
        .commit("acme", &shop, "main", &[("b.txt", Some("b"))], "add b")
        .unwrap();
    let repository = json!({ "uuid": standin::uuid_of(project.id), "full_name": repo_path,
                             "name": shop });
    let push = json!({
        "repository": repository,
        "push": { "changes": [
            { "old": { "type": "branch", "name": "main", "target": { "hash": first } },
              "new": { "type": "branch", "name": "main",
                       "target": { "hash": head, "message": "add b\n" } } },
            { "old": null,
              "new": { "type": "tag", "name": "v1.0.0",
                       "target": { "hash": head, "message": "add b\n" } } },
        ] },
    })
    .to_string();
    let deliver = |signature: Option<String>, event: &'static str, uuid: String, body: String| {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(hook_path.as_str())
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-event-key", event)
            .header("x-request-uuid", uuid);
        if let Some(signature) = signature {
            request = request.header("x-hub-signature", signature);
        }
        let router = app.assembled.router.clone();
        async move {
            router
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap()
                .status()
        }
    };
    let sign = |body: &str| {
        format!(
            "sha256={}",
            ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), body.as_bytes())
        )
    };
    let events_of = |uuid: String| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM one_outbox WHERE topic = 'vcs:bitbucket'
                AND data->>'delivery' LIKE $1 || ':%'",
        )
        .bind(uuid)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let uuid = ulid::Ulid::new().to_string();
    // Another body's signature, none, and the right one without its `sha256=`: all refused.
    for signature in [
        Some(sign("{}")),
        None,
        Some(sign(&push).replace("sha256=", "")),
    ] {
        assert_eq!(
            deliver(signature, "repo:push", uuid.clone(), push.clone()).await,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(events_of(uuid.clone()).await, 0);
    assert_eq!(
        check(&mut alice, &web).await["webhook"]["failed_deliveries"],
        3
    );
    // The control: the right signature; a redelivery adds nothing.
    for _ in 0..2 {
        assert_eq!(
            deliver(Some(sign(&push)), "repo:push", uuid.clone(), push.clone()).await,
            StatusCode::OK
        );
    }
    assert_eq!(events_of(uuid.clone()).await, 2, "one event per ref change");
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM one_outbox WHERE topic = 'vcs:bitbucket'
            AND data->>'delivery' LIKE $1 || ':%' ORDER BY data->>'delivery'",
    )
    .bind(&uuid)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(kinds, ["vcs.push", "vcs.tag"]);
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &web).await,
        std::slice::from_ref(&head)
    );

    let short: String = head.chars().take(12).collect();
    let pr = json!({
        "repository": repository,
        "pullrequest": {
            "id": 7, "title": "Cart", "state": "OPEN", "author": { "nickname": "ada" },
            "source": { "branch": { "name": "feature/cart" }, "commit": { "hash": short },
                        "repository": { "uuid": standin::uuid_of(project.id),
                                        "full_name": repo_path } },
            "destination": { "branch": { "name": "main" },
                             "repository": { "uuid": standin::uuid_of(project.id),
                                             "full_name": repo_path } },
        },
    })
    .to_string();
    assert_eq!(
        deliver(
            Some(sign(&pr)),
            "pullrequest:created",
            ulid::Ulid::new().to_string(),
            pr
        )
        .await,
        StatusCode::OK
    );
    app.drain_consumers().await;
    let pulls: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE event_type = 'source.pull_request'
            AND data->'resource_ids' ? $1",
    )
    .bind(&web)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(pulls, 1, "forwarded to the project");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// SSH (decisions 11–13, A-H08-7) against a stand-in SSH server: an `ssh_key` connection makes a
/// key and pins the server's host key on first contact; once the public key is on the server a
/// binding reads its refs and a poll finds new commits; a lease carries the key and the pinned host
/// key. A changed host key stops the connection (marked `host_key_changed`, no commit routed) until
/// a person accepts the fingerprint they checked (a wrong one is refused; the acceptance is
/// audited), and then it polls again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ssh_connections_pin_host_keys_and_refuse_a_changed_one() {
    use ever_one_plugin_vcs_git::ssh_standin;
    use ever_one_vcs_api::conformance::model::MemoryHost;

    let repos = MemoryHost::new();
    let server = ssh_standin::serve(repos.clone()).await.unwrap();
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _, slug) = owner_with_project(&app, &tag).await;
    let name = format!("app-{tag}.git");
    let repo = repos.create("team", &name, &[("a.txt", "a")]);
    let first = repo.resolve("main").unwrap();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "git", "kind": "ssh_key", "base_url": server.base })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    assert_eq!(con["kind"], "ssh_key");
    assert_eq!(con["host_key_fingerprint"], server.fingerprint().as_str());
    let public = con["public_key"].as_str().unwrap().to_owned();
    assert!(public.starts_with("ssh-ed25519 "), "{public}");
    let con = con["id"].as_str().unwrap().to_owned();
    // The private half is sealed: nothing stores it in the clear.
    let clear: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_sources.connections c
          WHERE c.id = $1 AND strpos((c.*)::text, 'PRIVATE KEY') > 0",
    )
    .bind(&con)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(clear, 0);

    // Until the key is on the server, the repository cannot be bound.
    let repo_path = format!("team/{name}");
    let source = json!({ "kind": "git", "connection": con, "repo": repo_path,
                         "ref": { "branch": "main" } });
    server.authorize(&public);
    let (status, web) = create_resource(&mut alice, &slug, "web", source).await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    app.drain_consumers().await;
    app.drive_program(
        &program_of(pool, "sources.hook_install", &format!("{con}:{repo_path}")).await,
    )
    .await;
    let state = check(&mut alice, &web).await;
    assert_eq!(state["delivery"], "poll", "{state}");
    assert_eq!(state["last_seen_commit"], first.as_str(), "{state}");

    let second = repos
        .commit("team", &name, "main", &[("b.txt", Some("b"))], "b")
        .unwrap();
    due_now(pool, &web).await;
    super::run_job(&app, "sources.git_poll").await;
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &web).await,
        std::slice::from_ref(&second)
    );
    let workspace = workspace_of(pool, &web).await;
    let lease = checkout_slot(&app)
        .checkout(workspace, &web, None)
        .await
        .unwrap();
    assert_eq!(lease.commit, second);
    let ever_one_vcs_api::CloneAuth::SshKey { known_hosts, .. } = &lease.credential.auth else {
        panic!("an SSH key");
    };
    assert!(
        known_hosts.as_deref().unwrap().contains(" ssh-ed25519 "),
        "{known_hosts:?}"
    );

    // The server's host key changes: the poll is refused and the connection says why.
    server.replace_host_key().unwrap();
    let third = repos
        .commit("team", &name, "main", &[("c.txt", Some("c"))], "c")
        .unwrap();
    due_now(pool, &web).await;
    super::run_job(&app, "sources.git_poll").await;
    app.drain_consumers().await;
    assert_eq!(
        changed_commits(pool, &web).await,
        std::slice::from_ref(&second)
    );
    let status_of = |id: String| async move {
        sqlx::query_scalar::<_, String>("SELECT status FROM p_sources.connections WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    assert_eq!(status_of(con.clone()).await, "host_key_changed");
    let accept = |fingerprint: String| json!({ "fingerprint": fingerprint });
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/sources/connections/{con}/host-key"),
            Some(accept(format!("SHA256:{}", "A".repeat(43)))),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "host-key-changed", "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/sources/connections/{con}/host-key"),
            Some(accept(server.fingerprint())),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["host_key_fingerprint"], server.fingerprint().as_str());
    assert_eq!(status_of(con.clone()).await, "ok");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'sources.accept_host_key' AND target = $1",
    )
    .bind(&con)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
    due_now(pool, &web).await;
    super::run_job(&app, "sources.git_poll").await;
    app.drain_consumers().await;
    assert_eq!(changed_commits(pool, &web).await, [second, third]);
}
