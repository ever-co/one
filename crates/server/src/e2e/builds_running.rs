//! Running builds well end to end (spec 032 / H11) on the assembled app, real Postgres, the fake
//! Git host, registry and builder: reuse of an identical build (A-H11-8), the untrusted mode that
//! never writes the cache (A-H11-10) and is refused on a registry whose grants do not narrow the
//! credential, at its checks and where its grant is minted, the limits and the time limit
//! (A-H11-20), the target fallback, and the build's log kept redacted and truncated (A-H11-21).

use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_build_api::{BuilderInfo, BuilderTier, Checkout, GitAuth};
use ever_one_image_registry_api::{Capabilities, RepoScope};
use ever_one_plugin_builder_fake::shared;
use serde_json::{Value, json};

use super::builds::{build, drive_until, ended, resource, setup, slots_of, tag};
use super::{App, Client, app_with};

async fn app() -> Option<App> {
    app_with(
        "http://localhost:8970",
        json!({
            "registry-fake": { "enabled": true },
            "builder-fake": { "enabled": true },
            "logs": { "retain_bodies": true },
        }),
    )
    .await
}

async fn start_with(alice: &mut Client, body: Value) -> (StatusCode, Value) {
    alice.call(Method::POST, "/v1/builds", Some(body)).await
}

async fn started(alice: &mut Client, body: Value) -> (String, String) {
    let (status, out) = start_with(alice, body).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    (
        out["id"].as_str().unwrap().to_owned(),
        out["program"].as_str().unwrap().to_owned(),
    )
}

/// When to stop waiting for the 60,000-line build's 50,001 kept lines to reach the logs plugin: far
/// more than they need on a busy machine (they go in the background, beside every other test).
const FORWARD_BOUND_SECS: u64 = 600;

async fn run_to_end(app: &App, alice: &mut Client, body: Value) -> Value {
    let (id, program) = started(alice, body).await;
    drive_until(app, alice, &id, &program, ended).await
}

/// A-H11-8: an identical second request starts no builder; `force` and `no_cache` build again. A
/// `no_cache` build's grant opens its image's repository only, no cache (not the cache for push).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_identical_build_is_reused_and_force_builds_again() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let web = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "web",
        json!({ "build_args": { "MODE": "a" } }),
    )
    .await;
    let first = run_to_end(&app, &mut alice, json!({ "resource": web })).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    assert!(
        first["fingerprint"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    let first_id = first["id"].as_str().unwrap();

    let again = run_to_end(&app, &mut alice, json!({ "resource": web })).await;
    assert_eq!(again["status"], "succeeded", "{again}");
    assert_eq!(again["reused_from"], first_id, "{again}");
    assert_eq!(again["images"], first["images"]);
    assert_eq!(again["fingerprint"], first["fingerprint"]);
    let again_id = again["id"].as_str().unwrap();
    assert!(
        !shared().started().iter().any(|b| b == again_id),
        "no builder ran"
    );
    assert_eq!(again["executor"], Value::Null);

    let mut no_cache = String::new();
    for asked in [json!({ "force": true }), json!({ "no_cache": true })] {
        let mut body = json!({ "resource": web });
        body.as_object_mut()
            .unwrap()
            .extend(asked.as_object().unwrap().clone());
        let built = run_to_end(&app, &mut alice, body).await;
        assert_eq!(built["status"], "succeeded", "{built}");
        assert_eq!(built["reused_from"], Value::Null, "{asked}: {built}");
        let id = built["id"].as_str().unwrap();
        assert!(
            shared().started().iter().any(|b| b == id),
            "{asked}: a builder ran"
        );
        id.clone_into(&mut no_cache);
    }
    // `no_cache` neither imports nor exports a cache. Its job is found by its build's id: the fake
    // builder is the whole process's, and other tests' builds start beside this one.
    let job = shared().job(&no_cache).unwrap();
    assert!(job.no_cache);
    assert!(job.cache.import.is_empty() && job.cache.export.is_none());
    assert_eq!(
        job.outputs[0].grant.scopes,
        [RepoScope::push(format!(
            "acme/{}/web",
            ws.to_string().to_lowercase()
        ))],
        "a `no_cache` build's grant opens no cache"
    );
}

/// A-H11-10: an untrusted build imports the cache and never exports it; a trusted one does. The
/// references name the grant's registry, and the grants open exactly the image's repository and the
/// cache: for push when trusted, for pull when untrusted (otherwise an untrusted build's grant
/// could write the cache trusted builds read).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_build_reads_the_cache_and_never_writes_it() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let api = resource(&app, &mut alice, &slug, &con, "api", json!({})).await;
    let trusted = run_to_end(&app, &mut alice, json!({ "resource": api })).await;
    assert_eq!(trusted["status"], "succeeded", "{trusted}");
    let job = shared().job(trusted["id"].as_str().unwrap()).unwrap();
    // The cache is named with the registry it lives in, as the image is: a reference without its
    // host resolves to Docker Hub, or to its first part when that looks like a host. The grant
    // names repositories within its registry, without the host.
    let repository = format!("acme/{}/api", ws.to_string().to_lowercase());
    let cache_repository = format!("{repository}/cache");
    let cache = format!("registry.builds.test/{cache_repository}:main");
    assert_eq!(
        job.cache.export.as_deref(),
        Some(cache.as_str()),
        "{:?}",
        job.cache
    );
    assert_eq!(job.cache.import, std::slice::from_ref(&cache));
    let grant = &job.outputs[0].grant;
    assert_eq!(grant.registry, "registry.builds.test");
    assert_eq!(
        grant.scopes,
        [
            RepoScope::push(repository.clone()),
            RepoScope::push(cache_repository.clone())
        ],
        "a trusted build's grant reads and writes its cache, and nothing else"
    );
    let exported_before = shared().exports().iter().filter(|e| **e == cache).count();

    let fork = run_to_end(
        &app,
        &mut alice,
        json!({ "resource": api, "untrusted": true, "force": true }),
    )
    .await;
    assert_eq!(fork["status"], "succeeded", "{fork}");
    assert_eq!(fork["trust"], "untrusted");
    let job = shared().job(fork["id"].as_str().unwrap()).unwrap();
    assert_eq!(job.cache.export, None, "an untrusted build never exports");
    assert_eq!(
        job.cache.import,
        std::slice::from_ref(&cache),
        "it still reads the cache"
    );
    assert_eq!(job.trust, ever_one_build_api::Trust::Untrusted);
    assert_eq!(
        job.outputs[0].grant.scopes,
        [
            RepoScope::push(repository),
            RepoScope::pull(cache_repository)
        ],
        "an untrusted build's grant only reads the cache"
    );
    let exported_after = shared().exports().iter().filter(|e| **e == cache).count();
    assert_eq!(
        exported_after, exported_before,
        "the cache write log did not grow"
    );
}

