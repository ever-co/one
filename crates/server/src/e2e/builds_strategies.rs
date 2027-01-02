//! Build strategies end to end (spec 032 / H11): `builds.detect` reads a resource's source as the
//! person asking and shows the plan and the Dockerfile the `detect` strategy builds; a `detect`
//! build hands the builder's detector the resource's own commands; `builds.eject` writes that
//! Dockerfile to a branch of the repository and opens a change request; a `static` build copies the
//! site's built files into the `ever-one-static` image; a `stack` build builds each distinct build
//! context of its Compose file once, in parallel, and pins the images it pulls.

use axum::http::{Method, StatusCode};
use ever_one_build_api::Strategy;
use ever_one_plugin_builder_fake::shared;
use serde_json::{Value, json};

use super::builds::{app, drive_until, ended, setup, tag};
use super::{App, Client};

/// An app resource whose repository is a small Node.js service, with `build`; its id.
async fn node_resource(
    app: &App,
    alice: &mut Client,
    slug: &str,
    con: &str,
    build: Value,
) -> String {
    node_resource_and_repo(app, alice, slug, con, build).await.0
}

/// As [`node_resource`], with the repository.
async fn node_resource_and_repo(
    app: &App,
    alice: &mut Client,
    slug: &str,
    con: &str,
    build: Value,
) -> (String, ever_one_vcs_api::RepoRef) {
    let repo = format!("node-{}", tag());
    let repo_ref = ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with(
            "fake-org",
            &repo,
            &[
                (
                    "package.json",
                    r#"{"name":"web","scripts":{"start":"node server.js"},"engines":{"node":"20"},"dependencies":{"express":"^4.19.0"}}"#,
                ),
                ("package-lock.json", r#"{"lockfileVersion":3}"#),
                ("server.js", "require('express')().listen(process.env.PORT || 3000)"),
            ],
        )
        .expect("a fresh repository");
    let (status, res) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": "web",
                "spec": {
                    "source": { "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                                "ref": { "branch": "main" } },
                    "build": build,
                },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    app.drain_consumers().await;
    (res["id"].as_str().unwrap().to_owned(), repo_ref)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detect_shows_the_plan_and_the_dockerfile_and_builds_from_it() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let web = node_resource(
        &app,
        &mut alice,
        &slug,
        &con,
        json!({ "strategy": "detect" }),
    )
    .await;

    let (status, preview) = alice
        .call(
            Method::POST,
            "/v1/builds/detect",
            Some(json!({ "resource": web })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["analysis"]["plan"]["language"], "node", "{preview}");
    let dockerfile = preview["dockerfile"]
        .as_str()
        .unwrap_or_else(|| panic!("{preview}"));
    assert!(
        dockerfile.contains("FROM node:20-bookworm-slim\n"),
        "{dockerfile}"
    );
    assert!(dockerfile.contains("RUN npm ci\n"), "{dockerfile}");
    assert!(
        dockerfile.contains(r#"CMD ["sh", "-c", "npm start"]"#),
        "{dockerfile}"
    );

    let (status, started) = alice
        .call(Method::POST, "/v1/builds", Some(json!({ "resource": web })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let id = started["id"].as_str().unwrap();
    let done = drive_until(
        &app,
        &mut alice,
        id,
        started["program"].as_str().unwrap(),
        ended,
    )
    .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["strategy"], "detect");
    let job = shared().job(id).unwrap();
    assert_eq!(job.strategy, Strategy::Detect);
    assert_eq!(job.dockerfile, None);
    assert!(job.detect.is_some_and(|d| d.start.is_none()), "no override");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_resources_own_commands_win_in_the_preview_and_the_build() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let web = node_resource(
        &app,
        &mut alice,
        &slug,
        &con,
        json!({ "strategy": "detect", "start_command": "node server.js --cluster" }),
    )
    .await;
    let (status, preview) = alice
        .call(
            Method::POST,
            "/v1/builds/detect",
            Some(json!({ "resource": web })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert!(
        preview["dockerfile"]
            .as_str()
            .unwrap()
            .contains(r#"CMD ["sh", "-c", "node server.js --cluster"]"#),
        "{preview}"
    );
    let (_, started) = alice
        .call(Method::POST, "/v1/builds", Some(json!({ "resource": web })))
        .await;
    let id = started["id"].as_str().unwrap();
    let done = drive_until(
        &app,
        &mut alice,
        id,
        started["program"].as_str().unwrap(),
        ended,
    )
    .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let job = shared().job(id).unwrap();
    assert_eq!(
        job.detect.and_then(|d| d.start).as_deref(),
        Some("node server.js --cluster")
    );
    // Another workspace cannot preview it.
    let (mut mallory, _, _, _) = setup(&app, &tag()).await;
    let (status, _) = mallory
        .call(
            Method::POST,
            "/v1/builds/detect",
            Some(json!({ "resource": web })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eject_writes_the_dockerfile_to_a_branch_and_opens_a_change_request() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let (web, repo_ref) = node_resource_and_repo(
        &app,
        &mut alice,
        &slug,
        &con,
        json!({ "strategy": "detect" }),
    )
    .await;
    let (status, preview) = alice
        .call(
            Method::POST,
            "/v1/builds/detect",
            Some(json!({ "resource": web })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");

    let (status, ejected) = alice
        .call(
            Method::POST,
            "/v1/builds/eject",
            Some(json!({ "resource": web })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{ejected}");
    let commit = preview["commit"].as_str().unwrap();
    let branch = format!("ever/eject-{}", &commit[..12]);
    assert_eq!(ejected["branch"], branch.as_str(), "{ejected}");
    assert_eq!(ejected["commit"], commit);
    assert_eq!(ejected["files"], json!(["Dockerfile", ".dockerignore"]));
    // The branch holds the preview's Dockerfile, beside the app's own files.
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let host = fake.fake();
    let files = host.files_at(&repo_ref, &branch);
    assert_eq!(
        files.get("Dockerfile").map(String::as_str),
        preview["dockerfile"].as_str(),
        "{files:?}"
    );
    assert!(
        files[".dockerignore"].contains("\nnode_modules\n"),
        "{files:?}"
    );
    assert!(files.contains_key("server.js"), "{files:?}");
    // The default branch is untouched; one change request proposes the branch to it.
    assert!(!host.files_at(&repo_ref, "main").contains_key("Dockerfile"));
    let requests = host.change_requests(&repo_ref);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].head_ref, branch);
    assert_eq!(requests[0].base_ref, "main");
    assert_eq!(
        ejected["change_request"]["number"].as_u64(),
        Some(requests[0].number)
    );

    // The same commit again: the branch is there already.
    let (status, again) = alice
        .call(
            Method::POST,
            "/v1/builds/eject",
            Some(json!({ "resource": web })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    // A commit with a Dockerfile of its own: nothing to eject, though the `detect` strategy, asked
    // in its place, still gives the detector's.
    let (_, own, _) = host
        .commit_to(
            &repo_ref,
            "main",
            &std::collections::BTreeMap::from([(
                "Dockerfile".to_owned(),
                Some("FROM node:20\nCMD [\"node\", \"server.js\"]\n".to_owned()),
            )]),
            "a Dockerfile of its own",
        )
        .expect("a commit");
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/builds/eject",
            Some(json!({ "resource": web, "commit": own })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused.to_string().contains("is in the repository already"),
        "{refused}"
    );
    assert_eq!(host.change_requests(&repo_ref).len(), 1);
    // Another workspace cannot eject it.
    let (mut mallory, _, _, _) = setup(&app, &tag()).await;
    let (status, _) = mallory
        .call(
            Method::POST,
            "/v1/builds/eject",
            Some(json!({ "resource": web })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A resource whose strategy is the repository's own Dockerfile (`dockerfile`: no builder is asked
/// for in the rules' place, so the analysis' builder is the Dockerfile, as the rules found it):
/// nothing to eject, and no branch or change request is written. This is the `builder` half of
/// eject's check; the `detected_builder` half, a builder asked for in place of a Dockerfile, is
/// `eject_refuses_a_static_site_whose_repository_has_a_dockerfile`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eject_refuses_a_resource_built_from_the_repositorys_dockerfile() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let (web, repo_ref) = node_resource_and_repo(
        &app,
        &mut alice,
        &slug,
        &con,
        json!({ "strategy": "dockerfile" }),
    )
    .await;
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let host = fake.fake();
    let (_, own, _) = host
        .commit_to(
            &repo_ref,
            "main",
            &std::collections::BTreeMap::from([(
                "Dockerfile".to_owned(),
                Some("FROM node:20\nCMD [\"node\", \"server.js\"]\n".to_owned()),
            )]),
            "a Dockerfile of its own",
        )
        .expect("a commit");
    let commits = host.commit_count(&repo_ref);
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/builds/eject",
            Some(json!({ "resource": web, "commit": own })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("Dockerfile is in the repository already: nothing to eject"),
        "{refused}"
    );
    assert_eq!(host.commit_count(&repo_ref), commits, "nothing is written");
    assert!(
        host.change_requests(&repo_ref).is_empty(),
        "{:?}",
        host.change_requests(&repo_ref)
    );
}

/// An app resource whose repository is a Vite single-page app, with `build`; its id.
async fn vite_resource(
    app: &App,
    alice: &mut Client,
    slug: &str,
    con: &str,
    name: &str,
    build: Value,
) -> String {
    vite_resource_and_repo(app, alice, slug, con, name, build)
        .await
        .0
}

/// As [`vite_resource`], with the repository.
async fn vite_resource_and_repo(
    app: &App,
    alice: &mut Client,
    slug: &str,
    con: &str,
    name: &str,
    build: Value,
) -> (String, ever_one_vcs_api::RepoRef) {
    let repo = format!("spa-{}", tag());
    let repo_ref = ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with(
            "fake-org",
            &repo,
            &[
                (
                    "package.json",
                    r#"{"name":"spa","private":true,"scripts":{"dev":"vite","build":"vite build"},"devDependencies":{"vite":"^5.4.0"}}"#,
                ),
                ("package-lock.json", r#"{"lockfileVersion":3}"#),
                (
                    "index.html",
                    r#"<div id="app"></div><script type="module" src="/src/main.js"></script>"#,
                ),
                ("src/main.js", "document.querySelector('#app').textContent = 'hi'"),
                ("public/robots.txt", "User-agent: *"),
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
    app.drain_consumers().await;
    (res["id"].as_str().unwrap().to_owned(), repo_ref)
}

/// The findings of `preview` (`builds.detect`'s answer) at `level`, each as its code.
fn findings_at(preview: &Value, level: &str) -> Vec<String> {
    preview["analysis"]["findings"]
        .as_array()
        .unwrap_or_else(|| panic!("{preview}"))
        .iter()
        .filter(|f| f["level"] == level)
        .map(|f| f["code"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The strategy is the resource's setting, which builds as the rules say when the directory does
/// not offer it, so the preview never refuses it: no `detect.builder_unavailable` (the Sources
/// tab's red finding), and the Dockerfile stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_preview_takes_the_strategy_as_set_and_shows_no_refusal() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    // `detect` on a static framework's site: the static site's Dockerfile, as the build makes it.
    let spa = vite_resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "spa",
        json!({ "strategy": "detect" }),
    )
    .await;
    // `static` with a hand-set output directory, on a Node server the detector gives none.
    let web = node_resource(
        &app,
        &mut alice,
        &slug,
        &con,
        json!({ "strategy": "static", "output_dir": "public" }),
    )
    .await;
    for (resource, line) in [
        (&spa, "FROM ghcr.io/ever-co/ever-one-static:prod\n"),
        (&web, "COPY --from=build /app/public /srv\n"),
    ] {
        let (status, preview) = alice
            .call(
                Method::POST,
                "/v1/builds/detect",
                Some(json!({ "resource": resource })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert!(
            preview["analysis"]["findings"]
                .as_array()
                .is_some_and(|f| f.iter().all(|f| f["code"] != "detect.builder_unavailable")),
            "{preview}"
        );
        assert_eq!(
            findings_at(&preview, "blocker"),
            Vec::<String>::new(),
            "{preview}"
        );
        assert!(
            !preview["analysis"]["next_actions"]
                .as_array()
                .is_some_and(|n| n.contains(&json!("set_build"))),
            "{preview}"
        );
        let dockerfile = preview["dockerfile"]
            .as_str()
            .unwrap_or_else(|| panic!("{preview}"));
        assert!(dockerfile.contains(line), "{line}: {dockerfile}");
    }
}

/// Beside the directory's own Dockerfile, the strategy is still taken, but the preview says, as a
/// warning, that it does not build from that Dockerfile: the build has only the resource's own
/// commands (here a start command, on a manifest with no start script). It blocks nothing, and the
/// Dockerfile the build writes is shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_preview_warns_when_the_strategy_passes_over_the_directorys_dockerfile() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let (web, own) = node_resource_with_its_own_dockerfile(
        &app,
        &mut alice,
        &slug,
        &con,
        json!({ "strategy": "detect", "start_command": "node api.js" }),
    )
    .await;
    let (status, preview) = alice
        .call(
            Method::POST,
            "/v1/builds/detect",
            Some(json!({ "resource": web, "commit": own })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(
        findings_at(&preview, "warning")
            .iter()
            .filter(|c| *c == "detect.builder_unavailable")
            .count(),
        1,
        "{preview}"
    );
    assert_eq!(
        findings_at(&preview, "blocker"),
        Vec::<String>::new(),
        "{preview}"
    );
    assert_eq!(
        preview["analysis"]["builder"], "dockerfile",
        "the directory's own builder: {preview}"
    );
    assert!(
        !preview["analysis"]["next_actions"]
            .as_array()
            .is_some_and(|n| n.contains(&json!("set_build"))),
        "{preview}"
    );
    let dockerfile = preview["dockerfile"]
        .as_str()
        .unwrap_or_else(|| panic!("{preview}"));
    assert!(dockerfile.contains("node api.js"), "{dockerfile}");
}

/// A Node.js service resource with `build`, whose repository then gets a Dockerfile of its own and
/// loses its start script; the resource's id and that commit.
async fn node_resource_with_its_own_dockerfile(
    app: &App,
    alice: &mut Client,
    slug: &str,
    con: &str,
    build: Value,
) -> (String, String) {
    let (web, repo_ref) = node_resource_and_repo(app, alice, slug, con, build).await;
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let (_, own, _) = fake
        .fake()
        .commit_to(
            &repo_ref,
            "main",
            &std::collections::BTreeMap::from([
                (
                    "Dockerfile".to_owned(),
                    Some("FROM node:20\nCOPY . .\nRUN npm ci\nEXPOSE 3000\nCMD [\"node\", \"api.js\"]\n".to_owned()),
                ),
                (
                    "package.json".to_owned(),
                    Some(r#"{"name":"web","dependencies":{"express":"^4.19.0"}}"#.to_owned()),
                ),
                ("server.js".to_owned(), None),
                (
                    "api.js".to_owned(),
                    Some("require('express')().listen(3000)".to_owned()),
                ),
            ]),
            "a Dockerfile of its own, and no start script",
        )
        .expect("a commit");
    (web, own)
}

/// The warning beside the directory's own Dockerfile says what the strategy needs, and drops to
/// information once the resource has it: `detect` with an install command, `static` with an output
/// directory (a setting, not a command, which the warning names).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_dockerfile_warning_clears_once_the_strategy_has_what_it_builds_with() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let (web, own) = node_resource_with_its_own_dockerfile(
        &app,
        &mut alice,
        &slug,
        &con,
        json!({ "strategy": "detect", "start_command": "node api.js" }),
    )
    .await;
    for (build, level, names_output_dir) in [
        (
            json!({ "strategy": "detect", "start_command": "node api.js" }),
            "warning",
            false,
        ),
        (
            json!({ "strategy": "detect", "start_command": "node api.js",
                    "install_command": "npm ci" }),
            "info",
            false,
        ),
        (json!({ "strategy": "static" }), "warning", true),
        (
            json!({ "strategy": "static", "output_dir": "public" }),
            "info",
            true,
        ),
    ] {
        let (status, current) = alice
            .call(Method::GET, &format!("/v1/resources/{web}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{current}");
        let mut spec = current["spec"].clone();
        spec["build"] = build.clone();
        let (status, body) = alice
            .call(
                Method::PATCH,
                &format!("/v1/resources/{web}"),
                Some(json!({ "spec": spec })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{build}: {body}");
        app.drain_consumers().await;
        let (status, preview) = alice
            .call(
                Method::POST,
                "/v1/builds/detect",
                Some(json!({ "resource": web, "commit": own })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{build}: {preview}");
        let said: Vec<&Value> = preview["analysis"]["findings"]
            .as_array()
            .unwrap_or_else(|| panic!("{preview}"))
            .iter()
            .filter(|f| f["code"] == "detect.builder_unavailable")
            .collect();
        assert_eq!(said.len(), 1, "{build}: {preview}");
        assert_eq!(said[0]["level"], level, "{build}: {}", said[0]);
        let fix = said[0]["fix"].as_str().unwrap_or_default();
        assert!(fix.contains("its own Dockerfile"), "{build}: {fix}");
        assert_eq!(
            fix.contains("`output_dir`"),
            names_output_dir,
            "{build}: {fix}"
        );
        assert_eq!(
            findings_at(&preview, "blocker"),
            Vec::<String>::new(),
            "{build}: {preview}"
        );
    }
}

/// Eject's other half. `static` asked on a site with a Dockerfile of its own builds the site (the
/// analysis's builder), and the Dockerfile is still the rules' builder (`detected_builder`):
/// nothing to eject.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eject_refuses_a_static_site_whose_repository_has_a_dockerfile() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let (spa, repo_ref) = vite_resource_and_repo(
        &app,
        &mut alice,
        &slug,
        &con,
        "spa",
        json!({ "strategy": "static" }),
    )
    .await;
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let host = fake.fake();
    let (_, own, _) = host
        .commit_to(
            &repo_ref,
            "main",
            &std::collections::BTreeMap::from([(
                "Dockerfile".to_owned(),
                Some("FROM node:20\nEXPOSE 3000\n".to_owned()),
            )]),
            "a Dockerfile of its own",
        )
        .expect("a commit");
    let (status, preview) = alice
        .call(
            Method::POST,
            "/v1/builds/detect",
            Some(json!({ "resource": spa, "commit": own })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(
        (
            &preview["analysis"]["builder"],
            &preview["analysis"]["detected_builder"]
        ),
        (&json!("static"), &json!("dockerfile")),
        "{preview}"
    );
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/builds/eject",
            Some(json!({ "resource": spa, "commit": own })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused.to_string().contains("is in the repository already"),
        "{refused}"
    );
    assert_eq!(
        host.change_requests(&repo_ref),
        [] as [ever_one_vcs_api::PullRequestInfo; 0]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_static_build_copies_the_built_site_into_the_static_image() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let spa = vite_resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "spa",
        json!({ "strategy": "static" }),
    )
    .await;
    let (status, preview) = alice
        .call(
            Method::POST,
            "/v1/builds/detect",
            Some(json!({ "resource": spa })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["strategy"], "static");
    let dockerfile = preview["dockerfile"]
        .as_str()
        .unwrap_or_else(|| panic!("{preview}"));
    for line in [
        " AS build\n",
        "RUN npm run build\n",
        "FROM ghcr.io/ever-co/ever-one-static:prod\n",
        "COPY --from=build /app/dist /srv\n",
        "EVER_STATIC_NOT_FOUND=spa",
        "EVER_STATIC_IMMUTABLE=",
    ] {
        assert!(dockerfile.contains(line), "{line}: {dockerfile}");
    }
    let (status, started) = alice
        .call(Method::POST, "/v1/builds", Some(json!({ "resource": spa })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let id = started["id"].as_str().unwrap();
    let done = drive_until(
        &app,
        &mut alice,
        id,
        started["program"].as_str().unwrap(),
        ended,
    )
    .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["strategy"], "static");
    let job = shared().job(id).unwrap();
    assert_eq!(job.strategy, Strategy::Static);
    assert_eq!(job.dockerfile, None);
    let detect = job.detect.unwrap();
    assert_eq!(
        (detect.output_dir, detect.spa),
        (None, None),
        "the detector decides"
    );

    // The settings win: another directory, no single-page fallback.
    let site = vite_resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "site",
        json!({ "strategy": "static", "output_dir": "public", "spa": false }),
    )
    .await;
    let (status, preview) = alice
        .call(
            Method::POST,
            "/v1/builds/detect",
            Some(json!({ "resource": site })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let dockerfile = preview["dockerfile"].as_str().unwrap();
    assert!(
        dockerfile.contains("COPY --from=build /app/public /srv\n"),
        "{dockerfile}"
    );
    assert!(
        dockerfile.contains("EVER_STATIC_NOT_FOUND=page"),
        "{dockerfile}"
    );
    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/builds",
            Some(json!({ "resource": site })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let id = started["id"].as_str().unwrap();
    drive_until(
        &app,
        &mut alice,
        id,
        started["program"].as_str().unwrap(),
        ended,
    )
    .await;
    let detect = shared().job(id).unwrap().detect.unwrap();
    assert_eq!(detect.output_dir.as_deref(), Some("public"));
    assert_eq!(detect.spa, Some(false));
}

/// The Compose file of the stack test (spec 032 scenario 6, A-H11-19): `web` and `jobs` build the
/// same context alike, `worker` its own, `cache` pulls an image of the workspace's registry, and
/// `tools` is a service the stack does not run.
const STACK_COMPOSE: &str = "services:
  web:
    build:
      context: ./web
      args: { EVER_FAKE_BUILD_MS: '1500' }
  jobs:
    build:
      context: web
      args: { EVER_FAKE_BUILD_MS: '1500' }
  worker:
    build:
      context: ./worker
      dockerfile: Dockerfile.worker
      args: { EVER_FAKE_BUILD_MS: '1500', MODE: queue }
  cache:
    image: registry.builds.test/library/valkey:8
  tools:
    build: ./tools
";

/// A stack resource building from a repository with [`STACK_COMPOSE`]; its id.
async fn stack_resource(app: &App, alice: &mut Client, slug: &str, con: &str) -> String {
    let repo = format!("stack-{}", tag());
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .create_with(
            "fake-org",
            &repo,
            &[
                ("compose.yaml", STACK_COMPOSE),
                ("web/Dockerfile", "FROM scratch\nCOPY . /srv\n"),
                ("web/index.html", "hi"),
                ("worker/Dockerfile.worker", "FROM scratch\nCOPY . /app\n"),
                ("tools/Dockerfile", "FROM scratch\n"),
            ],
        )
        .expect("a fresh repository");
    let (status, res) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "stack", "name": "shop",
                "spec": {
                    "source": { "kind": "git", "connection": con, "repo": format!("fake-org/{repo}"),
                                "ref": { "branch": "main" } },
                    "build": { "strategy": "stack" },
                    "processes": [
                        { "name": "web" }, { "name": "jobs" }, { "name": "worker" }, { "name": "cache" },
                    ],
                },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    app.drain_consumers().await;
    res["id"].as_str().unwrap().to_owned()
}

/// The parts of the stack build `id`: `(build, program, processes)`, by their first process.
async fn parts_of(app: &App, id: &str) -> Vec<(String, String, Vec<String>)> {
    let mut parts: Vec<(String, String, Vec<String>)> = sqlx::query_as(
        "SELECT id, program_id, processes FROM p_builds.builds WHERE parent_id = $1",
    )
    .bind(id)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    parts.sort_by(|a, b| a.2.cmp(&b.2));
    parts
}

/// Spec 032 scenario 6 and A-H11-19: a stack builds each distinct build context once, its parts
/// in parallel, pins its pulled image, and names every process's image by digest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stack_builds_each_context_once_in_parallel_and_pins_what_it_pulls() {
    use ever_one_image_registry_api::{ImageRegistry as _, Platform, RepoScope};

    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    // The pulled image is in the workspace's registry.
    let registry = ever_one_plugin_registry_fake::shared().registry("registry.builds.test");
    let grant = registry
        .grant(
            &[RepoScope::push("library/valkey")],
            std::time::Duration::from_secs(300),
        )
        .await
        .unwrap();
    let valkey = registry
        .push(
            &grant,
            "library/valkey",
            "8",
            &[Platform::linux("amd64")],
            &tag(),
        )
        .unwrap()
        .to_string();
    let shop = stack_resource(&app, &mut alice, &slug, &con).await;
    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/builds",
            Some(json!({ "resource": shop })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let id = started["id"].as_str().unwrap().to_owned();
    let program = started["program"].as_str().unwrap().to_owned();

    // The plan starts two parts: `jobs` and `web` share one. Every test app shares one job queue,
    // and the stack's start queued a `programs.run` for its program: a parallel test's job drain
    // may be driving it, and `drive_program` then does nothing. So drive it until the parts exist.
    let mut parts = Vec::new();
    for _ in 0..super::looks(250) {
        app.drive_program(&program).await;
        parts = parts_of(&app, &id).await;
        if parts.len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    let processes: Vec<Vec<String>> = parts.iter().map(|p| p.2.clone()).collect();
    assert_eq!(
        processes,
        [
            vec!["jobs".to_owned(), "web".to_owned()],
            vec!["worker".to_owned()]
        ]
    );
    // Both run at once. Each part is driven until its build has left `queued`, for the same reason:
    // a parallel drain may hold a part's program, and the part is then still queued when read.
    for (part, part_program, _) in &parts {
        drive_until(&app, &mut alice, part, part_program, |b| {
            b["status"] != "queued"
        })
        .await;
    }
    for (part, _, _) in &parts {
        let b = super::builds::build(&mut alice, part).await;
        assert_eq!(b["status"], "running", "{b}");
        assert_eq!(b["strategy"], "dockerfile");
        assert_eq!(b["parent_id"], id.as_str());
    }
    let web = shared().job(&parts[0].0).unwrap();
    assert_eq!(web.strategy, Strategy::Dockerfile);
    assert_eq!(
        (web.context.as_str(), web.dockerfile.as_deref()),
        ("web", Some("web/Dockerfile"))
    );
    assert!(
        web.outputs[0].tags.iter().any(|t| t.ends_with("-jobs")),
        "{:?}",
        web.outputs[0].tags
    );
    let worker = shared().job(&parts[1].0).unwrap();
    assert_eq!(
        (worker.context.as_str(), worker.dockerfile.as_deref()),
        ("worker", Some("worker/Dockerfile.worker"))
    );
    assert_eq!(worker.args["MODE"], "queue");

    // Every part ends, then the stack.
    let mut done = Value::Null;
    for _ in 0..super::looks(250) {
        for (_, part_program, _) in &parts {
            app.drive_program(part_program).await;
        }
        app.drive_program(&program).await;
        done = super::builds::build(&mut alice, &id).await;
        if ended(&done) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["strategy"], "stack");
    let images = &done["images"];
    for process in ["web", "jobs", "worker", "cache"] {
        assert!(
            images[process]
                .as_str()
                .is_some_and(|i| i.contains("@sha256:")),
            "{process}: {images}"
        );
    }
    assert_eq!(images["web"], images["jobs"], "one build for both");
    assert_ne!(images["web"], images["worker"]);
    assert_eq!(
        images["cache"].as_str().unwrap(),
        format!("registry.builds.test/library/valkey@{valkey}")
    );
    assert!(images.get("tools").is_none(), "not a process: {images}");

    // Again: both parts are reused, no builder runs.
    let (status, again) = alice
        .call(
            Method::POST,
            "/v1/builds",
            Some(json!({ "resource": shop })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
    let again_id = again["id"].as_str().unwrap();
    let again = drive_until(
        &app,
        &mut alice,
        again_id,
        again["program"].as_str().unwrap(),
        ended,
    )
    .await;
    assert_eq!(again["status"], "succeeded", "{again}");
    assert_eq!(again["images"], *images);
    assert_eq!(
        parts_of(&app, again_id).await,
        [] as [(String, String, Vec<String>); 0]
    );
}