/// On a registry whose grants do not narrow its credential (a standing user and password, an
/// account-wide password, a service account's token), an untrusted build is refused before it gets
/// any credential. No grant is minted for it, no job reaches a builder, and the refusal names the
/// registry and the registries that narrow a grant. A trusted build there builds (the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_build_is_refused_on_a_registry_whose_grants_do_not_narrow() {
    let Some(app) = app().await else { return };
    let (mut alice, _, slug, con) = setup(&app, &tag()).await;
    let host = format!("registry.standing-{}.test", tag());
    let registry = ever_one_plugin_registry_fake::shared().registry_with(
        &host,
        Capabilities {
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
    let api = resource(&app, &mut alice, &slug, &con, "api", json!({})).await;
    let trusted = run_to_end(&app, &mut alice, json!({ "resource": api })).await;
    assert_eq!(trusted["status"], "succeeded", "{trusted}");
    let granted = registry.granted().len();
    assert!(granted > 0, "the control: a trusted build there is granted");

    let fork = run_to_end(
        &app,
        &mut alice,
        json!({ "resource": api, "untrusted": true, "force": true }),
    )
    .await;
    assert_eq!(fork["status"], "failed", "{fork}");
    let error = fork["error"].as_str().unwrap_or_default();
    for named in [
        host.as_str(),
        "an untrusted build",
        "provider `builtin`",
        "flavour `acr`",
        "Untrusted builds and the registry",
    ] {
        assert!(error.contains(named), "{named}: {error}");
    }
    assert_eq!(
        registry.granted().len(),
        granted,
        "no grant was minted for the untrusted build"
    );
    assert!(
        shared().job(fork["id"].as_str().unwrap()).is_none(),
        "no job reached a builder"
    );
}

/// The push target is resolved again where the grant is minted, and the workspace's push registry
/// may have changed since the build's first checks. An untrusted build is refused there too: the
/// registry here says its grants narrow to the plan's and the job's checks, then not, as a push
/// registry switched in between would. No grant is minted for it and no job reaches a builder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_build_is_refused_where_its_grant_is_minted_too() {
    let Some(app) = app().await else { return };
    let (mut alice, _, slug, con) = setup(&app, &tag()).await;
    let host = format!("registry.switched-{}.test", tag());
    let registry = ever_one_plugin_registry_fake::shared().registry_with(
        &host,
        Capabilities {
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
                json!({ "name": "Switched", "provider": "fake", "flavour": "generic",
                         "endpoint": host, "namespace": "switched", "default_push": true }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{reg}");
    let api = resource(&app, &mut alice, &slug, &con, "api", json!({})).await;
    let (reads, granted) = (registry.capability_reads(), registry.granted().len());
    registry.narrow_for(2);
    let fork = run_to_end(
        &app,
        &mut alice,
        json!({ "resource": api, "untrusted": true, "force": true }),
    )
    .await;
    assert_eq!(fork["status"], "failed", "{fork}");
    let error = fork["error"].as_str().unwrap_or_default();
    for named in [host.as_str(), "an untrusted build", "provider `builtin`"] {
        assert!(error.contains(named), "{named}: {error}");
    }
    assert_eq!(
        registry.capability_reads() - reads,
        3,
        "read at the plan, at the job's inputs and where the grant is minted"
    );
    assert_eq!(
        registry.granted().len(),
        granted,
        "no grant was minted for the untrusted build"
    );
    assert!(
        shared().job(fork["id"].as_str().unwrap()).is_none(),
        "no job reached a builder"
    );
}

/// Spec 033 / H12 A-H12-4 (decision 11), the build half: a resource the previews plugin marked
/// untrusted (a fork's preview) builds untrusted whoever asks: no build secret reaches the builder,
/// a required one fails the build by name, it never exports the cache, and it runs only on an
/// isolated builder. The same resource trusted gets the secret (the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_previews_build_gets_no_secret_and_only_an_isolated_builder() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let web = resource(&app, &mut alice, &slug, &con, "web", json!({})).await;
    let planted = format!("untrusted-build-secret-{}", tag());
    set_variable(
        &mut alice,
        json!({ "resource": web, "name": "NPM_TOKEN", "kind": "secret", "value": planted, "phase": "build" }),
    )
    .await;
    set_variable(
        &mut alice,
        json!({ "resource": web, "name": "API_URL", "value": "https://api.example.com", "phase": "build" }),
    )
    .await;
    // The control: trusted, it gets the secret.
    let trusted = run_to_end(&app, &mut alice, json!({ "resource": web })).await;
    assert_eq!(trusted["status"], "succeeded", "{trusted}");
    let job = shared().job(trusted["id"].as_str().unwrap()).unwrap();
    assert!(
        job.secrets.contains_key("NPM_TOKEN"),
        "{:?}",
        job.secrets.keys()
    );

    // Marked as the previews plugin marks a fork's instance: the platform makes it untrusted.
    sqlx::query("UPDATE p_resources.resources SET untrusted = true WHERE id = $1")
        .bind(&web)
        .execute(app.inspect())
        .await
        .unwrap();
    let fork = run_to_end(&app, &mut alice, json!({ "resource": web })).await;
    assert_eq!(fork["status"], "succeeded", "{fork}");
    assert_eq!(fork["trust"], "untrusted", "{fork}");
    assert_ne!(
        fork["reused_from"], trusted["id"],
        "a trusted build never stands in for an untrusted one"
    );
    let job = shared().job(fork["id"].as_str().unwrap()).unwrap();
    assert!(job.secrets.is_empty(), "{:?}", job.secrets.keys());
    assert_eq!(
        job.args.get("API_URL").map(String::as_str),
        Some("https://api.example.com"),
        "plain variables still reach it"
    );
    assert!(!job.args.values().any(|v| v.contains(&planted)));
    assert_eq!(job.cache.export, None, "it never exports the cache");
    assert_eq!(job.trust, ever_one_build_api::Trust::Untrusted);

    // Only an isolated builder runs it: a plain builder node is not enough.
    shared().set_builders(
        ws,
        vec![BuilderInfo {
            id: format!("plain-{}", tag()),
            executor: "fake".into(),
            tier: BuilderTier::Node,
            arch: vec!["amd64".into(), "arm64".into()],
            slots: 4,
            isolated: false,
        }],
    );
    let refused = run_to_end(&app, &mut alice, json!({ "resource": web, "force": true })).await;
    assert_eq!(refused["status"], "failed", "{refused}");
    let why = refused["error"].as_str().unwrap_or_default();
    assert!(
        why.starts_with("no-builder:") && why.contains("ever.untrusted-builds=true"),
        "{refused}"
    );
    shared().set_builders(ws, vec![ever_one_plugin_builder_fake::default_builder()]);

    // A required secret fails it by name, never by value.
    set_variable(
        &mut alice,
        json!({ "resource": web, "name": "SIGNING_KEY", "kind": "secret", "value": "signing-value",
                "phase": "build", "required": true }),
    )
    .await;
    let failed = run_to_end(&app, &mut alice, json!({ "resource": web, "force": true })).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let error = failed["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("untrusted-secret:") && error.contains("SIGNING_KEY"),
        "{failed}"
    );
    assert!(!error.contains("signing-value"), "{failed}");
}

/// A-H11-20: the 5th concurrent build of a workspace waits; the 51st open build answers 429.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_runs_four_builds_and_queues_at_most_fifty() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let slow = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "slow",
        json!({ "build_args": { "EVER_FAKE_BUILD_MS": "300000" } }),
    )
    .await;
    let mut builds = Vec::new();
    for _ in 0..5 {
        builds.push(started(&mut alice, json!({ "resource": slow, "force": true })).await);
    }
    // Drive every program a few rounds: four reach the builder, the fifth waits at admit.
    for _ in 0..6 {
        for (_, program) in &builds {
            app.drive_program(program).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let mut statuses = Vec::new();
    for (id, _) in &builds {
        statuses.push(
            build(&mut alice, id).await["status"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let running = statuses.iter().filter(|s| *s == "running").count();
    let queued = statuses.iter().filter(|s| *s == "queued").count();
    assert_eq!((running, queued), (4, 1), "{statuses:?}");

    // 45 more wait (50 open), the next one is refused.
    for _ in 0..45 {
        builds.push(started(&mut alice, json!({ "resource": slow, "force": true })).await);
    }
    let (status, refused) =
        start_with(&mut alice, json!({ "resource": slow, "force": true })).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{refused}");

    // Leave nothing running: every build is asked to stop and the running ones end now.
    for (id, _) in &builds {
        let _ = alice
            .call(Method::POST, &format!("/v1/builds/{id}/cancel"), None)
            .await;
    }
    for (id, program) in builds.iter().take(5) {
        drive_until(&app, &mut alice, id, program, ended).await;
        assert_eq!(slots_of(&app, id).await, 0);
    }
}

/// Decision 20, at the same moment: six builds whose programs all run at once. Their admits take
/// turns and count the builds already let in, so four are admitted and run, two wait at admit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admits_at_the_same_moment_let_in_four_builds_only() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let slow = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "slow",
        json!({ "build_args": { "EVER_FAKE_BUILD_MS": "300000" } }),
    )
    .await;
    let mut builds = Vec::new();
    for _ in 0..6 {
        builds.push(started(&mut alice, json!({ "resource": slow, "force": true })).await);
    }
    let ids: Vec<String> = builds.iter().map(|(id, _)| id.clone()).collect();
    // Every program at once, round after round: the admits race each other, and never more than
    // four builds are let in or run. Keep driving until the four let in run: a schedule that lost
    // a builder slot to another one at the same moment waits a few seconds before it looks again.
    let mut statuses = Vec::new();
    for round in 0..super::looks(500) {
        futures_util::future::join_all(
            builds.iter().map(|(_, program)| app.drive_program(program)),
        )
        .await;
        let admitted: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_builds.builds WHERE id = ANY($1) AND admitted_at IS NOT NULL",
        )
        .bind(&ids)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        assert!(admitted <= 4, "round {round}: {admitted} builds let in");
        statuses.clear();
        for id in &ids {
            statuses.push(
                build(&mut alice, id).await["status"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        let running = statuses.iter().filter(|s| *s == "running").count();
        assert!(running <= 4, "round {round}: {statuses:?}");
        if round >= 3 && admitted == 4 && running == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let running = statuses.iter().filter(|s| *s == "running").count();
    let queued = statuses.iter().filter(|s| *s == "queued").count();
    assert_eq!((running, queued), (4, 2), "{statuses:?}");
    for id in &ids {
        let _ = alice
            .call(Method::POST, &format!("/v1/builds/{id}/cancel"), None)
            .await;
    }
    for (id, program) in &builds {
        drive_until(&app, &mut alice, id, program, ended).await;
        assert_eq!(slots_of(&app, id).await, 0);
    }
}

async fn set_variable(alice: &mut Client, body: Value) -> String {
    let (status, out) = alice
        .call(Method::POST, "/v1/secrets/variables", Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{body} → {out}");
    out["variable"]["id"].as_str().unwrap().to_owned()
}

/// Decision 15, A-H11-6: the resource's build-phase variables reach the builder (plain ones as
/// build arguments, secret ones as build secrets, never a runtime-only one or one that steers the
/// engine); the predefined values never change the fingerprint, a secret's new value does; and a
/// secret found in the image fails the build before any push, naming the secret, never its value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_variables_reach_the_builder_and_a_secret_in_the_image_fails_the_build() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let web = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "web",
        json!({ "build_args": { "MODE": "a" } }),
    )
    .await;
    let token = set_variable(
        &mut alice,
        json!({ "resource": web, "name": "NPM_TOKEN", "kind": "secret", "value": "npm-secret-value-1", "phase": "build" }),
    )
    .await;
    for body in [
        json!({ "resource": web, "name": "API_URL", "value": "https://api.example.com", "phase": "both" }),
        json!({ "resource": web, "name": "RUNTIME_ONLY", "value": "x" }),
        json!({ "resource": web, "name": "DOCKER_HOST", "value": "tcp://elsewhere:2375", "phase": "build" }),
    ] {
        set_variable(&mut alice, body).await;
    }
    let first = run_to_end(&app, &mut alice, json!({ "resource": web })).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let first_id = first["id"].as_str().unwrap().to_owned();
    let job = shared().job(&first_id).unwrap();
    let arg = |name: &str| job.args.get(name).cloned();
    assert_eq!(arg("API_URL").as_deref(), Some("https://api.example.com"));
    assert_eq!(arg("MODE").as_deref(), Some("a"));
    assert_eq!(arg("EVER_ONE_BUILD").as_deref(), Some(first_id.as_str()));
    assert!(arg("EVER_ONE_GIT_SHA").is_some(), "{:?}", job.args.keys());
    for absent in ["RUNTIME_ONLY", "DOCKER_HOST", "NPM_TOKEN"] {
        assert!(arg(absent).is_none(), "{absent}: {:?}", job.args.keys());
    }
    assert_eq!(
        job.secrets
            .get("NPM_TOKEN")
            .map(|v| v.expose().to_owned())
            .as_deref(),
        Some("npm-secret-value-1")
    );

    // The predefined values change every build, never the fingerprint: the same request reuses.
    let again = run_to_end(&app, &mut alice, json!({ "resource": web })).await;
    assert_eq!(again["reused_from"], first_id.as_str(), "{again}");
    // A secret's new value is a new version, so a new fingerprint: it builds again.
    let updated = set_variable(
        &mut alice,
        json!({ "resource": web, "name": "NPM_TOKEN", "kind": "secret", "value": "npm-secret-value-2", "phase": "build" }),
    )
    .await;
    assert_eq!(updated, token);
    let changed = run_to_end(&app, &mut alice, json!({ "resource": web })).await;
    assert_eq!(changed["status"], "succeeded", "{changed}");
    assert!(changed["reused_from"].is_null(), "{changed}");
    assert_ne!(changed["fingerprint"], first["fingerprint"]);

    // The image holds the secret: the build fails before any push, naming it.
    let leaky = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "leaky",
        json!({ "build_args": { "EVER_FAKE_IMAGE_LEAK": "1" } }),
    )
    .await;
    set_variable(
        &mut alice,
        json!({ "resource": leaky, "name": "NPM_TOKEN", "kind": "secret", "value": "npm-secret-value-3", "phase": "build" }),
    )
    .await;
    let failed = run_to_end(&app, &mut alice, json!({ "resource": leaky })).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let error = failed["error"].as_str().unwrap_or_default();
    assert!(
        error.starts_with("secret-leak:") && error.contains("`NPM_TOKEN`"),
        "{failed}"
    );
    assert!(
        !failed.to_string().contains("npm-secret-value-3"),
        "{failed}"
    );
    assert!(
        failed["images"]
            .as_object()
            .is_none_or(serde_json::Map::is_empty),
        "{failed}"
    );
}

/// Decision 16: the certificate authority the workspace keeps for its registry reaches the
/// builder with the job (for pulls, pushes and the read-back), never as a build argument.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registrys_certificate_authority_reaches_the_builder() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let (status, list) = alice
        .call(Method::GET, "/v1/registry/registries", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let registry = list
        .as_array()
        .or_else(|| list["registries"].as_array())
        .and_then(|rows| rows.iter().find(|r| r["name"] == "Main"))
        .and_then(|r| r["id"].as_str())
        .unwrap_or_else(|| panic!("{list}"))
        .to_owned();
    let pem = "-----BEGIN CERTIFICATE-----
MIIBtest
-----END CERTIFICATE-----
";
    let (status, out) = alice
        .call(
            Method::PATCH,
            &format!("/v1/registry/registries/{registry}"),
            Some(json!({ "ca_bundle": pem })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let web = resource(&app, &mut alice, &slug, &con, "web", json!({})).await;
    let done = run_to_end(&app, &mut alice, json!({ "resource": web })).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let job = shared().job(done["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        job.registry_cas
            .get("registry.builds.test")
            .map(String::as_str),
        Some(pem)
    );
    assert!(job.args.values().all(|v| !v.contains("BEGIN CERTIFICATE")));
}

/// A-H11-20: a build past its time limit ends `failed` with `timeout:` and frees its slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_past_its_time_limit_ends_and_frees_its_slot() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let long = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "long",
        json!({ "timeout_minutes": 1, "build_args": { "EVER_FAKE_BUILD_MS": "600000" } }),
    )
    .await;
    let (id, program) = started(&mut alice, json!({ "resource": long })).await;
    let mut last = Value::Null;
    for _ in 0..super::looks(500) {
        app.drive_program(&program).await;
        last = build(&mut alice, &id).await;
        if ended(&last) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(last["status"], "failed", "{last}");
    assert!(
        last["error"].as_str().unwrap().starts_with("timeout:"),
        "{last}"
    );
    assert_eq!(last["timeout_secs"], 60);
    assert_eq!(slots_of(&app, &id).await, 0);
}

/// The target fallback: a workspace whose only builder is the resource's own target builds
/// there, capped, and its log says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_on_the_resources_own_target_is_capped_and_says_so() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": format!("lab-{}", tag()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target = target["id"].as_str().unwrap().to_owned();
    let web = resource(&app, &mut alice, &slug, &con, "web", json!({})).await;
    let (status, placed) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{web}/move"),
            Some(json!({ "placement": { "target": target } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{placed}");
    shared().set_builders(
        ws,
        vec![BuilderInfo {
            id: target.clone(),
            executor: "fake".into(),
            tier: BuilderTier::Target,
            arch: vec!["amd64".into()],
            slots: 1,
            isolated: false,
        }],
    );
    let done = run_to_end(&app, &mut alice, json!({ "resource": web })).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["builder"], target.as_str());
    let id = done["id"].as_str().unwrap();
    assert!(shared().assignment(id).unwrap().target_fallback);
    let (_, log) = alice
        .call(Method::GET, &format!("/v1/builds/{id}/logs"), None)
        .await;
    assert!(
        log["lines"].as_array().unwrap().iter().any(|l| l["line"]
            .as_str()
            .unwrap()
            .contains("the resource's own target")),
        "{log}"
    );
}

/// A build's lines after a restart (`keep_lines` would keep them as they came when this process
/// holds no redactor for the build). The redactor lives in the memory of the process that started
/// the build, and the job's secret values are never stored, so a process that polls the build after
/// a restart cannot hide them: it hides the lines, saying how many, and the message of its failure
/// too. A leaking build that fails is started by one app, which keeps its first page with the
/// redactor it holds; that app is dropped, and another on the same database polls the build to its
/// end. Control: the first page is kept as it came.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_builds_lines_after_a_restart_are_hidden_without_its_redactor() {
    let Some(first) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&first, &tag()).await;
    let leaky = resource(
        &first,
        &mut alice,
        &slug,
        &con,
        "leaky",
        json!({ "build_args": {
            "EVER_FAKE_LOG_LINES": "8", "EVER_FAKE_LOG_PAGE": "4", "EVER_FAKE_LEAK": "1",
            "EVER_FAKE_FAIL": "1"
        } }),
    )
    .await;
    let (id, program) = started(&mut alice, json!({ "resource": leaky })).await;
    let lines = |app: &App| {
        let pool = app.inspect().clone();
        let id = id.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT line FROM p_builds.log_lines WHERE build_id = $1 ORDER BY seq",
            )
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    // The first app starts the build and keeps its first page.
    for _ in 0..super::looks(250) {
        first.drive_program(&program).await;
        if !lines(&first).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let before = lines(&first).await;
    assert!(
        before.iter().any(|l| l.starts_with("checking out")),
        "control: the first page, kept with the redactor: {before:?}"
    );
    let job = shared().job(&id).unwrap();
    let Checkout::Git {
        auth: GitAuth::Header { value, .. },
        ..
    } = &job.checkout
    else {
        panic!("the fake host leases a header credential");
    };
    let leaked = value.expose().to_owned();
    // A restart: the process that held the redactor is gone.
    drop(first);
    let Some(second) = app().await else { return };
    // The same person on the new process: their session is in the database.
    let mut alice = Client {
        router: second.assembled.router.clone(),
        ..alice
    };
    let done = drive_until(&second, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "failed");
    let after = lines(&second).await;
    let holding = after.iter().filter(|l| l.contains(&leaked)).count();
    let hidden: Vec<&String> = after.iter().filter(|l| l.contains("hidden")).collect();
    let error = done["error"].as_str().unwrap_or_default();
    assert_eq!(
        (
            holding,
            hidden.is_empty(),
            error.contains(&leaked),
            error.contains("hidden")
        ),
        (0, false, false, true),
        "(lines holding the clone credential, no line saying lines were hidden, the error holding \
         it, the error saying it hid the message): {hidden:?}"
    );
    assert!(after.starts_with(&before), "control: the first page stays");
    // Every other place a build's text is kept.
    assert_eq!(
        sinks_holding(&second, &done, &program, &leaked).await,
        Sinks::default(),
        "the places holding the clone credential"
    );
}

/// Whether each place a build's text is kept holds `leaked`: the build's tail (`log_tail`, the
/// view's too), the `logs` plugin's records, its `build.failed` event and its program's outcome and
/// events.
#[allow(
    clippy::struct_excessive_bools,
    reason = "one flag per place a build's text is kept"
)]
#[derive(Debug, Default, PartialEq, Eq)]
struct Sinks {
    log_tail: bool,
    records: bool,
    event: bool,
    outcome: bool,
    program_events: bool,
}

async fn sinks_holding(app: &App, done: &Value, program: &str, leaked: &str) -> Sinks {
    let id = done["id"].as_str().unwrap_or_default();
    let tail: Option<String> =
        sqlx::query_scalar("SELECT log_tail FROM p_builds.builds WHERE id = $1")
            .bind(id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    // The kept lines reach the logs plugin off the build's steps: the last within a few seconds.
    let mut records = Vec::new();
    for _ in 0..super::looks(250) {
        records = sqlx::query_scalar::<_, Option<String>>(
            "SELECT message FROM p_logs.records WHERE attributes->>'build_id' = $1",
        )
        .bind(id)
        .fetch_all(app.inspect())
        .await
        .unwrap();
        if records.iter().flatten().any(|m| m.contains(leaked)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let event: Option<String> = sqlx::query_scalar(
        "SELECT data::text FROM one_outbox WHERE event_type = 'build.failed' AND data->>'id' = $1",
    )
    .bind(id)
    .fetch_optional(app.inspect())
    .await
    .unwrap();
    let outcome: Option<String> =
        sqlx::query_scalar("SELECT outcome::text FROM one_program WHERE id = $1")
            .bind(program)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let messages: Vec<Option<String>> =
        sqlx::query_scalar("SELECT message FROM one_program_event WHERE program_id = $1")
            .bind(program)
            .fetch_all(app.inspect())
            .await
            .unwrap();
    Sinks {
        log_tail: done["log_tail"]
            .as_str()
            .unwrap_or_default()
            .contains(leaked)
            || tail.unwrap_or_default().contains(leaked),
        records: records.iter().flatten().any(|m| m.contains(leaked)),
        event: event.unwrap_or_default().contains(leaked),
        outcome: outcome.unwrap_or_default().contains(leaked),
        program_events: messages.iter().flatten().any(|m| m.contains(leaked)),
    }
}

/// The clone credential the fake builder's build `id` holds: its job's, the first it was started
/// with (a start run again under the same key gets the build it took).
fn clone_credential_of(id: &str) -> String {
    let job = shared().job(id).unwrap();
    let Checkout::Git {
        auth: GitAuth::Header { value, .. },
        ..
    } = &job.checkout
    else {
        panic!("the fake host leases a header credential");
    };
    value.expose().to_owned()
}

/// The lines kept of build `id`.
async fn kept_lines(app: &App, id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT line FROM p_builds.log_lines WHERE build_id = $1 ORDER BY seq")
        .bind(id)
        .fetch_all(app.inspect())
        .await
        .unwrap()
}

/// A build's start that runs again keeps the redactor of the job it composed first. Each start
/// composes the job anew (another push grant, another clone lease), but the builder answers a start
/// under the same key with the build it took, which runs the first job: the redactor held must
/// still hide that job's values. Otherwise the second job's redactor would replace the first's, so
/// the first job's credential would be kept as it was printed. The fake builder takes the build and
/// loses its answer, so the step runs again in this process. Control: the start ran again, and the
/// lines are kept redacted, not hidden.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_run_again_keeps_the_first_jobs_redactor() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let leaky = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "lost",
        json!({ "build_args": {
            "EVER_FAKE_LEAK": "1", "EVER_FAKE_FAIL": "1", "EVER_FAKE_START_LOST": "1"
        } }),
    )
    .await;
    let (id, program) = started(&mut alice, json!({ "resource": leaky })).await;
    let done = drive_until(&app, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "failed", "{done}");
    let leaked = clone_credential_of(&id);
    let lines = kept_lines(&app, &id).await;
    let error = done["error"].as_str().unwrap_or_default();
    assert_eq!(
        (
            lines.iter().any(|l| l.contains(&leaked)),
            error.contains(&leaked),
            sinks_holding(&app, &done, &program, &leaked).await
        ),
        (false, false, Sinks::default()),
        "(the lines holding the first job's clone credential, the error holding it, the other \
         places holding it): {lines:?} {error}"
    );
    let again: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_program_event WHERE program_id = $1 AND kind = 'retry'",
    )
    .bind(&program)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(again > 0, "control: the start ran again");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("[redacted:CLONE_CREDENTIAL]"))
            && error.contains("[redacted:CLONE_CREDENTIAL]"),
        "control: kept redacted, not hidden: {lines:?} {error}"
    );
}

/// A server that holds the redactor of the build's first job never redacts with it alone once
/// another server has started a job composed anew. The fake builder answers the first start `busy`
/// without taking the build: the first app composed job 1 and holds its redactor; the second app
/// runs the start again, composes job 2 and starts it, and the builder runs job 2; the first app
/// then polls the build to its end. Each start is counted in the database, and a process redacts
/// only when it holds the job of every start counted. Otherwise the first app would redact with job
/// 1's redactor alone, so job 2's credential would be kept as printed. Controls: the first start
/// took nothing, and the second took the build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_retried_on_another_server_hides_the_first_servers_polls() {
    let Some(first) = app().await else { return };
    let Some(second) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&first, &tag()).await;
    let leaky = resource(
        &first,
        &mut alice,
        &slug,
        &con,
        "busy",
        json!({ "build_args": {
            "EVER_FAKE_LEAK": "1", "EVER_FAKE_FAIL": "1", "EVER_FAKE_START_BUSY": "1"
        } }),
    )
    .await;
    let (id, program) = started(&mut alice, json!({ "resource": leaky })).await;
    let attempts = |app: &App| {
        let (pool, program) = (app.inspect().clone(), program.clone());
        async move {
            sqlx::query_scalar::<_, i32>("SELECT attempts FROM one_program WHERE id = $1")
                .bind(program)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    // The first app composes job 1 and sends its start, which the builder refuses.
    for _ in 0..super::looks(250) {
        first.drive_program(&program).await;
        if attempts(&first).await > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        attempts(&first).await > 0 && shared().job(&id).is_none(),
        "control: the first start was sent and took nothing"
    );
    // The second app runs the start again with job 2, which the builder takes.
    for _ in 0..super::looks(250) {
        second.drive_program(&program).await;
        if shared().job(&id).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        shared().job(&id).is_some(),
        "control: the second start took the build"
    );
    let leaked = clone_credential_of(&id);
    let done = drive_until(&first, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "failed", "{done}");
    let lines = kept_lines(&first, &id).await;
    let error = done["error"].as_str().unwrap_or_default();
    assert_eq!(
        (
            lines.iter().any(|l| l.contains(&leaked)),
            error.contains(&leaked),
            sinks_holding(&first, &done, &program, &leaked).await,
            lines.iter().any(|l| l.contains("hidden")),
            error.contains("hidden")
        ),
        (false, false, Sinks::default(), true, true),
        "(the lines holding job 2's clone credential, the error holding it, the other places \
         holding it, a line saying lines were hidden, the error saying so): {lines:?} {error}"
    );
}

/// A start counted first at a try that follows tries this version did not count holds nothing,
/// since a version before starts were counted may have sent a start and never counted it (the
/// deploy that ships the count). The first app's start takes the build and loses its answer; its
/// counts of starts and tries are then cleared, as such a version left them; the second app runs
/// the start again (its second try, its count of tries and of starts the first) and polls the
/// build. Otherwise the second app would hold its own job's redactor alone while the builder ran
/// the first job, so that job's credential would be kept as printed. Control: the first start took
/// the build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_after_a_start_sent_uncounted_hides_the_builds_lines() {
    let Some(first) = app().await else { return };
    let Some(second) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&first, &tag()).await;
    let leaky = resource(
        &first,
        &mut alice,
        &slug,
        &con,
        "uncounted",
        json!({ "build_args": {
            "EVER_FAKE_LEAK": "1", "EVER_FAKE_FAIL": "1", "EVER_FAKE_START_LOST": "1"
        } }),
    )
    .await;
    let (id, program) = started(&mut alice, json!({ "resource": leaky })).await;
    let attempts = |app: &App| {
        let (pool, program) = (app.inspect().clone(), program.clone());
        async move {
            sqlx::query_scalar::<_, i32>("SELECT attempts FROM one_program WHERE id = $1")
                .bind(program)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    for _ in 0..super::looks(250) {
        first.drive_program(&program).await;
        if shared().job(&id).is_some() && attempts(&first).await > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        shared().job(&id).is_some() && attempts(&first).await > 0,
        "control: the first start took the build and lost its answer"
    );
    // As a version that counted neither starts nor tries left the build.
    sqlx::query("UPDATE p_builds.builds SET start_sends = 0, build_tries = 0 WHERE id = $1")
        .bind(&id)
        .execute(first.inspect())
        .await
        .unwrap();
    let leaked = clone_credential_of(&id);
    let mut alice = Client {
        router: second.assembled.router.clone(),
        ..alice
    };
    let done = drive_until(&second, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "failed", "{done}");
    let lines = kept_lines(&second, &id).await;
    let error = done["error"].as_str().unwrap_or_default();
    assert_eq!(
        (
            lines.iter().any(|l| l.contains(&leaked)),
            error.contains(&leaked),
            sinks_holding(&second, &done, &program, &leaked).await,
            lines.iter().any(|l| l.contains("hidden")),
            error.contains("hidden")
        ),
        (false, false, Sinks::default(), true, true),
        "(the lines holding the first job's clone credential, the error holding it, the other \
         places holding it, a line saying lines were hidden, the error saying so): {lines:?} {error}"
    );
}

/// A start counted at a try that follows a try this version did not count holds nothing, whatever
/// its own number. In a rolling deploy, a server of the version before may try the start after a
/// server of this one counted it, and the builder may run that try's job. The app's first start is
/// counted, takes the build and loses its answer; its count of tries is then cleared, as a try
/// where nothing counts tries leaves it behind the attempts; the app runs the start again (its
/// second start, counted at a try its count of tries is behind) and polls the build. If only a
/// start counted first held nothing, the app would hold starts 1 and 2 and redact the build as
/// though no other job could have run. Control: the first start took the build, and the second was
/// counted second.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_start_after_a_try_uncounted_hides_the_builds_lines() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let leaky = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "behind",
        json!({ "build_args": {
            "EVER_FAKE_LEAK": "1", "EVER_FAKE_FAIL": "1", "EVER_FAKE_START_LOST": "1"
        } }),
    )
    .await;
    let (id, program) = started(&mut alice, json!({ "resource": leaky })).await;
    let attempts = || {
        let (pool, program) = (app.inspect().clone(), program.clone());
        async move {
            sqlx::query_scalar::<_, i32>("SELECT attempts FROM one_program WHERE id = $1")
                .bind(program)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    for _ in 0..super::looks(250) {
        app.drive_program(&program).await;
        if shared().job(&id).is_some() && attempts().await > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        shared().job(&id).is_some() && attempts().await > 0,
        "control: the first start took the build and lost its answer"
    );
    // As a try made where nothing counts tries leaves the count: behind the step's attempts.
    sqlx::query("UPDATE p_builds.builds SET build_tries = 0 WHERE id = $1")
        .bind(&id)
        .execute(app.inspect())
        .await
        .unwrap();
    let leaked = clone_credential_of(&id);
    let done = drive_until(&app, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "failed", "{done}");
    let starts: i32 = sqlx::query_scalar("SELECT start_sends FROM p_builds.builds WHERE id = $1")
        .bind(&id)
        .fetch_one(app.inspect())
        .await
        .unwrap();
    let lines = kept_lines(&app, &id).await;
    let error = done["error"].as_str().unwrap_or_default();
    assert_eq!(
        (
            starts,
            lines.iter().any(|l| l.contains(&leaked)),
            error.contains(&leaked),
            sinks_holding(&app, &done, &program, &leaked).await,
            lines.iter().any(|l| l.contains("hidden")),
            error.contains("hidden")
        ),
        (2, false, false, Sinks::default(), true, true),
        "(the starts counted, the lines holding the first job's clone credential, the error \
         holding it, the other places holding it, a line saying lines were hidden, the error \
         saying so): {lines:?} {error}"
    );
}

/// A try of a build's start that failed before it counted a start (the registry did not answer for
/// the push grant while the job was composed) does not hide the build when the step runs again in
/// the same process. Each try is counted before the job is composed (`build_tries`), and only a
/// start counted first at a try that follows tries this version did not count holds nothing (a
/// version before may have sent a start and never counted it). Otherwise the retry would count its
/// first start at the step's second attempt and hold nothing, so every line and the failure's
/// message would be hidden, saying the server restarted or another server started the build.
/// Control: the first try failed composing the job, for the registry, and the step ran again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_that_failed_composing_the_job_keeps_the_builds_lines_redacted() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let leaky = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "flaky",
        json!({ "build_args": { "EVER_FAKE_LEAK": "1", "EVER_FAKE_FAIL": "1" } }),
    )
    .await;
    // The registry does not answer the first push grant for the resource's repository.
    ever_one_plugin_registry_fake::shared()
        .registry("registry.builds.test")
        .refuse_grants(
            &ever_one_image_registry_api::repository_for(Some("acme"), ws, "flaky"),
            1,
        );
    let (id, program) = started(&mut alice, json!({ "resource": leaky })).await;
    let done = drive_until(&app, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "failed", "{done}");
    let retried: Vec<(i32, Option<String>)> = sqlx::query_as(
        "SELECT attempt, message FROM one_program_event
          WHERE program_id = $1 AND kind = 'retry' AND label = 'build' ORDER BY id",
    )
    .bind(&program)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert!(
        retried
            .first()
            .is_some_and(|(attempt, message)| *attempt == 1
                && message
                    .as_deref()
                    .is_some_and(|m| m.contains("registry is unavailable"))),
        "control: the first try failed composing the job, for the registry: {retried:?}"
    );
    let leaked = clone_credential_of(&id);
    let lines = kept_lines(&app, &id).await;
    let error = done["error"].as_str().unwrap_or_default();
    assert_eq!(
        (
            lines.iter().any(|l| l.contains(&leaked)),
            error.contains(&leaked),
            sinks_holding(&app, &done, &program, &leaked).await,
            lines.iter().any(|l| l.contains("hidden")),
            error.contains("hidden"),
            lines
                .iter()
                .any(|l| l.contains("[redacted:CLONE_CREDENTIAL]")),
            error.contains("[redacted:CLONE_CREDENTIAL]"),
        ),
        (false, false, Sinks::default(), false, false, true, true),
        "(the lines holding the clone credential, the error holding it, the other places holding \
         it, a line saying lines were hidden, the error saying so, a line redacting it, the error \
         redacting it): {lines:?} {error}"
    );
}

/// On another process, a start that runs again where no redactor of the build is held (the process
/// that sent the first job restarted, or another server runs the step) holds none, so the build's
/// lines and message are hidden. Its own job's redactor would not hide the values of the job the
/// builder runs. A start sent is marked first, in its own transaction, so a process that died after
/// the start and before its step committed counts too. Otherwise the second job's redactor would be
/// held, and the first job's credential would be kept as it was printed. Control: the first app's
/// start was sent and lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_run_again_elsewhere_hides_the_builds_lines() {
    let Some(first) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&first, &tag()).await;
    let leaky = resource(
        &first,
        &mut alice,
        &slug,
        &con,
        "lost",
        json!({ "build_args": {
            "EVER_FAKE_LEAK": "1", "EVER_FAKE_FAIL": "1", "EVER_FAKE_START_LOST": "1"
        } }),
    )
    .await;
    let (id, program) = started(&mut alice, json!({ "resource": leaky })).await;
    let attempts = |app: &App| {
        let (pool, program) = (app.inspect().clone(), program.clone());
        async move {
            sqlx::query_scalar::<_, i32>("SELECT attempts FROM one_program WHERE id = $1")
                .bind(program)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    // The first app sends the start, whose answer is lost: the step is to run again.
    for _ in 0..super::looks(250) {
        first.drive_program(&program).await;
        if shared().job(&id).is_some() && attempts(&first).await > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        shared().job(&id).is_some() && attempts(&first).await > 0,
        "control: the first app's start was sent and lost"
    );
    let leaked = clone_credential_of(&id);
    drop(first);
    let Some(second) = app().await else { return };
    let mut alice = Client {
        router: second.assembled.router.clone(),
        ..alice
    };
    let done = drive_until(&second, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "failed", "{done}");
    let lines = kept_lines(&second, &id).await;
    let error = done["error"].as_str().unwrap_or_default();
    assert_eq!(
        (
            lines.iter().any(|l| l.contains(&leaked)),
            error.contains(&leaked),
            sinks_holding(&second, &done, &program, &leaked).await,
            lines.iter().any(|l| l.contains("hidden")),
            error.contains("hidden")
        ),
        (false, false, Sinks::default(), true, true),
        "(the lines holding the first job's clone credential, the error holding it, the other \
         places holding it, a line saying lines were hidden, the error saying so): {lines:?} \
         {error}"
    );
}

/// The message of a build's failure, which the builder writes, goes through the build's redactor as
/// its lines do (not kept as the builder wrote it, on the build, in its `build.failed` event and
/// its program's outcome). A leaking build that fails quotes its clone credential in the message.
/// Control: the rest of the message is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_builds_failure_message_is_kept_redacted() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let leaky = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "leaky",
        json!({ "build_args": { "EVER_FAKE_LEAK": "1", "EVER_FAKE_FAIL": "1" } }),
    )
    .await;
    let done = run_to_end(&app, &mut alice, json!({ "resource": leaky })).await;
    assert_eq!(done["status"], "failed");
    let id = done["id"].as_str().unwrap().to_owned();
    let job = shared().job(&id).unwrap();
    let Checkout::Git {
        auth: GitAuth::Header { value, .. },
        ..
    } = &job.checkout
    else {
        panic!("the fake host leases a header credential");
    };
    let leaked = value.expose().to_owned();
    let error = done["error"].as_str().unwrap_or_default();
    let event: Option<String> = sqlx::query_scalar(
        "SELECT data::text FROM one_outbox WHERE event_type = 'build.failed' AND data->>'id' = $1",
    )
    .bind(&id)
    .fetch_optional(app.inspect())
    .await
    .unwrap();
    let event = event.unwrap_or_default();
    assert_eq!(
        (
            error.contains(&leaked),
            event.contains(&leaked),
            error.contains("[redacted:CLONE_CREDENTIAL]")
        ),
        (false, false, true),
        "(the error holding the clone credential, the event holding it, the error hiding it)"
    );
    assert!(
        error.starts_with("build-failed: the build step failed (scripted)"),
        "control: the rest of the message is kept"
    );
}

/// A-H11-21: a build's log is kept redacted and truncated (head, marker, tail), in the logs
/// plugin too; a failed build's row holds its last 200 lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_builds_log_is_kept_redacted_and_truncated() {
    let Some(app) = app().await else { return };
    let (mut alice, _ws, slug, con) = setup(&app, &tag()).await;
    let noisy = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "noisy",
        json!({ "build_args": {
            "EVER_FAKE_LOG_LINES": "60000", "EVER_FAKE_LOG_PAGE": "6000", "EVER_FAKE_LEAK": "1"
        } }),
    )
    .await;
    // Ten pages of 6,000 lines, as a builder streams them. What keeping a page costs is counted in
    // the plugin (`keeping_a_page_reads_none_of_the_lines_kept_before`): a limit on this build's
    // time measured how busy the machine was.
    let done = run_to_end(&app, &mut alice, json!({ "resource": noisy })).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let id = done["id"].as_str().unwrap().to_owned();
    let job = shared().job(&id).unwrap();
    let Checkout::Git {
        auth: GitAuth::Header { value, .. },
        ..
    } = &job.checkout
    else {
        panic!("the fake host leases a header credential");
    };
    let leaked = value.expose().to_owned();
    let grant = job.outputs[0].grant.secret.expose().to_owned();

    let parts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT part, count(*) FROM p_builds.log_lines WHERE build_id = $1 GROUP BY part ORDER BY part",
    )
    .bind(&id)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        parts,
        [
            ("head".to_owned(), 5_000),
            ("marker".to_owned(), 1),
            ("tail".to_owned(), 45_000)
        ]
    );
    let (_, page) = alice
        .call(Method::GET, &format!("/v1/builds/{id}/logs?limit=3"), None)
        .await;
    assert_eq!(page["lines"][0]["seq"], 1, "{page}");
    assert!(page["total"].as_i64().unwrap() > 60_000, "{page}");
    assert!(page["dropped"].as_i64().unwrap() > 0, "{page}");
    // Nothing anywhere holds the secret values; the redacted lines are there.
    let kept: Vec<String> =
        sqlx::query_scalar("SELECT line FROM p_builds.log_lines WHERE build_id = $1")
            .bind(&id)
            .fetch_all(app.inspect())
            .await
            .unwrap();
    assert!(
        kept.iter()
            .all(|l| !l.contains(&leaked) && !l.contains(&grant))
    );
    assert!(
        kept.iter().any(|l| l.contains("[redacted:")),
        "the leaking lines are kept, redacted"
    );
    let tail: Option<String> =
        sqlx::query_scalar("SELECT log_tail FROM p_builds.builds WHERE id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(!tail.unwrap_or_default().contains(&leaked));
    // The kept lines reach the logs plugin off the build's steps, in their own transactions.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(FORWARD_BOUND_SECS);
    let records: Vec<Option<String>> = loop {
        let records: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT message FROM p_logs.records WHERE attributes->>'build_id' = $1",
        )
        .bind(&id)
        .fetch_all(app.inspect())
        .await
        .unwrap();
        if records.len() >= 50_001 || std::time::Instant::now() > deadline {
            break records;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    };
    assert_eq!(
        records.len(),
        50_001,
        "head, marker and tail reached the logs plugin"
    );
    assert!(records.iter().flatten().all(|m| !m.contains(&leaked)));

    // A failed build keeps its last 200 lines on the row.
    let failing = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "failing",
        json!({ "build_args": { "EVER_FAKE_LOG_LINES": "500", "EVER_FAKE_FAIL": "1" } }),
    )
    .await;
    let failed = run_to_end(&app, &mut alice, json!({ "resource": failing })).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["log_tail"].as_str().unwrap().lines().count(), 200);
}
