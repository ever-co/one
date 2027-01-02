//! Variables and the configuration resolver end to end (spec 030 / H09) on the assembled app and
//! real Postgres.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use ever_one_secrets_api::config::{ConfigResolver, Phase, ReleaseContext, ResolveRequest};
use serde_json::{Value, json};

use super::{App, Client, app, join, switch_to, unique};

/// Rows anywhere a secret could leak to, holding `$1` (A-H09-3).
const PLANTED: &str =
    "SELECT (SELECT count(*) FROM p_resources.releases r WHERE strpos((r.*)::text, $1) > 0)
          + (SELECT count(*) FROM p_resources.resources r WHERE strpos((r.*)::text, $1) > 0)
          + (SELECT count(*) FROM p_resources.archive r WHERE strpos((r.*)::text, $1) > 0)
          + (SELECT count(*) FROM p_secrets.variables r WHERE strpos((r.*)::text, $1) > 0)
          + (SELECT count(*) FROM p_secrets.resource_settings r WHERE strpos((r.*)::text, $1) > 0)
          + (SELECT count(*) FROM p_secrets.drift r WHERE strpos((r.*)::text, $1) > 0)
          + (SELECT count(*) FROM p_deployments.deployments r WHERE strpos((r.*)::text, $1) > 0)
          + (SELECT count(*) FROM one_outbox o WHERE strpos(o.data::text, $1) > 0)
          + (SELECT count(*) FROM one_audit a WHERE strpos(a.data::text, $1) > 0)";

/// Outbox and audit rows that hold `$1`.
const IN_EVENTS: &str =
    "SELECT (SELECT count(*) FROM one_outbox o WHERE strpos(o.data::text, $1) > 0)
          + (SELECT count(*) FROM one_audit a WHERE strpos(a.data::text, $1) > 0)";

fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned()
}

/// A team owner, their team's id, and an app project's slug and id.
async fn setup(app: &App, tag: &str) -> (Client, String, String, String) {
    let mut alice = app.sign_in(&unique("vars")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Vars {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (slug, id) = project(&mut alice, &format!("shop-{tag}")).await;
    (alice, team["id"].as_str().unwrap().to_owned(), slug, id)
}

async fn project(alice: &mut Client, name: &str) -> (String, String) {
    let (status, p) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{p}");
    (
        p["slug"].as_str().unwrap().to_owned(),
        p["id"].as_str().unwrap().to_owned(),
    )
}

/// An `app` resource with one process listening on `port`; its id.
async fn resource(alice: &mut Client, slug: &str, env: &str, name: &str, port: u16) -> String {
    let digest = format!("sha256:{}", "a".repeat(64));
    let (status, r) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": slug, "environment": env, "kind": "app", "name": name,
                         "spec": { "image": format!("ghcr.io/acme/{name}@{digest}"),
                                   "processes": [{ "name": name, "ports": [{ "name": "http", "port": port }] }] } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{r}");
    r["id"].as_str().unwrap().to_owned()
}

async fn set(alice: &mut Client, body: Value) -> (StatusCode, Value) {
    alice
        .call(Method::POST, "/v1/secrets/variables", Some(body))
        .await
}

async fn set_ok(alice: &mut Client, body: Value) -> Value {
    let (status, out) = set(alice, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body} → {out}");
    out
}

async fn config(alice: &mut Client, resource: &str, phase: &str) -> (StatusCode, Value) {
    alice
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{resource}/config?phase={phase}"),
            None,
        )
        .await
}

/// The resolved `name → value` of a resource (secrets as `<set>`).
async fn env_of(
    alice: &mut Client,
    resource: &str,
    phase: &str,
) -> std::collections::BTreeMap<String, String> {
    let (status, body) = config(alice, resource, phase).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["name"].as_str().unwrap().to_owned(),
                v["value"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn slot(app: &App) -> ConfigResolver {
    app.assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ConfigResolver>()
        .unwrap()
}

/// Decision 6, A-H09-17: names, kinds, limits, 409 on a kind change, flags; secret values never
/// come back; every write is audited and published without its value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn variables_follow_names_kinds_limits_and_flags() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;

    let plain = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "MODE", "value": format!("prod-{tag}") }),
    )
    .await;
    assert_eq!(plain["created"], true, "{plain}");
    assert_eq!(plain["variable"]["kind"], "plain");
    assert_eq!(plain["variable"]["value"], format!("prod-{tag}"));
    assert!(ever_one_resources_api::ids::is_id(
        plain["variable"]["id"].as_str().unwrap(),
        "var"
    ));
    let again = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "MODE", "value": format!("prod-{tag}-2") }),
    )
    .await;
    assert_eq!(again["created"], false);
    assert_eq!(again["variable"]["version"], 2);

    let planted = format!("planted-token-{tag}-0123456789");
    let secret = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "API_TOKEN", "kind": "secret", "value": planted }),
    )
    .await;
    assert_eq!(secret["variable"]["secret"], true);
    assert!(secret["variable"].get("value").is_none(), "{secret}");
    let id = secret["variable"]["id"].as_str().unwrap().to_owned();
    let (status, got) = alice
        .call(Method::GET, &format!("/v1/secrets/variables/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(got.get("value").is_none(), "R80: {got}");
    // A short secret is accepted with a warning: logs cannot hide it.
    let short = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "PIN", "kind": "secret", "value": "1234" }),
    )
    .await;
    assert!(
        short["warnings"][0].as_str().unwrap().contains("8 bytes"),
        "{short}"
    );

    // A kind change needs `replace` (409), names follow decision 6, values are at most 64 KiB.
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": "API_TOKEN", "kind": "plain", "value": "now plain" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    for (name, value) in [
        ("EVER_ONE_X", "x".to_owned()),
        ("ONE_SEAL_KEYS", "x".to_owned()),
        ("1BAD", "x".to_owned()),
        ("BAD-NAME", "x".to_owned()),
        ("BIG", "x".repeat(64 * 1024 + 1)),
    ] {
        let (status, body) = set(
            &mut alice,
            json!({ "resource": web, "name": name, "value": value }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
    }
    let lower = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "node_env", "value": "production" }),
    )
    .await;
    assert_eq!(
        lower["created"], true,
        "lower-case names are allowed for hosting"
    );
    // The `github` backend (write-only) can never hold a hosting variable.
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": "GH", "kind": "secret", "value": "x".repeat(20), "backend": "github" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // 500 per scope: the 501st is refused (a known-good control: the 500th went in).
    let (status, env) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let staging_like = env[2]["id"].as_str().unwrap().to_owned(); // development
    sqlx::query(
        "INSERT INTO p_secrets.variables (id, workspace_id, scope, project_id, environment_id, name, kind)
         SELECT 'var_' || lpad(i::text, 26, '0') || $4, $1, 'environment', $2, $3, 'BULK_' || i, 'plain'
           FROM generate_series(1, 499) i",
    )
    .bind(&team)
    .bind(
        sqlx::query_scalar::<_, String>("SELECT project_id FROM p_resources.environments WHERE id = $1")
            .bind(&staging_like)
            .fetch_one(pool)
            .await
            .unwrap(),
    )
    .bind(&staging_like)
    .bind(&tag)
    .execute(pool)
    .await
    .unwrap();
    set_ok(
        &mut alice,
        json!({ "environment": staging_like, "name": "LAST", "value": "500th" }),
    )
    .await;
    let (status, body) = set(
        &mut alice,
        json!({ "environment": staging_like, "name": "OVER", "value": "501st" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("too-many-variables"), "{body}");

    // A-H09-17: required, literal, phases, multi-line.
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "ADMIN_EMAIL", "required": true }),
    )
    .await;
    let (status, body) = config(&mut alice, &web, "runtime").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains("ADMIN_EMAIL"),
        "the refusal names it: {body}"
    );
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "ADMIN_EMAIL", "value": "ops@example.com" }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "LIT", "value": "${{ db.url }}", "literal": true }),
    )
    .await;
    set_ok(&mut alice, json!({ "resource": web, "name": "NEXT_PUBLIC_API_URL", "value": "https://api.example.com", "phase": "build" })).await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "BOTH", "value": "both", "phase": "both" }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "PEM", "value": "line 1\nline 2\n", "multiline": true }),
    )
    .await;
    let runtime = env_of(&mut alice, &web, "runtime").await;
    assert_eq!(
        runtime["ADMIN_EMAIL"], "ops@example.com",
        "set → accepted (control)"
    );
    assert_eq!(runtime["LIT"], "${{ db.url }}", "literal keeps the text");
    assert_eq!(
        runtime["PEM"], "line 1\nline 2\n",
        "multi-line survives byte-equal"
    );
    assert_eq!(runtime["API_TOKEN"], "<set>");
    assert_eq!(runtime["BOTH"], "both");
    assert!(
        !runtime.contains_key("NEXT_PUBLIC_API_URL"),
        "a build value is absent at runtime"
    );
    let build = env_of(&mut alice, &web, "build").await;
    assert_eq!(build["NEXT_PUBLIC_API_URL"], "https://api.example.com");
    assert_eq!(build["BOTH"], "both");
    assert!(
        !build.contains_key("MODE"),
        "a runtime value is absent from the build"
    );

    // Unset; every change was published and audited by name, never by value.
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/secrets/variables/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/secrets/variables/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE event_type = 'variables.changed' AND data->'ids' ? $1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(events, 2, "set and unset");
    let found: i64 = sqlx::query_scalar(IN_EVENTS)
        .bind(&planted)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(found, 0, "no event or audit row holds the secret");
    let control: i64 = sqlx::query_scalar(IN_EVENTS)
        .bind("API_TOKEN")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(control > 0, "known-good control: names are there");

    // Another team sees none of it.
    let mut mallory = app.sign_in(&unique("vars-m")).await;
    let _ = mallory
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Mallory {tag}") })),
        )
        .await;
    let (status, _) = config(&mut mallory, &web, "runtime").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A-H09-2 and A-H09-16: precedence, shared values only when referenced or inherited, and a
/// preview never reads a value scoped to production.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn precedence_inheritance_and_environment_isolation() {
    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, _, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let pv = resource(&mut alice, &slug, "preview", "web", 8080).await;
    let (_, envs) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    let production = envs[0]["id"].as_str().unwrap().to_owned();

    set_ok(
        &mut alice,
        json!({ "project": slug, "name": "SHARED", "value": "shared" }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "project": slug, "name": "INHERITED", "value": "inherited", "inherit": true }),
    )
    .await;
    let env = env_of(&mut alice, &web, "runtime").await;
    assert!(
        !env.contains_key("SHARED"),
        "a shared value is absent unless referenced"
    );
    assert_eq!(
        env["INHERITED"], "inherited",
        "known-good control: inherit brings it"
    );

    // One name at every layer: the highest wins, and removing it reveals the next.
    let mut ids = Vec::new();
    for (place, value) in [
        (json!({ "workspace": true, "inherit": true }), "workspace"),
        (
            json!({ "workspace": true, "environment_name": "production", "inherit": true }),
            "workspace-production",
        ),
        (json!({ "project": slug, "inherit": true }), "project"),
        (
            json!({ "project": slug, "environment_name": "production", "inherit": true }),
            "project-production",
        ),
        (json!({ "environment": production }), "environment"),
        (json!({ "resource": web }), "resource"),
    ] {
        let mut body = place;
        body["name"] = json!("LAYERED");
        body["value"] = json!(value);
        ids.push(
            set_ok(&mut alice, body).await["variable"]["id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    for want in [
        "resource",
        "environment",
        "project-production",
        "project",
        "workspace-production",
        "workspace",
    ] {
        assert_eq!(env_of(&mut alice, &web, "runtime").await["LAYERED"], want);
        let id = ids.pop().unwrap();
        let (status, _) = alice
            .call(Method::DELETE, &format!("/v1/secrets/variables/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    assert!(
        !env_of(&mut alice, &web, "runtime")
            .await
            .contains_key("LAYERED")
    );

    // A-H09-16: a production-scoped secret, referenced and inherited.
    set_ok(
        &mut alice,
        json!({ "project": slug, "environment_name": "production", "name": "STRIPE_KEY",
                               "kind": "secret", "value": format!("sk_live_{tag}_0123456789") }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "project": slug, "environment_name": "production", "name": "PROD_ONLY",
                               "value": "prod", "inherit": true }),
    )
    .await;
    for r in [&web, &pv] {
        set_ok(
            &mut alice,
            json!({ "resource": r, "name": "STRIPE", "value": "${{ project.STRIPE_KEY }}" }),
        )
        .await;
    }
    let prod = env_of(&mut alice, &web, "runtime").await;
    assert_eq!(
        prod["STRIPE"], "<set>",
        "the production reference resolves (control)"
    );
    assert_eq!(prod["PROD_ONLY"], "prod");
    let (status, body) = config(&mut alice, &pv, "runtime").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let text = body.to_string();
    assert!(
        text.contains("STRIPE_KEY") && text.contains("production"),
        "names it: {body}"
    );
    // Without the reference, the preview resolves, and the production-only inherited value is
    // not there.
    let (_, list) = alice
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{pv}/variables"),
            None,
        )
        .await;
    let stripe = list
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "STRIPE")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/secrets/variables/{stripe}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let preview = env_of(&mut alice, &pv, "runtime").await;
    assert!(!preview.contains_key("PROD_ONLY"), "{preview:?}");
    assert_eq!(preview["INHERITED"], "inherited");
}

/// A-H09-4 (secrecy, cycles, unknown names), A-H09-5 (across projects), outputs, Zero secrets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn references_resolve_propagate_secrecy_and_cross_projects_by_the_rules() {
    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let _api = resource(&mut alice, &slug, "production", "api", 9090).await;

    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "API", "value": "${{ api.internal_url }}" }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "PASS", "kind": "secret", "value": "s3cret-pass-word" }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "USER", "value": "app" }),
    )
    .await;
    set_ok(&mut alice, json!({ "resource": web, "name": "URL_PLAIN", "value": "pg://${{ self.USER }}@${{ api.internal_host }}" })).await;
    set_ok(&mut alice, json!({ "resource": web, "name": "URL_SECRET", "value": "pg://${{ self.USER }}:${{ self.PASS }}@db" })).await;
    let env = env_of(&mut alice, &web, "runtime").await;
    assert_eq!(env["API"], "http://api.production.internal:9090");
    assert_eq!(
        env["URL_PLAIN"], "pg://app@api.production.internal",
        "plain + plain is plain"
    );
    assert_eq!(
        env["URL_SECRET"], "<set>",
        "any secret part makes the value secret"
    );

    // The container sees the value: the pinned pieces materialize to it.
    let config = slot(&app)
        .resolve(&ResolveRequest::runtime(team.parse().unwrap(), web.clone()))
        .await
        .unwrap();
    let pieces = &config.get("URL_SECRET").unwrap().secret;
    let value = slot(&app)
        .materialize(team.parse().unwrap(), pieces)
        .await
        .unwrap();
    assert_eq!(value.expose(), "pg://app:s3cret-pass-word@db");
    // Another workspace's address is refused.
    assert!(
        slot(&app)
            .materialize(ever_one_core::WorkspaceId::new(), pieces)
            .await
            .is_err()
    );

    // Cycles and unknown names fail the resolution, naming them.
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "A", "value": "${{ self.B }}" }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "B", "value": "x${{ self.A }}" }),
    )
    .await;
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("cycle"), "{body}");
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "B", "value": "${{ nope.url }}" }),
    )
    .await;
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("nope"), "{body}");
    for name in ["A", "B"] {
        let (_, list) = alice
            .call(
                Method::GET,
                &format!("/v1/secrets/resources/{web}/variables"),
                None,
            )
            .await;
        let id = list
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        alice
            .call(Method::DELETE, &format!("/v1/secrets/variables/{id}"), None)
            .await;
    }

    // A-H09-5: another project's output, same environment name; secret outputs refused.
    let (pay, _) = project(&mut alice, &format!("pay-{tag}")).await;
    resource(&mut alice, &pay, "production", "api", 7000).await;
    resource(&mut alice, &pay, "development", "api", 7001).await;
    let (status, db) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": pay, "environment": "production", "kind": "database", "name": "db", "spec": { "engine": "postgres" } })),
        )
        .await;
    assert!(status.is_success(), "{db}");
    let dev_web = resource(&mut alice, &slug, "development", "web", 8080).await;
    for r in [&web, &dev_web] {
        set_ok(&mut alice, json!({ "resource": r, "name": "PAY_API", "value": format!("${{{{ project:{pay}/api.internal_url }}}}") })).await;
    }
    assert_eq!(
        env_of(&mut alice, &web, "runtime").await["PAY_API"],
        "http://api.production.internal:7000"
    );
    assert_eq!(
        env_of(&mut alice, &dev_web, "runtime").await["PAY_API"],
        "http://api.development.internal:7001",
        "the environment of the same name"
    );
    set_ok(&mut alice, json!({ "resource": web, "name": "PAY_DB", "value": format!("${{{{ project:{pay}/db.url }}}}") })).await;
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("secret output"), "{body}");
    let (_, list) = alice
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{web}/variables"),
            None,
        )
        .await;
    let id = list
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "PAY_DB")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    alice
        .call(Method::DELETE, &format!("/v1/secrets/variables/{id}"), None)
        .await;

    // A reader without `resources:read` is told what anyone is told about a missing project.
    let (status, _) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team}/roles/vars"),
            Some(json!({ "label": "Vars", "permissions": ["teams:read", "secrets:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let mut bob = join(&app, &mut alice, &unique("vars-bob"), "vars").await;
    switch_to(&mut bob, team.parse().unwrap()).await;
    let (status, body) = config_of(&mut bob, &web).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains(&format!("no project `{pay}`")),
        "{body}"
    );
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the owner resolves it (control): {body}"
    );

    // Decision 2: a Zero-style project secret, referenced by a hosting variable.
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(
                json!({ "project": slug, "environment": "production", "name": "LEGACY_TOKEN",
                         "value": "legacy-value-0123" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "LEGACY", "value": "${{ project.LEGACY_TOKEN }}" }),
    )
    .await;
    let config = slot(&app)
        .resolve(&ResolveRequest::runtime(team.parse().unwrap(), web.clone()))
        .await
        .unwrap();
    let legacy = config.get("LEGACY").unwrap();
    assert!(legacy.is_secret());
    let value = slot(&app)
        .materialize(team.parse().unwrap(), &legacy.secret)
        .await
        .unwrap();
    assert_eq!(value.expose(), "legacy-value-0123");
}

async fn config_of(client: &mut Client, resource: &str) -> (StatusCode, Value) {
    config(client, resource, "runtime").await
}

/// A set without `value` keeps the value; a required variable never expands to empty through a
/// reference (decisions 7, 9); expansion is bounded while it grows and a secret counts 1 KiB, not
/// 64 (decision 6); a settings change is audited and published (decision 21); naming a backend
/// other than the selection needs `secrets:manage`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario per finding, on one resource"
)]
async fn sets_keep_values_expansion_is_bounded_and_settings_are_audited() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;

    // A set without `value` changes flags only: plain, reference and secret keep theirs.
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "NODE_ENV", "value": "production" }),
    )
    .await;
    let kept = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "NODE_ENV", "description": "the mode" }),
    )
    .await;
    assert_eq!(kept["variable"]["value"], "production", "{kept}");
    assert_eq!(kept["variable"]["description"], "the mode");
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "SELF_URL", "value": "http://${{ self.NODE_ENV }}.internal" }),
    )
    .await;
    let kept = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "SELF_URL", "position": 3 }),
    )
    .await;
    assert_eq!(kept["variable"]["kind"], "reference", "{kept}");
    assert_eq!(
        kept["variable"]["value"],
        "http://${{ self.NODE_ENV }}.internal"
    );
    let secret = format!("kept-secret-{tag}-0123456789");
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "TOKEN", "kind": "secret", "value": secret }),
    )
    .await;
    let kept = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "TOKEN", "description": "rotated yearly" }),
    )
    .await;
    assert_eq!(kept["variable"]["kind"], "secret", "{kept}");
    assert_eq!(kept["variable"]["backend"], "ever", "{kept}");
    let config = slot(&app)
        .resolve(&ResolveRequest::runtime(workspace, web.clone()))
        .await
        .unwrap();
    let value = slot(&app)
        .materialize(workspace, &config.get("TOKEN").unwrap().secret)
        .await
        .unwrap();
    assert_eq!(value.expose(), secret, "the secret's value is still there");
    // Changing the kind is not a flag: it needs the value.
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": "NODE_ENV", "kind": "secret", "replace": true }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let env = env_of(&mut alice, &web, "runtime").await;
    assert_eq!(env["NODE_ENV"], "production");
    assert_eq!(env["SELF_URL"], "http://production.internal");

    // A required variable without a value refuses the release wherever it is read.
    set_ok(
        &mut alice,
        json!({ "project": slug, "name": "DB_PASSWORD", "kind": "secret", "required": true }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "DATABASE_URL",
                "value": "postgres://app:${{ project.DB_PASSWORD }}@db/app" }),
    )
    .await;
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string()
            .contains("`DB_PASSWORD` is required and has no value"),
        "{body}"
    );
    set_ok(
        &mut alice,
        json!({ "project": slug, "name": "DB_PASSWORD", "kind": "secret",
                "value": format!("pw-{tag}-0123456789") }),
    )
    .await;
    let env = env_of(&mut alice, &web, "runtime").await;
    assert_eq!(
        env["DATABASE_URL"], "<set>",
        "set → accepted, and secret (control)"
    );

    // Expansion is bounded as it grows: a few kilobytes of references to a large value, twice
    // over, are refused at once instead of being built (terabytes).
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "BLOB", "value": "x".repeat(60 * 1024) }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "TWICE", "value": "${{ self.BLOB }}${{ self.BLOB }}" }),
    )
    .await;
    let env = env_of(&mut alice, &web, "runtime").await;
    assert_eq!(env["TWICE"].len(), 120 * 1024, "within the limit (control)");
    let many = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "MANY", "value": "${{ self.BLOB }}".repeat(4000) }),
    )
    .await;
    let more = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "MORE", "value": "${{ self.MANY }}".repeat(4000) }),
    )
    .await;
    let started = std::time::Instant::now();
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string()
            .contains("configuration-too-large: `MANY` expands"),
        "{body}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "refused without building it"
    );
    for v in [&many, &more] {
        let id = v["variable"]["id"].as_str().unwrap();
        let (status, _) = alice
            .call(Method::DELETE, &format!("/v1/secrets/variables/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    // A process may hold many secrets: each counts 1 KiB toward the 1 MiB, its real size being
    // unknown here (at 64 KiB each the 17th was refused).
    for i in 0..20 {
        set_ok(
            &mut alice,
            json!({ "resource": web, "name": format!("SECRET_{i}"), "kind": "secret",
                    "value": format!("value-{i}-{tag}-0123456789") }),
        )
        .await;
    }
    let env = env_of(&mut alice, &web, "runtime").await;
    assert_eq!(env["SECRET_19"], "<set>");

    // A settings change is audited and published once; a read is neither.
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/secrets/resources/{web}/settings"),
            Some(json!({ "predefined": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/secrets/resources/{web}/settings"),
            Some(json!({ "config_change": "redeploy" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["predefined"], false,
        "a partial change keeps the rest: {body}"
    );
    let (status, _) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::OK);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'variable.settings_changed' AND target = $1",
    )
    .bind(&web)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 2, "two changes, no read");
    let published: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE event_type = 'variables.changed'
          AND data->>'resource_id' = $1 AND data->>'change' = 'settings'",
    )
    .bind(&web)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(published, 2);

    // Naming a backend other than the selection is `secrets:manage`'s: a writer is refused, the
    // owner gets past the permission (the backend is not configured here: 400, the control), and
    // the writer may name the selected one.
    let (status, _) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team}/roles/writer"),
            Some(json!({ "label": "Writer",
                         "permissions": ["teams:read", "secrets:read", "secrets:write"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let mut bob = join(&app, &mut alice, &unique("vars-writer"), "writer").await;
    switch_to(&mut bob, workspace).await;
    let elsewhere = json!({ "resource": web, "name": "ELSEWHERE", "kind": "secret",
                            "value": "x".repeat(20), "backend": "openbao" });
    let (status, body) = set(&mut bob, elsewhere.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = set(&mut alice, elsewhere).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = set(
        &mut bob,
        json!({ "resource": web, "name": "HERE", "kind": "secret", "value": "x".repeat(20),
                "backend": "ever" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A-H09-15: predefined values reach the process with the release's values; a person's `PORT`
/// wins; `predefined: false` removes them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn predefined_values_follow_the_resource_and_the_release() {
    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let env = env_of(&mut alice, &web, "runtime").await;
    assert_eq!(env["EVER_ONE_PROJECT"], slug);
    assert_eq!(env["EVER_ONE_ENVIRONMENT"], "production");
    assert_eq!(env["EVER_ONE_RESOURCE"], "web");
    assert_eq!(env["EVER_ONE_INTERNAL_HOST"], "web.production.internal");
    assert_eq!(env["PORT"], "8080", "the first HTTP port");
    let build = env_of(&mut alice, &web, "build").await;
    assert!(
        !build.contains_key("EVER_ONE_PROJECT") && !build.contains_key("PORT"),
        "{build:?}"
    );

    let config = slot(&app)
        .resolve(&ResolveRequest {
            workspace: team.parse().unwrap(),
            resource_id: web.clone(),
            phase: Phase::Runtime,
            process: Some("web".into()),
            principal: None,
            release: ReleaseContext {
                release_id: Some("rel_x".into()),
                git_sha: Some("abc123".into()),
                ..ReleaseContext::default()
            },
        })
        .await
        .unwrap();
    let value = |n: &str| config.get(n).and_then(|v| v.value.clone());
    assert_eq!(value("EVER_ONE_RELEASE").as_deref(), Some("rel_x"));
    assert_eq!(value("EVER_ONE_GIT_SHA").as_deref(), Some("abc123"));
    assert_eq!(value("EVER_ONE_PROCESS").as_deref(), Some("web"));
    let hash = config.config_hash.clone();
    assert_eq!(
        slot(&app)
            .resolve(&ResolveRequest::runtime(team.parse().unwrap(), web.clone()))
            .await
            .unwrap()
            .config_hash,
        hash,
        "predefined values are not configuration: the hash stays"
    );

    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "PORT", "value": "9000" }),
    )
    .await;
    assert_eq!(
        env_of(&mut alice, &web, "runtime").await["PORT"],
        "9000",
        "a user-set PORT wins"
    );
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/secrets/resources/{web}/settings"),
            Some(json!({ "predefined": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let env = env_of(&mut alice, &web, "runtime").await;
    assert!(env.keys().all(|k| !k.starts_with("EVER_ONE_")), "{env:?}");
    assert_eq!(env["PORT"], "9000", "the person's own PORT stays");
}

/// A-H09-3: a release made from the spec holds names, plain values and pinned references; no row
/// anywhere holds a secret value (a plain value planted the same way is found: the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releases_pin_references_and_never_hold_secret_values() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let secret = format!("planted-secret-{tag}-abcdefgh");
    let plain = format!("planted-plain-{tag}");
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "API_TOKEN", "kind": "secret", "value": secret }),
    )
    .await;
    set_ok(&mut alice, json!({ "project": slug, "name": "SENTRY_DSN", "kind": "secret", "value": format!("{secret}-dsn") })).await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "DSN", "value": "${{ project.SENTRY_DSN }}" }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "AUTH", "value": "Bearer ${{ self.API_TOKEN }}" }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "MODE", "value": plain }),
    )
    .await;

    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();
    let made = releases
        .create_from_spec(ever_one_resources_api::slots::SpecRelease {
            resource_id: web.clone(),
            reason: Some("deploy".into()),
            ..ever_one_resources_api::slots::SpecRelease::default()
        })
        .await
        .unwrap();
    let (workload, config_hash): (Value, String) =
        sqlx::query_as("SELECT workload, config_hash FROM p_resources.releases WHERE id = $1")
            .bind(&made.id)
            .fetch_one(pool)
            .await
            .unwrap();
    let env = workload["processes"][0]["env"].as_array().unwrap().clone();
    let by = |n: &str| env.iter().find(|v| v["name"] == n).cloned().unwrap();
    assert_eq!(by("MODE")["value"], plain);
    assert_eq!(
        by("EVER_ONE_RELEASE")["value"],
        made.id,
        "the release's own id"
    );
    assert_eq!(by("EVER_ONE_PROCESS")["value"], "web");
    let auth = by("AUTH");
    assert!(auth.get("value").is_none(), "{auth}");
    assert_eq!(auth["secret_ref"]["pinned"][0]["text"], "Bearer ");
    assert_eq!(auth["secret_ref"]["pinned"][1]["secret"]["backend"], "ever");
    let resolved = slot(&app)
        .resolve(&ResolveRequest::runtime(team.parse().unwrap(), web.clone()))
        .await
        .unwrap();
    assert_eq!(config_hash, resolved.config_hash);

    // The agent's view: the pinned pieces give the value just in time.
    let pieces: Vec<ever_one_deploy_api::workload::SecretPiece> =
        serde_json::from_value(auth["secret_ref"]["pinned"].clone()).unwrap();
    let value = slot(&app)
        .materialize(team.parse().unwrap(), &pieces)
        .await
        .unwrap();
    assert_eq!(value.expose(), format!("Bearer {secret}"));

    // A-H09-3: the planted secret is nowhere; the planted plain value is (known-good control).
    for planted in [&secret, &format!("{secret}-dsn")] {
        let found: i64 = sqlx::query_scalar(PLANTED)
            .bind(planted)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(found, 0, "`{planted}` leaked");
    }
    let control: i64 = sqlx::query_scalar(PLANTED)
        .bind(&plain)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(control > 0, "the scan finds what is there");
}

/// The value a resource's variable is delivered with (what the agent's lease reads).
async fn delivered(
    app: &App,
    workspace: ever_one_core::WorkspaceId,
    resource: &str,
    name: &str,
) -> String {
    let config = slot(app)
        .resolve(&ResolveRequest::runtime(workspace, resource.to_owned()))
        .await
        .unwrap();
    let var = config
        .get(name)
        .unwrap_or_else(|| panic!("`{name}` is not in the configuration"));
    assert!(var.is_secret(), "`{name}` is delivered as a secret");
    slot(app)
        .materialize(workspace, &var.secret)
        .await
        .unwrap()
        .expose()
        .to_owned()
}

async fn rotate(client: &mut Client, id: &str, confirm: &str) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/secrets/variables/{id}:rotate"),
            Some(json!({ "confirm": confirm })),
        )
        .await
}

/// A-H09-7: a generated value is made once, survives 100 releases unchanged, and changes only
/// through `rotate` with the variable's name typed; it is never returned or stored outside its
/// backend; key pairs and htpasswd lines bring their sibling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one scenario per generator rule")]
async fn generated_values_are_made_once_and_change_only_by_rotation() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;

    let made = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "ADMIN_PASSWORD",
                "generator": { "type": "password", "length": 40 } }),
    )
    .await;
    assert_eq!(made["created"], true, "{made}");
    assert_eq!(made["variable"]["kind"], "generated");
    assert_eq!(made["variable"]["secret"], true);
    assert!(made["variable"].get("value").is_none(), "R80: {made}");
    assert_eq!(made["variable"]["generator"]["type"], "password");
    let id = made["variable"]["id"].as_str().unwrap().to_owned();
    let first = delivered(&app, workspace, &web, "ADMIN_PASSWORD").await;
    assert_eq!(first.len(), 40);
    assert!(first.bytes().all(|b| b.is_ascii_alphanumeric()), "{first}");

    // A hundred releases later it is the same value, pinned at the same address.
    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();
    let mut addresses = std::collections::BTreeSet::new();
    for _ in 0..100 {
        let release = releases
            .create_from_spec(ever_one_resources_api::slots::SpecRelease {
                resource_id: web.clone(),
                reason: Some("deploy".into()),
                ..ever_one_resources_api::slots::SpecRelease::default()
            })
            .await
            .unwrap();
        let workload: Value =
            sqlx::query_scalar("SELECT workload FROM p_resources.releases WHERE id = $1")
                .bind(&release.id)
                .fetch_one(pool)
                .await
                .unwrap();
        let var = workload["processes"][0]["env"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "ADMIN_PASSWORD")
            .cloned()
            .unwrap();
        assert!(var.get("value").is_none(), "{var}");
        addresses.insert(var["secret_ref"]["pinned"].to_string());
    }
    assert_eq!(addresses.len(), 1, "{addresses:?}");
    assert_eq!(
        delivered(&app, workspace, &web, "ADMIN_PASSWORD").await,
        first
    );

    // Nothing regenerates it implicitly: a flags-only set and the same generator keep it, another
    // generator is refused, and so is a value.
    let kept = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "ADMIN_PASSWORD", "description": "the admin's" }),
    )
    .await;
    assert_eq!(kept["variable"]["kind"], "generated", "{kept}");
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "ADMIN_PASSWORD",
                "generator": { "type": "password", "length": 40, "charset": "alnum" } }),
    )
    .await;
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": "ADMIN_PASSWORD", "generator": { "type": "hex" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("generated-exists"), "{body}");
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": "OTHER", "kind": "generated", "value": "mine",
                "generator": { "type": "hex" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": "OTHER", "kind": "generated" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no generator: {body}");
    assert_eq!(
        delivered(&app, workspace, &web, "ADMIN_PASSWORD").await,
        first
    );

    // Rotation needs the name typed; then the value is new.
    for wrong in ["", "admin_password", "ADMIN_PASSWORD_2", "yes"] {
        let (status, body) = rotate(&mut alice, &id, wrong).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "`{wrong}`: {body}");
    }
    assert_eq!(
        delivered(&app, workspace, &web, "ADMIN_PASSWORD").await,
        first,
        "a refused rotation changes nothing (control)"
    );
    let (status, rotated) = rotate(&mut alice, &id, "ADMIN_PASSWORD").await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert!(rotated["variable"].get("value").is_none(), "R80: {rotated}");
    let second = delivered(&app, workspace, &web, "ADMIN_PASSWORD").await;
    assert_ne!(second, first);
    assert_eq!(second.len(), 40);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'variable.rotated' AND target = $1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
    let published: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE event_type = 'variables.changed'
          AND data->'ids' ? $1 AND data->>'change' = 'rotated'",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(published, 1);
    // Only generated values rotate.
    let plain = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "MODE", "value": format!("mode-{tag}") }),
    )
    .await;
    let (status, body) = rotate(
        &mut alice,
        plain["variable"]["id"].as_str().unwrap(),
        "MODE",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A key pair: the private key is the variable, the public key a plain sibling.
    let pair = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "SIGNING_KEY",
                "generator": { "type": "keypair", "algorithm": "ed25519" } }),
    )
    .await;
    assert_eq!(pair["also"][0]["name"], "SIGNING_KEY_PUBLIC", "{pair}");
    assert_eq!(pair["also"][0]["kind"], "plain");
    let public_id = pair["also"][0]["id"].as_str().unwrap().to_owned();
    let (_, public) = alice
        .call(
            Method::GET,
            &format!("/v1/secrets/variables/{public_id}"),
            None,
        )
        .await;
    let public_before = public["value"].as_str().unwrap().to_owned();
    assert_eq!(public_before.len(), 64, "a 32-byte key as hex: {public}");
    let private = delivered(&app, workspace, &web, "SIGNING_KEY").await;
    assert!(private.starts_with("-----BEGIN PRIVATE KEY-----"), "PEM");
    // Changing a sibling's flags leaves it the pair's own: a rotation still remakes it.
    let described = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "SIGNING_KEY_PUBLIC", "description": "for verifiers" }),
    )
    .await;
    assert_eq!(described["variable"]["value"], public_before, "{described}");
    let (status, _) = rotate(
        &mut alice,
        pair["variable"]["id"].as_str().unwrap(),
        "SIGNING_KEY",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, public) = alice
        .call(
            Method::GET,
            &format!("/v1/secrets/variables/{public_id}"),
            None,
        )
        .await;
    assert_ne!(public["value"], public_before, "the pair rotates together");
    assert_ne!(
        delivered(&app, workspace, &web, "SIGNING_KEY").await,
        private
    );

    // An htpasswd line and its password; a token signed with another generated secret.
    let basic = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "BASIC_AUTH",
                "generator": { "type": "htpasswd", "user": "admin" } }),
    )
    .await;
    assert_eq!(basic["also"][0]["name"], "BASIC_AUTH_PASSWORD", "{basic}");
    assert_eq!(basic["also"][0]["secret"], true);
    assert!(basic["also"][0].get("value").is_none(), "{basic}");
    let line = delivered(&app, workspace, &web, "BASIC_AUTH").await;
    assert!(line.starts_with("admin:$2"), "a bcrypt line");
    let password = delivered(&app, workspace, &web, "BASIC_AUTH_PASSWORD").await;
    assert_eq!(password.len(), 24);
    assert!(!line.contains(&password));
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "JWT_SECRET", "generator": { "type": "hex", "bytes": 32 } }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "ANON_KEY",
                "generator": { "type": "jwt", "secret": "JWT_SECRET", "claims": { "role": "anon" } } }),
    )
    .await;
    let token = delivered(&app, workspace, &web, "ANON_KEY").await;
    assert_eq!(token.split('.').count(), 3, "{token}");
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": "ORPHAN_KEY",
                "generator": { "type": "jwt", "secret": "NO_SUCH_SECRET" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A sibling's name must be free and valid, or nothing is made at all.
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "TAKEN_PUBLIC", "value": "mine" }),
    )
    .await;
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": "TAKEN", "generator": { "type": "keypair" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let long = "K".repeat(125);
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": long, "generator": { "type": "keypair" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (_, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{web}/variables"),
            None,
        )
        .await;
    let names: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(
        !names.contains(&"TAKEN") && !names.contains(&long.as_str()),
        "{names:?}"
    );
    assert!(names.contains(&"TAKEN_PUBLIC"), "the control: {names:?}");

    // A-H09-3: no generated value is in any row outside its backend, a release made now
    // included; a plain value is (control).
    releases
        .create_from_spec(ever_one_resources_api::slots::SpecRelease {
            resource_id: web.clone(),
            reason: Some("deploy".into()),
            ..ever_one_resources_api::slots::SpecRelease::default()
        })
        .await
        .unwrap();
    for value in [&first, &second, &password, &token] {
        let found: i64 = sqlx::query_scalar(PLANTED)
            .bind(value)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(found, 0, "a generated value leaked");
    }
    let control: i64 = sqlx::query_scalar(PLANTED)
        .bind(format!("mode-{tag}"))
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(control > 0, "the scan finds what is there");
}

/// Decision 17: a file variable is mounted, not injected; a plain file may render references and is
/// then as secret as what it reads; a secret file's content never leaves its backend; mounts are
/// validated; a release carries the files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one scenario per file rule")]
async fn files_are_mounted_rendered_and_never_leak_secret_content() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;

    // A plain file, at its path with the default mode.
    let conf = format!("server {{ listen 8080; }} # {tag}\n");
    let file = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "NGINX_CONF", "value": conf,
                "file": { "mount_path": "/etc/nginx/conf.d/app.conf" } }),
    )
    .await;
    assert_eq!(file["variable"]["kind"], "file", "{file}");
    assert_eq!(file["variable"]["file"]["mode"], 0o444);
    let file_id = file["variable"]["id"].as_str().unwrap().to_owned();
    // A listing shows the mount, one variable its content.
    let (_, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{web}/variables"),
            None,
        )
        .await;
    assert!(listed[0].get("value").is_none(), "{listed}");
    let (_, one) = alice
        .call(
            Method::GET,
            &format!("/v1/secrets/variables/{file_id}"),
            None,
        )
        .await;
    assert_eq!(one["value"], conf);

    // A secret file, a rendered file that stays plain, and one that reads a secret.
    let credentials = format!("{{\"key\":\"planted-file-secret-{tag}-0123456789\"}}");
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "CREDENTIALS", "value": credentials,
                "file": { "mount_path": "/run/secrets/credentials.json", "mode": "0400",
                          "secret": true, "uid": 1000 } }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "REGION", "value": "eu-central" }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "DB_PASSWORD", "kind": "secret",
                "value": format!("planted-db-password-{tag}") }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "APP_INI", "value": "region = ${{ self.REGION }}\n",
                "file": { "mount_path": "/etc/app/app.ini", "render": true } }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "DB_INI",
                "value": "password = ${{ self.DB_PASSWORD }}\n",
                "file": { "mount_path": "/etc/app/db.ini", "render": true } }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "TEMPLATE", "value": "keep ${{ self.REGION }} as text\n",
                "file": { "mount_path": "/etc/app/template.txt" } }),
    )
    .await;

    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let env: Vec<&str> = body["env"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(
        !env.contains(&"NGINX_CONF"),
        "a file is not injected: {env:?}"
    );
    assert!(env.contains(&"REGION"), "the control: {env:?}");
    let files = body["files"].as_array().unwrap().clone();
    let by = |name: &str| files.iter().find(|f| f["name"] == name).cloned().unwrap();
    assert_eq!(by("NGINX_CONF")["mount_path"], "/etc/nginx/conf.d/app.conf");
    assert_eq!(by("NGINX_CONF")["bytes"], conf.len());
    assert_eq!(by("CREDENTIALS")["secret"], true);
    assert_eq!(by("CREDENTIALS")["mode"], 0o400);
    assert!(by("CREDENTIALS").get("bytes").is_none());
    assert_eq!(by("APP_INI")["secret"], false);
    assert_eq!(
        by("DB_INI")["secret"],
        true,
        "secrecy propagates into a rendered file"
    );
    assert!(!body.to_string().contains(&credentials), "{body}");

    let resolved = slot(&app)
        .resolve(&ResolveRequest::runtime(workspace, web.clone()))
        .await
        .unwrap();
    let file_of = |name: &str| resolved.files.iter().find(|f| f.name == name).unwrap();
    assert_eq!(
        file_of("APP_INI").content.as_deref(),
        Some("region = eu-central\n")
    );
    assert_eq!(
        file_of("TEMPLATE").content.as_deref(),
        Some("keep ${{ self.REGION }} as text\n"),
        "not rendered unless asked"
    );
    let secret_content = slot(&app)
        .materialize(workspace, &file_of("CREDENTIALS").secret)
        .await
        .unwrap();
    assert_eq!(secret_content.expose(), credentials);
    let rendered = slot(&app)
        .materialize(workspace, &file_of("DB_INI").secret)
        .await
        .unwrap();
    assert_eq!(
        rendered.expose(),
        format!("password = planted-db-password-{tag}\n")
    );

    // A file changes the configuration's hash; a release carries the files, secret ones by
    // reference only.
    let before = resolved.config_hash.clone();
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "NGINX_CONF", "value": format!("{conf}# changed\n") }),
    )
    .await;
    let after = slot(&app)
        .resolve(&ResolveRequest::runtime(workspace, web.clone()))
        .await
        .unwrap();
    assert_ne!(after.config_hash, before);
    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();
    let release = releases
        .create_from_spec(ever_one_resources_api::slots::SpecRelease {
            resource_id: web.clone(),
            reason: Some("deploy".into()),
            ..ever_one_resources_api::slots::SpecRelease::default()
        })
        .await
        .unwrap();
    let workload: Value =
        sqlx::query_scalar("SELECT workload FROM p_resources.releases WHERE id = $1")
            .bind(&release.id)
            .fetch_one(pool)
            .await
            .unwrap();
    let mounted = workload["processes"][0]["files"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(mounted.len(), 5, "{mounted:?}");
    let at = |path: &str| {
        mounted
            .iter()
            .find(|f| f["mount_path"] == path)
            .cloned()
            .unwrap()
    };
    assert_eq!(
        at("/etc/nginx/conf.d/app.conf")["content"],
        format!("{conf}# changed\n")
    );
    let creds = at("/run/secrets/credentials.json");
    assert!(creds.get("content").is_none(), "{creds}");
    assert_eq!(
        creds["secret_ref"]["pinned"][0]["secret"]["backend"],
        "ever"
    );
    assert_eq!(creds["uid"], 1000);
    assert!(at("/etc/app/db.ini").get("content").is_none());
    for planted in [&credentials, &format!("planted-db-password-{tag}")] {
        let found: i64 = sqlx::query_scalar(PLANTED)
            .bind(planted)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(found, 0, "`{planted}` leaked");
    }
    let control: i64 = sqlx::query_scalar(PLANTED)
        .bind(&tag)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(control > 0, "the scan finds the plain file (control)");

    // Decision 17's validation, and the limits.
    for (name, file, value) in [
        ("BAD_REL", json!({ "mount_path": "etc/x" }), "x".to_owned()),
        (
            "BAD_PROC",
            json!({ "mount_path": "/proc/self/x" }),
            "x".to_owned(),
        ),
        (
            "BAD_DOTS",
            json!({ "mount_path": "/etc/../x" }),
            "x".to_owned(),
        ),
        (
            "BAD_MODE",
            json!({ "mount_path": "/etc/x", "mode": "9999" }),
            "x".to_owned(),
        ),
        (
            "BAD_BOTH",
            json!({ "mount_path": "/etc/x", "secret": true, "render": true }),
            "x".to_owned(),
        ),
        (
            "BAD_SYNTAX",
            json!({ "mount_path": "/etc/x", "render": true }),
            "${{ nope".to_owned(),
        ),
        (
            "TOO_BIG_SECRET",
            json!({ "mount_path": "/run/x", "secret": true }),
            "x".repeat(64 * 1024 + 1),
        ),
        (
            "TOO_BIG",
            json!({ "mount_path": "/etc/big" }),
            "x".repeat(1024 * 1024 + 1),
        ),
    ] {
        let (status, body) = set(
            &mut alice,
            json!({ "resource": web, "name": name, "value": value, "file": file }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
    }
    let big = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "BIG_OK", "value": "x".repeat(1024 * 1024),
                "file": { "mount_path": "/etc/big" } }),
    )
    .await;
    assert_eq!(big["created"], true, "1 MiB is allowed (control)");
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": "NO_CONTENT", "file": { "mount_path": "/etc/none" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // The mount moves without sending the content again; plain ↔ secret needs it.
    let moved = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "TEMPLATE",
                "file": { "mount_path": "/etc/app/template.tpl", "mode": "0640" } }),
    )
    .await;
    assert_eq!(
        moved["variable"]["file"]["mount_path"],
        "/etc/app/template.tpl"
    );
    let (status, body) = set(
        &mut alice,
        json!({ "resource": web, "name": "TEMPLATE",
                "file": { "mount_path": "/etc/app/template.tpl", "secret": true } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // Two files at one path refuse the configuration, naming both.
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "CLASH", "value": "x",
                "file": { "mount_path": "/etc/app/app.ini" } }),
    )
    .await;
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string()
            .contains("both mounted at `/etc/app/app.ini`"),
        "{body}"
    );
    // A file cannot be read as a value.
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "CLASH", "value": "x",
                "file": { "mount_path": "/etc/app/clash" } }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "READS_FILE", "value": "${{ self.NGINX_CONF }}" }),
    )
    .await;
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("is a file"), "{body}");
}

/// A release of `resource` made from its spec and made current; its id.
async fn deploy(app: &App, resource: &str) -> String {
    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();
    let release = releases
        .create_from_spec(ever_one_resources_api::slots::SpecRelease {
            resource_id: resource.to_owned(),
            reason: Some("deploy".into()),
            ..ever_one_resources_api::slots::SpecRelease::default()
        })
        .await
        .unwrap();
    releases.set_current(&release.id).await.unwrap();
    release.id
}

/// The pinned pieces a release holds for one variable of its first process.
async fn pinned(
    pool: &sqlx::PgPool,
    release: &str,
    name: &str,
) -> Vec<ever_one_deploy_api::workload::SecretPiece> {
    let workload: Value =
        sqlx::query_scalar("SELECT workload FROM p_resources.releases WHERE id = $1")
            .bind(release)
            .fetch_one(pool)
            .await
            .unwrap();
    let var = workload["processes"][0]["env"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("`{name}` is not in the release"));
    serde_json::from_value(var["secret_ref"]["pinned"].clone()).unwrap()
}

/// A-H09-13: every write of a secret is a version; a release pins the version its row had, a
/// rollback reads that version back, and past retention (the newest 10, 30 days) the current value
/// stands in and the caller is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one scenario per retention rule")]
async fn secret_versions_are_pinned_restored_and_fall_back_past_retention() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let value = |n: usize| format!("value-{n}-{tag}-0123456789");

    let first = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "API_KEY", "kind": "secret", "value": value(1) }),
    )
    .await;
    let id = first["variable"]["id"].as_str().unwrap().to_owned();
    assert_eq!(first["variable"]["value_version"], "1", "{first}");
    let release_1 = deploy(&app, &web).await;
    let pinned_1 = pinned(pool, &release_1, "API_KEY").await;
    assert!(
        serde_json::to_string(&pinned_1)
            .unwrap()
            .contains("\"version\":\"1\""),
        "{pinned_1:?}"
    );

    // A second write: the release still reads what it pinned, a resolution reads the new value.
    let second = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "API_KEY", "kind": "secret", "value": value(2) }),
    )
    .await;
    assert_eq!(second["variable"]["value_version"], "2", "{second}");
    let restored = slot(&app)
        .materialize_reporting(workspace, &pinned_1)
        .await
        .unwrap();
    assert_eq!(restored.value.expose(), value(1), "a rollback restores it");
    assert!(restored.expired.is_empty(), "within retention (control)");
    assert_eq!(delivered(&app, workspace, &web, "API_KEY").await, value(2));
    // A flags-only set keeps the version; the release made now pins version 2.
    let kept = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "API_KEY", "description": "the key" }),
    )
    .await;
    assert_eq!(kept["variable"]["value_version"], "2", "{kept}");
    let release_2 = deploy(&app, &web).await;
    let pinned_2 = pinned(pool, &release_2, "API_KEY").await;

    // The newest 10 versions are kept: after 13 writes and a prune, versions 1 to 3 are gone.
    for n in 3..=13 {
        set_ok(
            &mut alice,
            json!({ "resource": web, "name": "API_KEY", "kind": "secret", "value": value(n) }),
        )
        .await;
    }
    let release_13 = deploy(&app, &web).await;
    let pinned_13 = pinned(pool, &release_13, "API_KEY").await;
    let kept_versions = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM p_secrets_ever.secret_versions WHERE scope = $1",
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(kept_versions().await, 13, "nothing pruned yet (control)");
    super::run_job(&app, "secrets-ever.versions_prune").await;
    assert_eq!(kept_versions().await, 10);
    let fallen = slot(&app)
        .materialize_reporting(workspace, &pinned_1)
        .await
        .unwrap();
    assert_eq!(
        fallen.value.expose(),
        value(13),
        "past retention: the current value"
    );
    assert_eq!(fallen.expired.len(), 1, "and the caller is told");
    assert_eq!(fallen.expired[0].version.as_deref(), Some("1"));
    assert_eq!(
        slot(&app)
            .materialize(workspace, &pinned_1)
            .await
            .unwrap()
            .expose(),
        value(13)
    );
    let recent = slot(&app)
        .materialize_reporting(workspace, &pinned_13)
        .await
        .unwrap();
    assert!(recent.expired.is_empty(), "the current version is kept");
    // Version 2 fell out with the oldest three.
    let two = slot(&app)
        .materialize_reporting(workspace, &pinned_2)
        .await
        .unwrap();
    assert_eq!(two.expired.len(), 1);

    // Thirty days, counted from when a version was replaced: versions written long ago go,
    // except the one that was current until the last write (it was replaced just now) and the
    // current one, which never goes.
    sqlx::query(
        "UPDATE p_secrets_ever.secret_versions SET created_at = now() - interval '31 days'
          WHERE scope = $1 AND version < 13",
    )
    .bind(&id)
    .execute(pool)
    .await
    .unwrap();
    super::run_job(&app, "secrets-ever.versions_prune").await;
    assert_eq!(
        kept_versions().await,
        2,
        "the version replaced just now keeps its 30 days"
    );
    sqlx::query(
        "UPDATE p_secrets_ever.secret_versions SET created_at = now() - interval '31 days'
          WHERE scope = $1",
    )
    .bind(&id)
    .execute(pool)
    .await
    .unwrap();
    super::run_job(&app, "secrets-ever.versions_prune").await;
    assert_eq!(kept_versions().await, 1, "only the current version remains");
    let current = slot(&app)
        .materialize_reporting(workspace, &pinned_13)
        .await
        .unwrap();
    assert_eq!(current.value.expose(), value(13));
    assert_eq!(
        current.expired,
        [] as [ever_one_deploy_api::workload::SecretAddress; 0]
    );

    // No version is stored in the clear (the rows are there: the control).
    let clear: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_secrets_ever.secret_versions
          WHERE strpos(sealed_value, $1) > 0 OR strpos(sealed_key, $1) > 0",
    )
    .bind(value(13))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(clear, 0);

    // Decision 12: an unset variable's value outlives it for 30 days (releases may pin it), then
    // goes from its backend, and its row with it.
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/secrets/variables/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let left = || async {
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM p_secrets.variables WHERE id = $1")
                .bind(&id)
                .fetch_one(pool)
                .await
                .unwrap();
        let values: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_secrets_ever.secret_values WHERE scope = $1",
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap();
        (rows, values)
    };
    super::run_job(&app, "secrets.variables_purge").await;
    assert_eq!(left().await, (1, 1), "kept while young (control)");
    assert_eq!(
        slot(&app)
            .materialize(workspace, &pinned_13)
            .await
            .unwrap()
            .expose(),
        value(13),
        "a release that pins it still reads it"
    );
    sqlx::query(
        "UPDATE p_secrets.variables SET deleted_at = now() - interval '31 days' WHERE id = $1",
    )
    .bind(&id)
    .execute(pool)
    .await
    .unwrap();
    super::run_job(&app, "secrets.variables_purge").await;
    assert_eq!(left().await, (0, 0));
}

async fn drifted(pool: &sqlx::PgPool, resource: &str) -> Option<Vec<String>> {
    sqlx::query_scalar("SELECT names FROM p_secrets.drift WHERE resource_id = $1")
        .bind(resource)
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// A-H09-10 (the detection half; acting on the policy is spec H10's): a change marks exactly the
/// resources whose configuration then differs from their release's, names what differs, says the
/// resource's policy once, and clears when a release catches up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "the three resources of scenario 2 and their control"
)]
async fn a_change_marks_exactly_the_resources_whose_configuration_differs() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, _team, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let worker = resource(&mut alice, &slug, "production", "worker", 8081).await;
    let cron = resource(&mut alice, &slug, "production", "cron", 8082).await;
    let other = resource(&mut alice, &slug, "production", "other", 8083).await;

    set_ok(
        &mut alice,
        json!({ "project": slug, "name": "SENTRY_DSN", "value": format!("https://one-{tag}@sentry.example") }),
    )
    .await;
    for r in [&web, &worker, &cron] {
        set_ok(
            &mut alice,
            json!({ "resource": r, "name": "SENTRY", "value": "${{ project.SENTRY_DSN }}" }),
        )
        .await;
    }
    set_ok(
        &mut alice,
        json!({ "resource": other, "name": "MODE", "value": "one" }),
    )
    .await;
    for r in [&web, &worker, &cron, &other] {
        deploy(&app, r).await;
    }
    app.drain_consumers().await;
    for r in [&web, &worker, &cron, &other] {
        assert_eq!(drifted(pool, r).await, None, "just released: no drift");
    }

    // The shared value changes: exactly the three that read it drift.
    set_ok(
        &mut alice,
        json!({ "project": slug, "name": "SENTRY_DSN", "value": format!("https://two-{tag}@sentry.example") }),
    )
    .await;
    app.drain_consumers().await;
    for r in [&web, &worker, &cron] {
        assert_eq!(drifted(pool, r).await, Some(vec!["SENTRY".to_owned()]));
    }
    assert_eq!(
        drifted(pool, &other).await,
        None,
        "it reads nothing that changed"
    );
    let published = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM one_outbox WHERE event_type = 'config.drifted'
              AND data->>'resource_id' = ANY($1)",
        )
        .bind(vec![
            web.clone(),
            worker.clone(),
            cron.clone(),
            other.clone(),
        ])
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(published().await, 3);
    // The resolved view carries the condition.
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["drift"]["type"], "ConfigChanged", "{body}");
    assert_eq!(body["drift"]["names"], json!(["SENTRY"]));
    let (_, body) = config_of(&mut alice, &other).await;
    assert!(body.get("drift").is_none(), "{body}");

    // The control resource drifts when its own value changes; the sweep finds nothing new and
    // says nothing twice.
    set_ok(
        &mut alice,
        json!({ "resource": other, "name": "MODE", "value": "two" }),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(drifted(pool, &other).await, Some(vec!["MODE".to_owned()]));
    assert_eq!(published().await, 4);
    super::run_job(&app, "secrets.drift_sweep").await;
    assert_eq!(published().await, 4, "the same drift is published once");

    // A changed policy is in the next event; a release that catches up clears the condition of
    // that resource only.
    let (status, _) = alice
        .call(
            Method::PUT,
            &format!("/v1/secrets/resources/{web}/settings"),
            Some(json!({ "config_change": "redeploy" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "EXTRA", "value": "x" }),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(
        drifted(pool, &web).await,
        Some(vec!["EXTRA".to_owned(), "SENTRY".to_owned()])
    );
    let policy: String = sqlx::query_scalar(
        "SELECT data->>'policy' FROM one_outbox WHERE event_type = 'config.drifted'
          AND data->>'resource_id' = $1 ORDER BY seq DESC LIMIT 1",
    )
    .bind(&web)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(policy, "redeploy");
    deploy(&app, &web).await;
    app.drain_consumers().await;
    assert_eq!(drifted(pool, &web).await, None, "the release caught up");
    assert!(
        drifted(pool, &worker).await.is_some(),
        "the others still wait"
    );

    // Putting the value back clears the drift without a release.
    set_ok(
        &mut alice,
        json!({ "resource": other, "name": "MODE", "value": "one" }),
    )
    .await;
    app.drain_consumers().await;
    assert_eq!(drifted(pool, &other).await, None);
}

/// A page of a workspace's values is read in two queries, not one each (a step's filter over a
/// thousand secrets had 25 s): the built-in backend's read of many answers, value by value, what
/// its read of one answers. The current value, a kept version, the current version pinned, a
/// value written before versions existed (no kept row), a version past retention or never made
/// here (the current value, told as expired), no value, and, through another plugin's copy, a
/// connected account's slot, refused in its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one read per case")]
async fn the_built_in_backend_reads_many_values_as_it_reads_one() {
    use ever_one_secrets_api::{
        SLOT_ENVIRONMENT, SecretTarget, SecretValue, SecretsBackends, SecretsError, VersionFound,
        VersionRead, resolve_one_version,
    };
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (_, team, _, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let ever = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("secrets"))
        .get::<SecretsBackends>()
        .unwrap()
        .get("ever")
        .unwrap();
    let target = |slot: &str| SecretTarget {
        workspace,
        project: None,
        actor: None,
        slot: Some(slot.to_owned()),
    };
    let value = |n: &str| format!("{n}-{tag}");
    let (a, b) = (
        format!("var_{}", ulid::Ulid::new()),
        format!("var_{}", ulid::Ulid::new()),
    );
    for n in ["a1", "a2", "a3"] {
        ever.set(
            &target(&a),
            SLOT_ENVIRONMENT,
            "KEY",
            &SecretValue::new(value(n)),
        )
        .await
        .unwrap();
    }
    ever.set(
        &target(&b),
        SLOT_ENVIRONMENT,
        "OLD",
        &SecretValue::new(value("b")),
    )
    .await
    .unwrap();
    // `b` as written before versions existed, and `a`'s first version past retention.
    for (scope, version) in [(&b, 1_i64), (&a, 1)] {
        let removed = sqlx::query(
            "DELETE FROM p_secrets_ever.secret_versions WHERE scope = $1 AND version = $2",
        )
        .bind(scope)
        .bind(version)
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(removed, 1, "{scope} version {version}");
    }
    let read = |slot: &str, name: &str, version: Option<&str>| VersionRead {
        target: target(slot),
        environment: SLOT_ENVIRONMENT.to_owned(),
        name: name.to_owned(),
        version: version.map(str::to_owned),
    };
    let reads = [
        read(&a, "KEY", None),
        read(&a, "KEY", Some("2")),
        read(&a, "KEY", Some("3")),
        read(&a, "KEY", Some("1")),
        read(&a, "KEY", Some("not-a-version")),
        read(&b, "OLD", Some("1")),
        read(&b, "OLD", Some("2")),
        read(&b, "OLD", None),
        read(&a, "NONE", None),
        read(&a, "NONE", Some("2")),
        read("acc_x", "TOKEN", None),
        read(&a, "KEY", Some("2")),
    ];
    let shown = |found: Result<VersionFound, SecretsError>| match found {
        Ok(VersionFound::Value(v)) => format!("value {}", v.expose()),
        Ok(VersionFound::Expired(v)) => format!("expired {}", v.expose()),
        Ok(VersionFound::Missing) => "missing".to_owned(),
        Err(e) if e.to_string().contains("not-the-owner") => "refused".to_owned(),
        Err(e) => format!("error {e}"),
    };
    let together: Vec<String> = ever
        .resolve_versions(&reads)
        .await
        .unwrap()
        .into_iter()
        .map(shown)
        .collect();
    let mut alone = Vec::new();
    for r in &reads {
        alone.push(shown(resolve_one_version(&*ever, r).await));
    }
    let expected: Vec<String> = [
        "value a3",
        "value a2",
        "value a3",
        "expired a3",
        "expired a3",
        "value b",
        "expired b",
        "value b",
        "missing",
        "missing",
        "refused",
        "value a2",
    ]
    .iter()
    .map(|s| match s.split_once(' ') {
        Some((kind, n)) => format!("{kind} {}", value(n)),
        None => (*s).to_owned(),
    })
    .collect();
    assert_eq!(alone, expected, "one at a time (the control)");
    assert_eq!(together, alone, "many at once answer the same");
}

/// The settings of a secrets backend in a stand-in OpenBao at `addr` whose token the variable
/// `token_env` holds.
#[cfg(feature = "plugin-secrets-openbao")]
fn hosted_in(addr: &str, token_env: &str) -> Value {
    json!({ "secrets-openbao": { "addr": addr, "token_env": token_env } })
}

/// Spec 082 / H61: a secret hosted in OpenBao on a KV version 2 mount is pinned as a `ever` one is
/// (A-H09-13, decision 20). Every write is a version, a release pins the version its row had, a
/// rollback reads that version back, and past what the mount keeps (its `max_versions`, three here)
/// the current value stands in and the caller is told. Its answer says nothing of a change not
/// hidden from runs going (its row pins a version), nor does a `ever` secret's.
#[cfg(feature = "plugin-secrets-openbao")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openbao_secret_versions_are_pinned_restored_and_fall_back_past_what_the_mount_keeps() {
    // The backend's token comes from a variable its settings name; CI sets this one.
    const TOKEN_ENV: &str = "ONE_E2E_HOSTING_URL_KEY";
    let Some(token) = std::env::var(TOKEN_ENV)
        .ok()
        .filter(|t| !t.trim().is_empty())
    else {
        assert!(std::env::var_os("CI").is_none(), "CI sets {TOKEN_ENV}");
        eprintln!("{TOKEN_ENV} not set; skipping");
        return;
    };
    let (bao, addr) =
        super::openbao_kv::KvStandIn::start(&token, super::openbao_kv::Engine::KvV2 { kept: 3 })
            .await;
    let Some(app) = super::app_with("http://localhost:8970", hosted_in(&addr, TOKEN_ENV)).await
    else {
        return;
    };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let value = |n: usize| format!("bao-value-{n}-{tag}-0123456789");
    let hosted = |n: usize| {
        json!({ "resource": web, "name": "API_KEY", "kind": "secret", "value": value(n),
                "backend": "openbao" })
    };

    let first = set_ok(&mut alice, hosted(1)).await;
    let release_1 = deploy(&app, &web).await;
    let pinned_1 = pinned(pool, &release_1, "API_KEY").await;
    // A second write: the release still reads what it pinned, a resolution reads the new value.
    let second = set_ok(&mut alice, hosted(2)).await;
    let restored = slot(&app)
        .materialize_reporting(workspace, &pinned_1)
        .await
        .unwrap();
    assert_eq!(restored.value.expose(), value(1), "a rollback restores it");
    assert!(
        restored.expired.is_empty(),
        "within what the mount keeps (control)"
    );
    assert_eq!(delivered(&app, workspace, &web, "API_KEY").await, value(2));
    assert_eq!(bao.latest("API_KEY"), Some(value(2)), "kept in OpenBao");
    assert_eq!(
        (
            &first["variable"]["value_version"],
            &second["variable"]["value_version"]
        ),
        (&json!("1"), &json!("2")),
        "{first} {second}"
    );
    for answer in [&first, &second] {
        assert!(
            answer["variable"]
                .get("replaced_value_not_hidden")
                .is_none(),
            "{answer}"
        );
    }

    // The mount keeps three versions: after five writes, versions 1 and 2 are gone.
    for n in 3..=5 {
        set_ok(&mut alice, hosted(n)).await;
    }
    let fallen = slot(&app)
        .materialize_reporting(workspace, &pinned_1)
        .await
        .unwrap();
    assert_eq!(
        fallen.value.expose(),
        value(5),
        "past what the mount keeps: the current value"
    );
    assert_eq!(fallen.expired.len(), 1, "and the caller is told");
    assert_eq!(fallen.expired[0].version.as_deref(), Some("1"));
    let release_5 = deploy(&app, &web).await;
    let recent = slot(&app)
        .materialize_reporting(workspace, &pinned(pool, &release_5, "API_KEY").await)
        .await
        .unwrap();
    assert_eq!(recent.value.expose(), value(5));
    assert!(recent.expired.is_empty(), "the current version is kept");

    // Control: a `ever` secret's row pins a version too, and its answer says nothing either.
    let ever = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "EVER_KEY", "kind": "secret", "value": value(9) }),
    )
    .await;
    assert_eq!(ever["variable"]["value_version"], "1", "{ever}");
    assert!(
        ever["variable"].get("replaced_value_not_hidden").is_none(),
        "{ever}"
    );
}

/// A secret hosted in OpenBao on a mount not known to keep versions (a KV version 1 engine, its
/// `sys/` refused) works without versions. Its row pins no version, a release pins none, and after
/// a second write the release reads the current value, with nothing said to have expired. Its
/// answer says that a set or a rotation does not hide the value it replaces from runs already
/// going, in words that name no backend, address or path, and says it again after the second write.
#[cfg(feature = "plugin-secrets-openbao")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openbao_on_a_mount_without_versions_reads_as_before_and_says_so() {
    // The backend's token comes from a variable its settings name; CI sets this one.
    const TOKEN_ENV: &str = "ONE_E2E_HOSTING_URL_KEY";
    let Some(token) = std::env::var(TOKEN_ENV)
        .ok()
        .filter(|t| !t.trim().is_empty())
    else {
        assert!(std::env::var_os("CI").is_none(), "CI sets {TOKEN_ENV}");
        eprintln!("{TOKEN_ENV} not set; skipping");
        return;
    };
    let (bao, addr) =
        super::openbao_kv::KvStandIn::start(&token, super::openbao_kv::Engine::KvV1).await;
    let Some(app) = super::app_with("http://localhost:8970", hosted_in(&addr, TOKEN_ENV)).await
    else {
        return;
    };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let value = |n: usize| format!("bao-v1-value-{n}-{tag}-0123456789");
    let hosted = |n: usize| {
        json!({ "resource": web, "name": "API_KEY", "kind": "secret", "value": value(n),
                "backend": "openbao" })
    };

    let first = set_ok(&mut alice, hosted(1)).await;
    assert!(first["variable"].get("value_version").is_none(), "{first}");
    let said = first["variable"]["replaced_value_not_hidden"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        said.contains("does not hide the value it replaces from runs already going"),
        "{first}"
    );
    for part in [addr.as_str(), "127.0.0.1", "secret/", "data/", "openbao"] {
        assert!(!said.contains(part), "{part}: {said}");
    }
    let release_1 = deploy(&app, &web).await;
    let pinned_1 = pinned(pool, &release_1, "API_KEY").await;
    assert!(
        !serde_json::to_string(&pinned_1)
            .unwrap()
            .contains("\"version\""),
        "no version pinned: {pinned_1:?}"
    );
    let second = set_ok(&mut alice, hosted(2)).await;
    assert_eq!(
        second["variable"]["replaced_value_not_hidden"], said,
        "{second}"
    );
    let read = slot(&app)
        .materialize_reporting(workspace, &pinned_1)
        .await
        .unwrap();
    assert_eq!(
        read.value.expose(),
        value(2),
        "the current value, as before"
    );
    assert!(read.expired.is_empty(), "nothing said to have expired");
    assert_eq!(delivered(&app, workspace, &web, "API_KEY").await, value(2));
    assert_eq!(bao.latest("API_KEY"), Some(value(2)), "kept in OpenBao");
}

/// A stand-in OpenBao: KV v2 reads of `/v1/<mount>/data/<path>[?version=n]`, a token check, and
/// versions a test can add or destroy.
#[derive(Clone)]
struct FakeBao {
    token: String,
    /// `<mount>/<path>` → its versions, oldest first (`None`: destroyed).
    entries:
        std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<Option<Value>>>>>,
    /// While set, every request answers 503 (a manager that does not answer).
    down: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl FakeBao {
    /// Starts one on a loopback port; its address.
    async fn start(token: &str) -> (Self, String) {
        let bao = Self {
            token: token.to_owned(),
            entries: std::sync::Arc::default(),
            down: std::sync::Arc::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let router = axum::Router::new()
            .route("/v1/{*rest}", axum::routing::get(Self::read))
            .with_state(bao.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (bao, addr)
    }

    /// Writes a new version of `<mount>/<path>`.
    fn put(&self, at: &str, data: Value) {
        self.entries
            .lock()
            .unwrap()
            .entry(at.to_owned())
            .or_default()
            .push(Some(data));
    }

    /// Destroys one version (1-based) of `<mount>/<path>`.
    fn destroy(&self, at: &str, version: usize) {
        if let Some(slot) = self
            .entries
            .lock()
            .unwrap()
            .get_mut(at)
            .and_then(|v| v.get_mut(version - 1))
        {
            *slot = None;
        }
    }

    /// Makes the stand-in answer every request with 503 (`true`), or answer again.
    fn set_down(&self, down: bool) {
        self.down.store(down, std::sync::atomic::Ordering::SeqCst);
    }

    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "an axum handler is an async fn"
    )]
    async fn read(
        axum::extract::State(bao): axum::extract::State<Self>,
        axum::extract::Path(rest): axum::extract::Path<String>,
        axum::extract::Query(query): axum::extract::Query<
            std::collections::BTreeMap<String, String>,
        >,
        headers: axum::http::HeaderMap,
    ) -> (StatusCode, axum::Json<Value>) {
        if bao.down.load(std::sync::atomic::Ordering::SeqCst) {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({ "errors": ["sealed"] })),
            );
        }
        let denied = || {
            (
                StatusCode::FORBIDDEN,
                axum::Json(json!({ "errors": ["permission denied"] })),
            )
        };
        let missing = || (StatusCode::NOT_FOUND, axum::Json(json!({ "errors": [] })));
        if headers.get("X-Vault-Token").and_then(|v| v.to_str().ok()) != Some(bao.token.as_str()) {
            return denied();
        }
        // `<mount>/data/<path>` with a one-segment mount.
        let Some((mount, path)) = rest.split_once("/data/") else {
            return missing();
        };
        let entries = bao.entries.lock().unwrap();
        let Some(versions) = entries.get(&format!("{mount}/{path}")) else {
            return missing();
        };
        let version = match query.get("version") {
            Some(v) => v.parse::<usize>().unwrap_or(0),
            None => versions.len(),
        };
        match versions.get(version.wrapping_sub(1)) {
            Some(Some(data)) => (
                StatusCode::OK,
                axum::Json(json!({ "data": { "data": data, "metadata": { "version": version } } })),
            ),
            _ => missing(),
        }
    }
}

/// A-H09-9 (OpenBao): a workspace binds a secret manager with a sealed credential and assignments;
/// `${{ ext:… }}` and `kind: external` pin a key's version without storing its value; delivery
/// reads the manager at the pinned version; a new version raises `ConfigChanged` at the next poll;
/// nothing outside an assignment, or another workspace, resolves the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one scenario per binding rule")]
async fn external_keys_resolve_through_an_assigned_binding_and_follow_versions() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let token = format!("hvs.planted-bao-token-{tag}");
    let (bao, addr) = FakeBao::start(&token).await;
    let stripe = |n: usize| format!("sk_live_planted_{tag}_v{n}");
    bao.put(
        "kv/shop/prod",
        json!({ "stripe_key": stripe(1), "webhook_secret": "whsec_1", "port": 8443 }),
    );

    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let staging = resource(&mut alice, &slug, "development", "web", 8080).await;
    let (_, environments) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    let production = environments
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "production")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Bind: the manager must be one this installation offers, its address one it may call.
    let (status, listed) = alice.call(Method::GET, "/v1/secrets/bindings", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(
        listed["managers"]
            .as_array()
            .unwrap()
            .contains(&json!("openbao")),
        "{listed}"
    );
    for bad in [
        json!({ "label": "x", "backend": "nope", "config": { "addr": addr } }),
        json!({ "label": "x", "backend": "openbao", "config": { "addr": "ftp://bao" } }),
        json!({ "label": "x", "backend": "openbao", "config": { "addr": addr, "extra": 1 } }),
        json!({ "label": "bad label", "backend": "openbao", "config": { "addr": addr } }),
        json!({ "label": "x", "config": { "addr": addr } }),
        json!({ "label": "x", "backend": "openbao", "config": { "addr": addr },
                "assignments": [{ "project": "no-such-project" }] }),
    ] {
        let (status, body) = alice
            .call(Method::POST, "/v1/secrets/bindings", Some(bad.clone()))
            .await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
            "{bad} → {status} {body}"
        );
    }
    let (status, bound) = alice
        .call(
            Method::POST,
            "/v1/secrets/bindings",
            Some(json!({ "label": "acme-bao", "backend": "openbao",
                         "config": { "addr": addr, "mount": "kv" }, "credential": token,
                         "assignments": [{ "project": slug, "environments": [production] }] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    assert_eq!(bound["created"], true);
    assert_eq!(bound["binding"]["credential"], true, "set, never shown");
    assert!(!bound.to_string().contains(&token), "{bound}");
    let binding_id = bound["binding"]["id"].as_str().unwrap().to_owned();
    assert!(ever_one_resources_api::ids::is_id(&binding_id, "sbd"));
    // The credential is sealed at rest (the label is there in the clear: the control).
    let rows = |needle: String| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM p_secrets.bindings b WHERE strpos((b.*)::text, $1) > 0",
        )
        .bind(needle)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(rows(token.clone()).await, 0);
    assert!(rows("acme-bao".to_owned()).await > 0);

    // Members see key names, never values.
    let (status, keys) = alice
        .call(
            Method::GET,
            "/v1/secrets/bindings/acme-bao/keys?path=shop/prod",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{keys}");
    assert_eq!(
        keys["keys"],
        json!(["port", "stripe_key", "webhook_secret"])
    );
    assert!(!keys.to_string().contains(&stripe(1)), "{keys}");

    // A reference and an external variable pin the key at its version; no value is stored.
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "STRIPE_KEY",
                "value": "${{ ext:acme-bao/shop/prod#stripe_key }}" }),
    )
    .await;
    let external = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "WEBHOOK_SECRET",
                "external": { "binding": "acme-bao", "path": "shop/prod", "key": "webhook_secret" } }),
    )
    .await;
    assert_eq!(external["variable"]["kind"], "external", "{external}");
    assert_eq!(external["variable"]["secret"], true);
    let env = env_of(&mut alice, &web, "runtime").await;
    assert_eq!(env["STRIPE_KEY"], "<set>");
    assert_eq!(env["WEBHOOK_SECRET"], "<set>");
    let release_1 = deploy(&app, &web).await;
    let pinned_1 = pinned(pool, &release_1, "STRIPE_KEY").await;
    let pinned_text = serde_json::to_string(&pinned_1).unwrap();
    assert!(
        pinned_text.contains(&format!("ext:{binding_id}"))
            && pinned_text.contains("\"version\":\"1\""),
        "{pinned_text}"
    );
    assert_eq!(
        slot(&app)
            .materialize(workspace, &pinned_1)
            .await
            .unwrap()
            .expose(),
        stripe(1),
        "read from the manager at delivery"
    );
    assert_eq!(
        delivered(&app, workspace, &web, "WEBHOOK_SECRET").await,
        "whsec_1"
    );
    // Resolving again does not call the manager: the version last seen is kept. Shown with the
    // manager down, since a count of its requests is no measure: `secrets.external_poll` asks
    // every bound manager of the installation for its keys, and other tests run it in parallel.
    // A resolution that asked would be refused ("did not answer"); a poll keeps what it saw.
    bao.set_down(true);
    for _ in 0..3 {
        let env = env_of(&mut alice, &web, "runtime").await;
        assert_eq!(env["STRIPE_KEY"], "<set>");
        assert_eq!(env["WEBHOOK_SECRET"], "<set>");
    }
    // Known-good control: a key never seen needs the manager, and is refused while it is down.
    let unseen = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "PORT_TEXT",
                "value": "${{ ext:acme-bao/shop/prod#port }}" }),
    )
    .await;
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("did not answer"), "{body}");
    let id = unseen["variable"]["id"].as_str().unwrap();
    let (status, body) = alice
        .call(Method::DELETE, &format!("/v1/secrets/variables/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    bao.set_down(false);

    // A new version in the manager: the next poll sees it and the resource drifts.
    app.drain_consumers().await;
    assert_eq!(drifted(pool, &web).await, None, "just released (control)");
    bao.put(
        "kv/shop/prod",
        json!({ "stripe_key": stripe(2), "webhook_secret": "whsec_1", "port": 8443 }),
    );
    super::run_job(&app, "secrets.external_poll").await;
    app.drain_consumers().await;
    let names = drifted(pool, &web).await.expect("the new version is drift");
    assert!(names.contains(&"STRIPE_KEY".to_owned()), "{names:?}");
    // The old release still reads the version it pinned; a new one pins the new version.
    assert_eq!(
        slot(&app)
            .materialize(workspace, &pinned_1)
            .await
            .unwrap()
            .expose(),
        stripe(1)
    );
    let release_2 = deploy(&app, &web).await;
    let pinned_2 = pinned(pool, &release_2, "STRIPE_KEY").await;
    assert!(
        serde_json::to_string(&pinned_2)
            .unwrap()
            .contains("\"version\":\"2\""),
        "{pinned_2:?}"
    );
    assert_eq!(
        slot(&app)
            .materialize(workspace, &pinned_2)
            .await
            .unwrap()
            .expose(),
        stripe(2)
    );
    // A pinned version the manager destroyed: the current value, and the caller is told.
    bao.destroy("kv/shop/prod", 1);
    let fallen = slot(&app)
        .materialize_reporting(workspace, &pinned_1)
        .await
        .unwrap();
    assert_eq!(fallen.value.expose(), stripe(2));
    assert_eq!(fallen.expired.len(), 1);

    // Decision 19: only an assigned project and environment reads through the binding.
    set_ok(
        &mut alice,
        json!({ "resource": staging, "name": "STRIPE_KEY",
                "value": "${{ ext:acme-bao/shop/prod#stripe_key }}" }),
    )
    .await;
    let (status, body) = config_of(&mut alice, &staging).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("not assigned"), "{body}");
    // Unknown binding, key and path each say what is missing.
    for (name, reference, expect) in [
        (
            "NO_BINDING",
            "${{ ext:other-bao/shop/prod#stripe_key }}",
            "no secret manager is bound",
        ),
        (
            "NO_KEY",
            "${{ ext:acme-bao/shop/prod#missing }}",
            "no key `missing`",
        ),
        (
            "NO_PATH",
            "${{ ext:acme-bao/shop/nowhere#k }}",
            "no such secret",
        ),
    ] {
        let made = set_ok(
            &mut alice,
            json!({ "resource": web, "name": name, "value": reference }),
        )
        .await;
        let (status, body) = config_of(&mut alice, &web).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert!(body.to_string().contains(expect), "{name}: {body}");
        let id = made["variable"]["id"].as_str().unwrap();
        alice
            .call(Method::DELETE, &format!("/v1/secrets/variables/{id}"), None)
            .await;
    }
    let (status, _) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::OK, "it resolves again (control)");

    // Another workspace cannot name the binding, list it or read its keys.
    let mut mallory = app.sign_in(&unique("bind-m")).await;
    let _ = mallory
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Mallory {tag}") })),
        )
        .await;
    let (_, theirs) = mallory
        .call(Method::GET, "/v1/secrets/bindings", None)
        .await;
    assert_eq!(theirs["bindings"], json!([]), "{theirs}");
    for target in ["acme-bao", binding_id.as_str()] {
        let (status, _) = mallory
            .call(
                Method::GET,
                &format!("/v1/secrets/bindings/{target}/keys?path=shop/prod"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = mallory
            .call(
                Method::DELETE,
                &format!("/v1/secrets/bindings/{target}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // Binding is `secrets:manage`'s: a writer may use a binding, not make or remove one.
    let (status, _) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{team}/roles/binder"),
            Some(json!({ "label": "Binder",
                         "permissions": ["teams:read", "secrets:read", "secrets:write"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let mut bob = join(&app, &mut alice, &unique("bind-bob"), "binder").await;
    switch_to(&mut bob, workspace).await;
    let (status, body) = bob
        .call(
            Method::POST,
            "/v1/secrets/bindings",
            Some(json!({ "label": "mine", "backend": "openbao", "config": { "addr": addr } })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _) = bob
        .call(Method::DELETE, "/v1/secrets/bindings/acme-bao", None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = bob.call(Method::GET, "/v1/secrets/bindings", None).await;
    assert_eq!(status, StatusCode::OK, "a reader lists them");

    // A changed binding keeps its credential; a wrong token is the manager's refusal, said so.
    let (status, changed) = alice
        .call(
            Method::POST,
            "/v1/secrets/bindings",
            Some(json!({ "label": "acme-bao", "credential": "hvs.wrong" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["created"], false);
    let (status, body) = alice
        .call(
            Method::GET,
            "/v1/secrets/bindings/acme-bao/keys?path=shop/prod",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains("backend-token-unavailable"),
        "{body}"
    );
    let (status, _) = alice
        .call(
            Method::POST,
            "/v1/secrets/bindings",
            Some(json!({ "label": "acme-bao", "credential": token })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Unbinding removes the credential; what read through it stops resolving and says why.
    let (status, removed) = alice
        .call(Method::DELETE, "/v1/secrets/bindings/acme-bao", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    let sealed: Option<String> =
        sqlx::query_scalar("SELECT credential_sealed FROM p_secrets.bindings WHERE id = $1")
            .bind(&binding_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(sealed, None);
    let (status, body) = config_of(&mut alice, &web).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains("no secret manager is bound"),
        "{body}"
    );

    // A-H09-3: neither the token nor a key's value is in any row; every change was audited by
    // label (the control).
    for planted in [token.clone(), stripe(1), stripe(2)] {
        let found: i64 = sqlx::query_scalar(PLANTED)
            .bind(&planted)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(found, 0, "`{planted}` leaked");
    }
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE target = $1 AND action LIKE 'secrets.binding_%'",
    )
    .bind(&binding_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audited, 4, "created, two changes, removed");
}

/// Doppler: a manager without readable versions pins a fingerprint that needs the binding's token;
/// a changed value is drift at the next poll, and a release that pinned the old one gets the
/// current value and is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manager_without_versions_pins_a_fingerprint_and_reports_what_changed() {
    let token = format!("dp.st.prd.planted-{}", tag());
    // The process's one stand-in (`e2e::doppler`), which every test app is configured with.
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let value = |n: usize| format!("sk_planted_{tag}_{n}");
    super::doppler::put(&token, "STRIPE_KEY", &value(1));
    super::doppler::put(&token, "DOPPLER_CONFIG", "prd");

    // A binding names a project, never an address.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/secrets/bindings",
            Some(json!({ "label": "billing", "backend": "doppler",
                         "config": { "project": "billing", "api_base": "https://elsewhere.example" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, bound) = alice
        .call(
            Method::POST,
            "/v1/secrets/bindings",
            Some(json!({ "label": "billing", "backend": "doppler",
                         "config": { "project": "billing" }, "credential": token,
                         "assignments": [{ "project": slug }] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    let (status, keys) = alice
        .call(
            Method::GET,
            "/v1/secrets/bindings/billing/keys?path=prd",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{keys}");
    assert_eq!(
        keys["keys"],
        json!(["STRIPE_KEY"]),
        "the manager's own names are left out"
    );

    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "STRIPE_KEY", "value": "${{ ext:billing/prd#STRIPE_KEY }}" }),
    )
    .await;
    let release_1 = deploy(&app, &web).await;
    let pinned_1 = pinned(pool, &release_1, "STRIPE_KEY").await;
    let pinned_text = serde_json::to_string(&pinned_1).unwrap();
    assert!(
        !pinned_text.contains(&value(1)),
        "a fingerprint, not the value: {pinned_text}"
    );
    let read = slot(&app)
        .materialize_reporting(workspace, &pinned_1)
        .await
        .unwrap();
    assert_eq!(read.value.expose(), value(1));
    assert!(read.expired.is_empty(), "unchanged (control)");

    // The value changes in the manager: drift at the next poll; the old pin is gone.
    app.drain_consumers().await;
    assert_eq!(drifted(pool, &web).await, None);
    super::doppler::put(&token, "STRIPE_KEY", &value(2));
    super::run_job(&app, "secrets.external_poll").await;
    app.drain_consumers().await;
    assert_eq!(
        drifted(pool, &web).await,
        Some(vec!["STRIPE_KEY".to_owned()])
    );
    let read = slot(&app)
        .materialize_reporting(workspace, &pinned_1)
        .await
        .unwrap();
    assert_eq!(
        read.value.expose(),
        value(2),
        "no earlier value can be read back"
    );
    assert_eq!(read.expired.len(), 1, "and the caller is told");

    // A config the binding's project does not have, and a missing secret, say so.
    for (name, reference, expect) in [
        (
            "NO_CONFIG",
            "${{ ext:billing/stg#STRIPE_KEY }}",
            "no such Doppler project or config",
        ),
        (
            "NO_SECRET",
            "${{ ext:billing/prd#MISSING }}",
            "no secret `MISSING`",
        ),
    ] {
        let made = set_ok(
            &mut alice,
            json!({ "resource": web, "name": name, "value": reference }),
        )
        .await;
        let (status, body) = config_of(&mut alice, &web).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert!(body.to_string().contains(expect), "{name}: {body}");
        let id = made["variable"]["id"].as_str().unwrap();
        alice
            .call(Method::DELETE, &format!("/v1/secrets/variables/{id}"), None)
            .await;
    }
    for planted in [token.clone(), value(1), value(2)] {
        let found: i64 = sqlx::query_scalar(PLANTED)
            .bind(&planted)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(found, 0, "`{planted}` leaked");
    }
}

/// The four further managers are offered for binding, each checks its own settings without calling
/// out, and one of them (the stand-in AWS) is read through the whole path: a release pins the
/// manager's version id, a new version is drift at the next poll, the old release still reads what
/// it pinned, and nothing of the access key or the values is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn further_managers_bind_check_their_settings_and_resolve_pinned_versions() {
    // The process's one stand-in (`e2e::aws`), which every test app is configured with.
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;

    let (status, listed) = alice.call(Method::GET, "/v1/secrets/bindings", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(
        listed["managers"],
        json!(["aws", "azure", "doppler", "gcp", "infisical", "openbao"]),
        "{listed}"
    );

    // Each manager takes its own settings and refuses anything else (an address above all).
    for (backend, good, bad) in [
        (
            "aws",
            json!({ "region": "eu-central-1" }),
            json!({ "region": "eu-central-1", "endpoint": "https://elsewhere.example" }),
        ),
        (
            "gcp",
            json!({ "project": "my-project" }),
            json!({ "project": "my-project", "token_uri": "https://elsewhere.example" }),
        ),
        (
            "azure",
            json!({ "vault": "my-vault", "tenant": "contoso.example", "client_id": "app-1" }),
            json!({ "vault": "elsewhere.example/x", "tenant": "contoso.example", "client_id": "app-1" }),
        ),
        (
            "infisical",
            json!({ "project": "proj-1" }),
            json!({ "project": "proj-1", "addr": "https://169.254.169.254" }),
        ),
    ] {
        let label = format!("check-{backend}");
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/secrets/bindings",
                Some(json!({ "label": label, "backend": backend, "config": bad })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{backend}: {body}");
        let (status, body) = alice
            .call(
                Method::POST,
                "/v1/secrets/bindings",
                Some(json!({ "label": label, "backend": backend, "config": good })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{backend}: {body}");
    }

    // The whole path through one of them.
    let access_key = format!("planted-aws-secret-key-{tag}");
    // The shared stand-in keeps secrets per access key: this test's own.
    let key_id = format!("AKIAPLANTED{}", tag.to_uppercase());
    let credential =
        json!({ "access_key_id": key_id, "secret_access_key": access_key }).to_string();
    let value = |n: usize| format!("sk_planted_{tag}_{n}");
    super::aws::put(
        &key_id,
        "prod/stripe",
        &json!({ "api_key": value(1), "port": 8443 }).to_string(),
    );
    let (status, bound) = alice
        .call(
            Method::POST,
            "/v1/secrets/bindings",
            Some(json!({ "label": "fleet-aws", "backend": "aws",
                         "config": { "region": "eu-central-1" }, "credential": credential,
                         "assignments": [{ "project": slug }] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    assert!(!bound.to_string().contains(&access_key), "{bound}");
    let (status, keys) = alice
        .call(
            Method::GET,
            "/v1/secrets/bindings/fleet-aws/keys?path=prod/stripe",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{keys}");
    assert_eq!(keys["keys"], json!(["api_key", "port"]));

    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "STRIPE_KEY", "value": "${{ ext:fleet-aws/prod/stripe#api_key }}" }),
    )
    .await;
    let release_1 = deploy(&app, &web).await;
    let pinned_1 = pinned(pool, &release_1, "STRIPE_KEY").await;
    assert!(
        serde_json::to_string(&pinned_1).unwrap().contains("ver-1"),
        "the manager's own version id is pinned: {pinned_1:?}"
    );
    app.drain_consumers().await;
    assert_eq!(drifted(pool, &web).await, None, "nothing changed (control)");

    super::aws::put(
        &key_id,
        "prod/stripe",
        &json!({ "api_key": value(2) }).to_string(),
    );
    super::run_job(&app, "secrets.external_poll").await;
    app.drain_consumers().await;
    assert_eq!(
        drifted(pool, &web).await,
        Some(vec!["STRIPE_KEY".to_owned()])
    );
    let old = slot(&app)
        .materialize_reporting(workspace, &pinned_1)
        .await
        .unwrap();
    assert_eq!(
        old.value.expose(),
        value(1),
        "a rollback reads what it pinned"
    );
    assert_eq!(
        old.expired,
        [] as [ever_one_deploy_api::workload::SecretAddress; 0]
    );
    let release_2 = deploy(&app, &web).await;
    let new = slot(&app)
        .materialize_reporting(workspace, &pinned(pool, &release_2, "STRIPE_KEY").await)
        .await
        .unwrap();
    assert_eq!(new.value.expose(), value(2));

    for planted in [access_key, value(1), value(2)] {
        let found: i64 = sqlx::query_scalar(PLANTED)
            .bind(&planted)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(found, 0, "`{planted}` leaked");
    }
}

async fn import(client: &mut Client, resource: &str, body: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/secrets/resources/{resource}/variables:import"),
            Some(body),
        )
        .await
}

async fn listed(client: &mut Client, resource: &str) -> Value {
    let (status, body) = client
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{resource}/variables"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn action_of<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name)
        .unwrap_or_else(|| panic!("no entry `{name}` in {report}"))
}

/// Decisions 24, 25; A-H09-11: a `.env` import is a dry run until applied, says what each entry
/// would do without repeating a value, and is refused whole over a conflict; an export gives plain
/// values to a reader and secret values only to a browser session with `secrets:manage`, audited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dotenv_import_previews_then_applies_and_an_export_keeps_secrets_back() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let planted = format!("planted-import-value-{tag}");

    // Already there: two plain values, a secret, a generated value; and a secret of the project.
    for body in [
        json!({ "resource": web, "name": "LOG_LEVEL", "value": "info" }),
        json!({ "resource": web, "name": "KEPT", "value": "same" }),
        json!({ "resource": web, "name": "API_TOKEN", "kind": "secret", "value": "the-old-token-value" }),
        json!({ "resource": web, "name": "SESSION_KEY", "generator": { "type": "password" } }),
        json!({ "project": slug, "name": "SHARED", "kind": "secret", "value": "a-project-secret-value" }),
    ] {
        set_ok(&mut alice, body).await;
    }
    let before = listed(&mut alice, &web).await;

    let good = format!(
        "# shop\r\nexport NODE_ENV=production\r\nLOG_LEVEL=debug\nKEPT=same\nAPI_TOKEN={planted}-1\n\
         STRIPE_SECRET=\"{planted}-2\"\nGREETING='hello world'\nPEM=\"line 1\nline 2\"\n"
    );
    let text = format!("{good}SESSION_KEY=mine\nSHARED=plain-now\nnot a line\n");

    // The dry run: what each entry would do, never a value, and nothing changes.
    let (status, report) = import(&mut alice, &web, json!({ "text": text })).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["applied"], false);
    assert_eq!(
        report["summary"],
        json!({ "create": 4, "update": 2, "unchanged": 1, "conflict": 2 }),
        "{report}"
    );
    for (name, action, kind) in [
        ("NODE_ENV", "create", "plain"),
        ("GREETING", "create", "plain"),
        ("PEM", "create", "plain"),
        ("STRIPE_SECRET", "create", "secret"),
        ("LOG_LEVEL", "update", "plain"),
        ("API_TOKEN", "update", "secret"),
        ("KEPT", "unchanged", "plain"),
        ("SESSION_KEY", "conflict", "generated"),
        ("SHARED", "conflict", "plain"),
    ] {
        let entry = action_of(&report, name);
        assert_eq!(entry["action"], action, "{name}: {entry}");
        assert_eq!(entry["kind"], kind, "{name}: {entry}");
    }
    assert!(
        action_of(&report, "SHARED")["reason"]
            .as_str()
            .unwrap()
            .contains("secret of the project"),
        "{report}"
    );
    assert_eq!(report["errors"][0]["line"], 12, "{report}");
    assert!(
        !report.to_string().contains(&planted),
        "a value came back: {report}"
    );
    assert_eq!(
        listed(&mut alice, &web).await,
        before,
        "a dry run changes nothing"
    );

    // Applying over a conflict or an unreadable line is refused whole.
    let (status, refused) = import(&mut alice, &web, json!({ "text": text, "apply": true })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused.to_string().contains("import-conflicts"),
        "{refused}"
    );
    assert!(!refused.to_string().contains(&planted), "{refused}");
    assert_eq!(
        listed(&mut alice, &web).await,
        before,
        "nothing was imported"
    );
    for bad in [
        json!({ "text": "A=1", "secret": ["A"], "plain": ["A"] }),
        json!({ "text": "A=1", "workspace": true }),
        json!({ "text": "A=1", "surprise": true }),
        json!({}),
    ] {
        let (status, body) = import(&mut alice, &web, bad.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} → {body}");
    }

    // With the conflicts answered, it applies: each entry as a variable of its kind.
    let answered = format!("{good}SESSION_KEY=mine\nSHARED=secret-here-{planted}\n");
    let (status, done) = import(
        &mut alice,
        &web,
        json!({ "text": answered, "apply": true, "skip": ["SESSION_KEY"], "secret": ["SHARED"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["applied"], true);
    assert_eq!(
        done["summary"],
        json!({ "create": 5, "update": 2, "unchanged": 1, "skip": 1 }),
        "{done}"
    );
    assert!(!done.to_string().contains(&planted), "{done}");
    let env = env_of(&mut alice, &web, "runtime").await;
    for (name, value) in [
        ("NODE_ENV", "production"),
        ("LOG_LEVEL", "debug"),
        ("KEPT", "same"),
        ("GREETING", "hello world"),
        ("PEM", "line 1\nline 2"),
        ("API_TOKEN", "<set>"),
        ("STRIPE_SECRET", "<set>"),
        ("SHARED", "<set>"),
        ("SESSION_KEY", "<set>"),
    ] {
        assert_eq!(env.get(name).map(String::as_str), Some(value), "{name}");
    }
    let after = listed(&mut alice, &web).await;
    let of = |name: &str| {
        after
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(of("STRIPE_SECRET")["kind"], "secret");
    assert_eq!(of("SHARED")["kind"], "secret");
    assert_eq!(of("PEM")["multiline"], true);
    assert_eq!(of("SESSION_KEY")["kind"], "generated", "left alone");

    // The same text again: plain values are unchanged; a secret is write-only, so it is set again.
    let (status, again) = import(
        &mut alice,
        &web,
        json!({ "text": answered, "skip": ["SESSION_KEY"], "secret": ["SHARED"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        again["summary"],
        json!({ "update": 3, "unchanged": 5, "skip": 1 }),
        "{again}"
    );

    // Export: plain values for a reader, secrets named but kept back.
    let export = format!("/v1/secrets/resources/{web}/variables:export");
    let mut bob = join(&app, &mut alice, &unique("vars-reader"), "viewer").await;
    switch_to(&mut bob, workspace).await;
    let (status, plain) = bob.call(Method::GET, &export, None).await;
    assert_eq!(status, StatusCode::OK, "{plain}");
    let text = plain["text"].as_str().unwrap();
    for line in [
        "NODE_ENV=production",
        "GREETING=\"hello world\"",
        "PEM=\"line 1\\nline 2\"",
        "# API_TOKEN is a secret (not exported)",
        "# STRIPE_SECRET is a secret (not exported)",
    ] {
        assert!(text.lines().any(|l| l == line), "no `{line}` in:\n{text}");
    }
    assert!(!text.contains(&planted), "{text}");
    let (status, as_json) = bob
        .call(Method::GET, &format!("{export}?format=json"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{as_json}");
    let token = as_json["variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "API_TOKEN")
        .unwrap();
    assert_eq!(token["secret"], true);
    assert!(token.get("value").is_none(), "{token}");
    assert!(!as_json.to_string().contains(&planted), "{as_json}");

    // The secret values: never for a reader, never through an action; for the owner's browser
    // session, and written down.
    let (status, body) = bob
        .call(Method::POST, &export, Some(json!({ "secrets": true })))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/actions/variables.export",
            Some(json!({ "resource": web, "secrets": true })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an action took `secrets`: {body}"
    );
    let exported: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE workspace_id = $1 AND action = 'secrets.exported'",
    )
    .bind(workspace.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(exported, 0, "nothing was exported yet (control)");
    let (status, full) = alice
        .call(Method::POST, &export, Some(json!({ "secrets": true })))
        .await;
    assert_eq!(status, StatusCode::OK, "{full}");
    let text = full["text"].as_str().unwrap();
    assert!(
        text.lines().any(|l| l == format!("API_TOKEN={planted}-1")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l == format!("STRIPE_SECRET={planted}-2")),
        "{text}"
    );
    let exported: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE workspace_id = $1 AND action = 'secrets.exported'
            AND target = $2 AND data::text NOT LIKE '%' || $3 || '%'",
    )
    .bind(workspace.to_string())
    .bind(&web)
    .bind(&planted)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        exported, 1,
        "the export is in the audit log, without a value"
    );

    let found: i64 = sqlx::query_scalar(PLANTED)
        .bind(&planted)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(found, 0, "an imported secret is stored only sealed");
}

// ── What the assistant keeps of variables ──────────────────────────────────────────────────────

/// The arguments the conversation kept of its one tool call.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn kept_value(app: &App, convo: Value) -> Value {
    let kept = super::kept_tool_calls(app, &convo).await;
    assert_eq!(kept.len(), 1, "{convo}");
    kept[0]["arguments"].clone()
}

/// A secret variable set through the assistant keeps its name and never its value in the
/// conversation (`p_assistant.messages`, which is sent back to the model on every later turn):
/// `kind: secret`, a set without `kind` on an existing secret (it stays secret), and an imported
/// `.env` text (kept as the mask alone; its answer names the entries). The variables are set with
/// the values the model sent. Controls: a plain variable's value is kept, and a model that ignores
/// the rule still has its secret masked because the secrets plugin's own schema says so.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_assistant_keeps_a_secret_variables_name_and_never_its_value() {
    use super::assistant_rows_holding;

    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, _, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let (first, second, imported) = (
        format!("SENTINEL-S1-A-{}", ulid::Ulid::new()),
        format!("SENTINEL-S1-B-{}", ulid::Ulid::new()),
        format!("SENTINEL-S1-C-{}", ulid::Ulid::new()),
    );

    // `kind: secret`.
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(
            r#"call variables.set {{"resource":"{web}","name":"DB_PASSWORD","kind":"secret","value":"{first}"}}"#
        ),
    )
    .await;
    let args = kept_value(&app, convo.clone()).await;
    assert_eq!(args["name"], "DB_PASSWORD", "{args}");
    assert_eq!(args["value"], "[redacted]", "{args}");
    assert_eq!(assistant_rows_holding(&app, &convo, &first).await, 0);
    let vars = listed(&mut alice, &web).await;
    assert!(
        vars.to_string().contains("DB_PASSWORD"),
        "the secret was set: {vars}"
    );

    // No `kind`, on the existing secret: it stays secret, and the value is masked all the same.
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(
            r#"call variables.set {{"resource":"{web}","name":"DB_PASSWORD","value":"{second}"}}"#
        ),
    )
    .await;
    let args = kept_value(&app, convo.clone()).await;
    assert_eq!(args["value"], "[redacted]", "{args}");
    assert_eq!(assistant_rows_holding(&app, &convo, &second).await, 0);

    // An import keeps none of its text; its answer names the entries.
    let text = format!("API_KEY={imported}\\nPORT=8080");
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call variables.import {{"resource":"{web}","text":"{text}","apply":true}}"#),
    )
    .await;
    let args = kept_value(&app, convo.clone()).await;
    assert_eq!(args["text"], "[redacted]", "{args}");
    assert_eq!(args["apply"], true);
    assert_eq!(assistant_rows_holding(&app, &convo, &imported).await, 0);
    let vars = listed(&mut alice, &web).await;
    assert!(
        vars.to_string().contains("API_KEY"),
        "the import ran with the text the model sent: {vars}"
    );

    // Nothing anywhere a secret could leak to holds the values.
    for planted in [&first, &second, &imported] {
        let found: i64 = sqlx::query_scalar(PLANTED)
            .bind(planted)
            .fetch_one(app.inspect())
            .await
            .unwrap();
        assert_eq!(found, 0, "`{planted}` leaked");
    }

    // Control: a plain variable's value is kept, and it is the value that was set.
    let plain = format!("KEPT-{}", ulid::Ulid::new());
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(
            r#"call variables.set {{"resource":"{web}","name":"MODE","kind":"plain","value":"{plain}"}}"#
        ),
    )
    .await;
    // A turn that failed (a pool timeout under a full run's load) keeps the tool call it was asked
    // for and never runs it: name that here, not as `no entry found for key` on `MODE` below.
    assert_eq!(convo["state"], "idle", "the turn did not finish: {convo}");
    let args = kept_value(&app, convo).await;
    assert_eq!(args["value"], plain, "{args}");
    assert_eq!(env_of(&mut alice, &web, "runtime").await["MODE"], plain);
}

/// A message that waits for a confirmation is run from what the conversation kept of it, so a
/// secret value masked there is refused when the person confirms, never set as `[redacted]`. One
/// message unsets a variable (destructive: it waits), sets a secret and sets a plain variable;
/// after the confirmation the unset ran, the secret is refused with the reason and was not set, and
/// nothing holds its value. Control: the plain variable of the same message is set to the value the
/// model sent.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_in_a_message_that_waits_for_a_confirmation_is_refused_not_set_redacted() {
    use super::assistant_rows_holding;

    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, _, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let old = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "OLD_FLAG", "kind": "plain", "value": "on" }),
    )
    .await;
    let old = old["variable"]["id"].as_str().unwrap().to_owned();
    let secret = format!("SENTINEL-S1-CONFIRM-{}", ulid::Ulid::new());
    let plain = format!("KEPT-{}", ulid::Ulid::new());
    let calls = json!([
        { "name": "variables.unset", "arguments": { "id": old } },
        { "name": "variables.set", "arguments": { "resource": web, "name": "DB_PASSWORD",
                                                  "kind": "secret", "value": secret } },
        { "name": "variables.set", "arguments": { "resource": web, "name": "MODE",
                                                  "kind": "plain", "value": plain } },
    ]);
    let convo = super::ask(&app, &mut alice, &format!("calls {calls}")).await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let kept = super::kept_tool_calls(&app, &convo).await;
    assert_eq!(kept.len(), 3, "{kept:?}");
    assert_eq!(kept[1]["arguments"]["value"], "[redacted]", "{kept:?}");
    assert_eq!(kept[2]["arguments"]["value"], plain, "{kept:?}");

    let id = convo["id"].as_str().unwrap();
    let message = super::waiting_message(&convo);
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/confirm"),
            Some(json!({ "approve": true, "message": message })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    app.drain_jobs().await;

    let env = env_of(&mut alice, &web, "runtime").await;
    assert!(!env.contains_key("OLD_FLAG"), "the unset ran: {env:?}");
    assert!(
        !env.contains_key("DB_PASSWORD"),
        "the secret was not set from the masked copy: {env:?}"
    );
    let results: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages
          WHERE conversation_id = $1 AND role = 'tool' ORDER BY created_at",
    )
    .bind(id)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(
        results[1].contains("`variables.set` holds a secret value"),
        "{results:?}"
    );
    assert_eq!(assistant_rows_holding(&app, &convo, &secret).await, 0);
    let found: i64 = sqlx::query_scalar(PLANTED)
        .bind(&secret)
        .fetch_one(app.inspect())
        .await
        .unwrap();
    assert_eq!(found, 0, "the secret leaked");

    // Control: the plain variable of the same message is set as the model sent it.
    assert_eq!(env["MODE"], plain);
}

/// An imported `.env` text is kept without any of its lines, so a line inside a multi-line quoted
/// value that reads like `NAME=` (the last line of a base64 key, padded with `=`) never reaches the
/// conversation. The import runs with the text the model sent, and its answer names every entry:
/// the conversation keeps the names, never a value. Control: the single-line entries' names are in
/// that answer, and every entry was set.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_imported_multi_line_value_leaves_no_line_in_the_conversation() {
    use super::assistant_rows_holding;

    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, _, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    // A base64 key over two lines in double quotes; its last line reads like `NAME=` (invented).
    let body = format!("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC{}", ulid::Ulid::new());
    let tail = format!("KEYTAIL{}", ulid::Ulid::new());
    let text = format!("API_KEY=plain-one\nSIGNING_KEY=\"{body}\n{tail}=\"\nPORT=8080\n");
    let call = json!({ "resource": web, "text": text, "apply": true });
    let convo = super::ask(&app, &mut alice, &format!("call variables.import {call}")).await;
    let args = kept_value(&app, convo.clone()).await;
    assert_eq!(args["apply"], true, "{args}");
    for part in [&tail, &body] {
        assert_eq!(
            assistant_rows_holding(&app, &convo, part).await,
            0,
            "a line of the quoted value was kept: {args}"
        );
    }

    // Control: the import ran with the text the model sent, and its answer names every entry.
    let answer: String = sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages WHERE conversation_id = $1 AND role = 'tool'",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let vars = listed(&mut alice, &web).await.to_string();
    for name in ["API_KEY", "SIGNING_KEY", "PORT"] {
        assert!(answer.contains(name), "{name}: {answer}");
        assert!(vars.contains(name), "{name} was imported: {vars}");
    }
}

/// What the model says and what a tool answers are kept with the key-shape scrubbing a person's
/// message has. A plain variable that holds a token-shaped value (set over the API) is read through
/// the assistant: neither the tool's answer nor the model's reply is kept with the token. Control:
/// the variable's name and the rest of the answer are kept.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_models_words_and_tool_answers_are_kept_without_key_shapes() {
    use super::assistant_rows_holding;

    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, _, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let token = format!("ghp_{}", ulid::Ulid::new());
    let set = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "NOTE", "kind": "plain", "value": format!("see {token}") }),
    )
    .await;
    let id = set["variable"]["id"].as_str().unwrap().to_owned();
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call variables.get {{"id":"{id}"}}"#),
    )
    .await;
    assert_eq!(
        assistant_rows_holding(&app, &convo, &token).await,
        0,
        "{convo}"
    );
    let answers: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages
          WHERE conversation_id = $1 AND role IN ('tool', 'assistant') AND content <> ''
          ORDER BY created_at",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(answers.len(), 2, "{answers:?}");
    for answer in &answers {
        assert!(answer.contains("NOTE"), "{answer}");
        assert!(
            answer.contains(ever_one_secrets_api::redact::KEY_LABEL),
            "{answer}"
        );
    }
}

/// A mask is never stored as a value. A token the person types into the chat reaches the model as
/// its label (`[redacted:key]`), a model that copies an earlier kept call sends its mask
/// (`[redacted]`), and a private key reaches it as `[redacted:private-key]`: a call that holds one
/// of these labels anywhere in its input is refused before it runs, with the way to give the value
/// instead, and nothing is set; in a turn and at a confirmation alike. Control: a value that only
/// says "redacted" in prose is set.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mask_is_never_stored_as_a_value() {
    use ever_one_secrets_api::redact::{KEY_LABEL, PRIVATE_KEY_LABEL};

    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, _, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    // Typed into the chat: scrubbed to its label before the model sees it (invented value).
    let token = format!("ghp_{}", "AbCdEf0123".repeat(4));
    let asks = [
        ("GITHUB_TOKEN", "secret", token.clone(), KEY_LABEL),
        (
            "DB_PASSWORD",
            "secret",
            "[redacted]".to_owned(),
            "[redacted]",
        ),
        (
            "TLS_NOTE",
            "plain",
            format!("the key: {PRIVATE_KEY_LABEL}"),
            PRIVATE_KEY_LABEL,
        ),
    ];
    for (name, kind, value, label) in &asks {
        let call = json!({ "resource": web, "name": name, "kind": kind, "value": value });
        let convo = super::ask(&app, &mut alice, &format!("call variables.set {call}")).await;
        let env = env_of(&mut alice, &web, "runtime").await;
        assert!(
            !env.contains_key(*name),
            "{name} was set to a mask: {env:?}"
        );
        let result: String = sqlx::query_scalar(
            "SELECT content FROM p_assistant.messages
              WHERE conversation_id = $1 AND role = 'tool'",
        )
        .bind(convo["id"].as_str().unwrap())
        .fetch_one(app.inspect())
        .await
        .unwrap();
        assert!(
            result.contains("a mask the assistant puts in place of a secret"),
            "{name}: {result}"
        );
        assert!(result.contains(label), "{name}: {result}");
    }

    // At a confirmation: one message unsets a variable (destructive: it waits) and sets a plain
    // variable to a mask. Once confirmed, the unset ran and the mask was refused, not stored.
    let old = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "OLD_FLAG", "kind": "plain", "value": "on" }),
    )
    .await;
    let old = old["variable"]["id"].as_str().unwrap().to_owned();
    let calls = json!([
        { "name": "variables.unset", "arguments": { "id": old } },
        { "name": "variables.set", "arguments": { "resource": web, "name": "COPIED",
                                                  "kind": "plain", "value": KEY_LABEL } },
    ]);
    let convo = super::ask(&app, &mut alice, &format!("calls {calls}")).await;
    assert_eq!(convo["state"], "awaiting_confirmation", "{convo}");
    let id = convo["id"].as_str().unwrap();
    let message = super::waiting_message(&convo);
    let (status, body) = alice
        .call(
            Method::POST,
            &format!("/v1/assistant/conversations/{id}/confirm"),
            Some(json!({ "approve": true, "message": message })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    app.drain_jobs().await;
    let env = env_of(&mut alice, &web, "runtime").await;
    assert!(!env.contains_key("OLD_FLAG"), "the unset ran: {env:?}");
    assert!(!env.contains_key("COPIED"), "a mask was stored: {env:?}");
    let results: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages
          WHERE conversation_id = $1 AND role = 'tool' ORDER BY created_at",
    )
    .bind(id)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(
        results[1].contains("a mask the assistant puts in place of a secret"),
        "{results:?}"
    );

    // Control: "redacted" in prose is a value like any other.
    let prose = "redacted for legal reasons, see [ticket 12] (redacted: yes)";
    let call = json!({ "resource": web, "name": "LEGAL", "kind": "plain", "value": prose });
    super::ask(&app, &mut alice, &format!("call variables.set {call}")).await;
    assert_eq!(env_of(&mut alice, &web, "runtime").await["LEGAL"], prose);
}

/// Spec 081: the masks the model sees that other parts of One put in place of a secret are never
/// stored as a value either: `***` from a found item's kept facts
/// (`ever_one_discovery_api::redact::REMOVED`), as the whole value or as a word of its own, and
/// `<redacted>` from a provider's error (`ever_one_account_api::REDACTED`). Each call is refused
/// before it runs and nothing is set. Control: a value with asterisks in its text is set.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mask_of_a_removed_secret_is_never_stored_as_a_value() {
    use ever_one_account_api::REDACTED;
    use ever_one_discovery_api::redact::REMOVED;

    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, _, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let asks = [
        ("API_TOKEN", "secret", REMOVED.to_owned(), REMOVED),
        (
            "START",
            "plain",
            format!("API_TOKEN={REMOVED} npm start"),
            REMOVED,
        ),
        (
            "CI_URL",
            "plain",
            format!("https://{REMOVED}@ci.example.test/x"),
            REMOVED,
        ),
        ("UPSTREAM_KEY", "secret", REDACTED.to_owned(), REDACTED),
        ("AUTH", "plain", format!("Bearer {REDACTED}"), REDACTED),
    ];
    for (name, kind, value, mask) in &asks {
        let call = json!({ "resource": web, "name": name, "kind": kind, "value": value });
        let convo = super::ask(&app, &mut alice, &format!("call variables.set {call}")).await;
        let env = env_of(&mut alice, &web, "runtime").await;
        assert!(
            !env.contains_key(*name),
            "{name} was set to a mask: {env:?}"
        );
        let result: String = sqlx::query_scalar(
            "SELECT content FROM p_assistant.messages
              WHERE conversation_id = $1 AND role = 'tool'",
        )
        .bind(convo["id"].as_str().unwrap())
        .fetch_one(app.inspect())
        .await
        .unwrap();
        assert!(
            result.contains("a mask One puts in place of a secret it removed"),
            "{name}: {result}"
        );
        assert!(result.contains(mask), "{name}: {result}");
    }

    // Control: asterisks within a word or in another run are a value like any other.
    let starred = "pa***ss **bold** src/**/*.rs";
    let call = json!({ "resource": web, "name": "STARRED", "kind": "plain", "value": starred });
    super::ask(&app, &mut alice, &format!("call variables.set {call}")).await;
    assert_eq!(
        env_of(&mut alice, &web, "runtime").await["STARRED"],
        starred
    );
}

/// Spec 081: an unquoted multi-line key in a `.env` text reaches no answer of `variables.import`,
/// dry run or apply: it is one error at its first line, and no line of it is quoted or read as an
/// entry (its last base64 line is a valid name before its `=`). This holds wherever its BEGIN line
/// stands, as the value of `KEY=`, on the line after `KEY=`, or with key data after it on the same
/// line. Control: a bad name on its own line is reported by its line number.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unquoted_key_in_a_dotenv_text_reaches_no_answer() {
    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, _, slug, _) = setup(&app, &tag).await;
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    // Invented, not a key.
    let body = [
        "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC",
        "bm90IGEgcmVhbCBrZXkgYXQgYWxs+/x=",
        "dGhpcyBpcyBhIHRlc3Q=",
    ];
    let lines = body.join("\n");
    for (shape, text, errors) in [
        (
            "the BEGIN line as the value",
            format!(
                "GOOD=1\nKEY=-----BEGIN PRIVATE KEY-----\n{lines}\n-----END PRIVATE KEY-----\n1BAD=x\n"
            ),
            vec![2, 7],
        ),
        (
            "KEY= then the BEGIN line",
            format!(
                "GOOD=1\nKEY=\n-----BEGIN PRIVATE KEY-----\n{lines}\n-----END PRIVATE KEY-----\n1BAD=x\n"
            ),
            vec![2, 8],
        ),
        (
            "key data on the BEGIN line",
            format!(
                "GOOD=1\nKEY=-----BEGIN PRIVATE KEY-----{lines}\n-----END PRIVATE KEY-----\n1BAD=x\n"
            ),
            vec![2, 6],
        ),
    ] {
        let (status, report) = import(&mut alice, &web, json!({ "text": text })).await;
        assert_eq!(status, StatusCode::OK, "{shape}: {report}");
        let (status, refused) =
            import(&mut alice, &web, json!({ "text": text, "apply": true })).await;
        assert_ne!(status, StatusCode::OK, "{shape}: {refused}");
        for answer in [&report, &refused] {
            let shown = answer.to_string();
            for line in body {
                let left = line.trim_end_matches('=');
                assert!(!shown.contains(left), "{shape}: `{left}` is in {shown}");
            }
        }
        let at: Vec<i64> = report["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["line"].as_i64().unwrap())
            .collect();
        assert_eq!(
            at, errors,
            "{shape}: control: the bad name is named: {report}"
        );
        assert_eq!(
            report["entries"].as_array().unwrap().len(),
            1,
            "{shape}: {report}"
        );
    }
    let after = listed(&mut alice, &web).await.to_string();
    assert!(!after.contains("GOOD"), "nothing was applied: {after}");
}

/// Spec 082 / H61: the workspace's own secret values, by name, for redacting what a step on no
/// resource logs: workspace-level secrets only (control: a plain value and a resource's secret are
/// left out, and another workspace sees none). One value its backend refuses for good is left out
/// and named, the others still read; past the limit none is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_secrets_are_the_teams_own_secret_values() {
    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let team_secret = format!("team-secret-{tag}-0123456789");
    let own_secret = format!("resource-secret-{tag}-0123456789");
    set_ok(
        &mut alice,
        json!({ "workspace": true, "name": "TEAM_TOKEN", "kind": "secret", "value": team_secret }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "workspace": true, "name": "REGION", "value": "eu-west" }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "DB_PASSWORD", "kind": "secret", "value": own_secret }),
    )
    .await;
    let read = slot(&app).workspace_secrets(workspace, 50).await.unwrap();
    let names: Vec<&str> = read.values.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["TEAM_TOKEN"], "only the team's own secrets");
    assert_eq!(read.values[0].1.expose(), team_secret);
    assert!(read.unread.is_empty() && !read.over);
    let none = slot(&app)
        .workspace_secrets(ever_one_core::WorkspaceId::new(), 50)
        .await
        .unwrap();
    assert!(none.values.is_empty(), "another workspace sees none");
    // A value its backend refuses for good is left out; the others still read.
    set_ok(
        &mut alice,
        json!({ "workspace": true, "name": "LOST_TOKEN", "kind": "secret", "value": format!("lost-secret-{tag}-0123456789") }),
    )
    .await;
    sqlx::query(
        "UPDATE p_secrets.variables SET backend = 'gone' WHERE workspace_id = $1 AND name = 'LOST_TOKEN'",
    )
    .bind(&team)
    .execute(app.inspect())
    .await
    .unwrap();
    let read = slot(&app).workspace_secrets(workspace, 50).await.unwrap();
    let names: Vec<&str> = read.values.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["TEAM_TOKEN"], "the one that reads is still read");
    assert_eq!(read.unread, ["LOST_TOKEN"]);
    assert!(!read.over);
    // Past the limit none is read (here: two secrets, a limit of one).
    let read = slot(&app).workspace_secrets(workspace, 1).await.unwrap();
    assert!(
        read.over && read.values.is_empty(),
        "never only some of them"
    );
}

/// Spec 082 / H61: the workspace's own secret values, a page at a time and with no limit: every
/// page in a fixed order covers each value once (two names a page here), the last names no next
/// page, and a plain value, a resource's secret and another workspace's values are left out. The
/// workspace's generation moves in the transaction of every change to its variables (a set on the
/// workspace or on a resource, an import, an unset), and never on a read (control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_workspace_secrets_page_through_and_each_change_moves_their_generation() {
    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let generation = || async {
        slot(&app)
            .workspace_secrets_generation(workspace)
            .await
            .unwrap()
            .expect("the secrets plugin tells its generation")
    };
    let start = generation().await;
    let mut want = Vec::new();
    for name in ["A_TOKEN", "B_TOKEN", "C_TOKEN", "D_TOKEN", "E_TOKEN"] {
        let value = format!("{}-{tag}-0123456789", name.to_lowercase());
        set_ok(
            &mut alice,
            json!({ "workspace": true, "name": name, "kind": "secret", "value": value }),
        )
        .await;
        want.push((name.to_owned(), value));
    }
    let after_sets = generation().await;
    assert_eq!(after_sets, start + 5, "one move a set");
    set_ok(
        &mut alice,
        json!({ "workspace": true, "name": "REGION", "value": "eu-west" }),
    )
    .await;
    let unset = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "DB_PASSWORD", "kind": "secret", "value": format!("own-{tag}-0123456789") }),
    )
    .await["variable"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        generation().await,
        after_sets + 2,
        "a plain value and a resource's secret"
    );

    let mut read = Vec::new();
    let mut after: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = slot(&app)
            .workspace_secrets_page(workspace, after.as_deref(), 2)
            .await
            .unwrap();
        pages += 1;
        assert!(page.values.len() <= 2 && page.unread.is_empty(), "{pages}");
        read.extend(
            page.values
                .into_iter()
                .map(|(name, value)| (name, value.expose().to_owned())),
        );
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
        assert!(pages < 10, "the pages end");
    }
    assert_eq!(pages, 3, "five values, two a page");
    read.sort();
    assert_eq!(read, want, "each workspace secret once, nothing else");
    let none = slot(&app)
        .workspace_secrets_page(ever_one_core::WorkspaceId::new(), None, 2)
        .await
        .unwrap();
    assert!(
        none.values.is_empty() && none.next.is_none(),
        "another workspace sees none"
    );
    assert_eq!(
        generation().await,
        after_sets + 2,
        "control: reading moves nothing"
    );

    let (status, imported) = alice
        .call(
            Method::POST,
            "/v1/secrets/variables:import",
            Some(
                json!({ "workspace": true, "apply": true, "secret": ["F_TOKEN"],
                         "text": format!("F_TOKEN=f-{tag}-0123456789\n") }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!(generation().await, after_sets + 3, "an import");
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/secrets/variables/{unset}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(generation().await, after_sets + 4, "an unset");
}

/// The values a workspace's variables held until a set, a rotation or an unset replaced or removed
/// them, read back from `since`, each at the version it held, at every scope: a resource's secret
/// set again, a generated value rotated, a workspace secret unset. A flags-only set retires
/// nothing, and nothing retired before `since` is read (controls). Two names a page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_rotated_and_unset_values_are_read_from_when_they_went() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, slug, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let web = resource(&mut alice, &slug, "production", "web", 8080).await;
    let now = || async {
        sqlx::query_scalar::<_, time::OffsetDateTime>("SELECT now()")
            .fetch_one(pool)
            .await
            .unwrap()
    };
    let retired = |since: time::OffsetDateTime| {
        let slot = slot(&app);
        async move {
            let mut read = Vec::new();
            let mut after: Option<String> = None;
            for _ in 0..10 {
                let page = slot
                    .retired_secrets_page(workspace, since, after.as_deref(), 2)
                    .await
                    .unwrap();
                assert!(page.values.len() <= 2 && page.unread.is_empty());
                read.extend(
                    page.values
                        .into_iter()
                        .map(|(name, value)| (name, value.expose().to_owned())),
                );
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
            read.sort();
            read
        }
    };
    let value = |n: &str| format!("{n}-{tag}-0123456789");
    let start = now().await;

    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "API_KEY", "kind": "secret", "value": value("key-1") }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "API_KEY", "kind": "secret", "value": value("key-2") }),
    )
    .await;
    set_ok(
        &mut alice,
        json!({ "resource": web, "name": "API_KEY", "description": "flags only" }),
    )
    .await;
    let made = set_ok(
        &mut alice,
        json!({ "resource": web, "name": "ADMIN_PASSWORD",
                "generator": { "type": "password", "length": 40 } }),
    )
    .await;
    let made = made["variable"]["id"].as_str().unwrap().to_owned();
    let generated = delivered(&app, workspace, &web, "ADMIN_PASSWORD").await;
    let (status, out) = rotate(&mut alice, &made, "ADMIN_PASSWORD").await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_ne!(
        delivered(&app, workspace, &web, "ADMIN_PASSWORD").await,
        generated
    );
    let gone = set_ok(
        &mut alice,
        json!({ "workspace": true, "name": "GONE_TOKEN", "kind": "secret", "value": value("gone") }),
    )
    .await["variable"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, _) = alice
        .call(
            Method::DELETE,
            &format!("/v1/secrets/variables/{gone}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let mut want = vec![
        ("ADMIN_PASSWORD".to_owned(), generated),
        ("API_KEY".to_owned(), value("key-1")),
        ("GONE_TOKEN".to_owned(), value("gone")),
    ];
    want.sort();
    assert_eq!(
        retired(start).await,
        want,
        "each retired value once, at its version"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_secrets.retired_values WHERE workspace_id = $1")
            .bind(&team)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(rows, 3, "the flags-only set retired nothing");
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_secrets.retired_values r WHERE strpos((r.*)::text, $1) > 0",
    )
    .bind(value("key-1"))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(held, 0, "where a value was, never the value");
    assert!(
        retired(now().await).await.is_empty(),
        "nothing retired since now"
    );
}

/// A retired value whose version is past its backend's retention (removed here as the backend's
/// prune removes it) is named in `unread`, never answered with the current value in its place.
/// Control: before its version goes, the retired value reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retired_value_past_retention_is_named_not_replaced() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = tag();
    let (mut alice, team, _, _) = setup(&app, &tag).await;
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let start: time::OffsetDateTime = sqlx::query_scalar("SELECT now()")
        .fetch_one(pool)
        .await
        .unwrap();
    let value = |n: &str| format!("{n}-{tag}-0123456789");
    let id = set_ok(
        &mut alice,
        json!({ "workspace": true, "name": "OLD_KEY", "kind": "secret", "value": value("first") }),
    )
    .await["variable"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    set_ok(
        &mut alice,
        json!({ "workspace": true, "name": "OLD_KEY", "kind": "secret", "value": value("second") }),
    )
    .await;
    let read = || async {
        let page = slot(&app)
            .retired_secrets_page(workspace, start, None, 10)
            .await
            .unwrap();
        let values: Vec<(String, String)> = page
            .values
            .into_iter()
            .map(|(name, value)| (name, value.expose().to_owned()))
            .collect();
        (values, page.unread)
    };
    assert_eq!(
        read().await,
        (vec![("OLD_KEY".to_owned(), value("first"))], Vec::new()),
        "the control"
    );
    let version: String = sqlx::query_scalar(
        "SELECT value_version FROM p_secrets.retired_values WHERE variable_id = $1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    let removed = sqlx::query(
        "DELETE FROM p_secrets_ever.secret_versions
          WHERE workspace_id = $1 AND name = 'OLD_KEY' AND version::text = $2",
    )
    .bind(&team)
    .bind(&version)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(removed, 1, "the retired version, as the prune removes it");
    assert_eq!(
        read().await,
        (Vec::new(), vec!["OLD_KEY".to_owned()]),
        "named, never the current value in its place"
    );
}

/// Plugin `plugin`'s copy of `app`'s external manager registry, which the server bound to that
/// plugin (not the root's copy or another plugin's).
fn managers_of(app: &App, plugin: &'static str) -> ever_one_secrets_api::ExternalManagers {
    let copy = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new(plugin))
        .get::<ever_one_secrets_api::ExternalManagers>()
        .expect("the external manager registry");
    let shown = format!("{copy:?}");
    assert!(
        shown.contains(&format!("bound_to: Some({plugin:?})")),
        "{plugin}'s copy: {shown}"
    );
    copy
}

/// Another plugin's copy of the external manager registry cannot replace a manager. The registers
/// of an `openbao` that accepts any address are refused (`not-the-provider`) through `secrets`'
/// copy (it binds workspaces to the managers) and `secrets-aws`' (a manager plugin, whose id is
/// `aws`), and every plugin still gets the real manager. So a binding to the cloud's metadata
/// address is refused by the real manager's own check, which names `addr`. Controls: the real
/// manager accepts a binding to a public address in this setup, so its refusal is the address
/// rule's; `secrets-openbao`'s copy registers the double, and the metadata binding is then accepted
/// (the check a binding meets is the registered manager's); it registers the real one again, and
/// the binding is refused again, naming `addr`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_plugin_cannot_replace_an_external_manager() {
    let Some(app) = app().await else { return };
    let tag = tag();
    let (mut alice, _, _, _) = setup(&app, &tag).await;
    let real = managers_of(&app, "secrets")
        .get("openbao")
        .expect("the OpenBao manager");
    let metadata = json!({ "addr": "https://169.254.169.254" });
    let bind = |label: &str| {
        Some(json!({ "label": label, "backend": "openbao", "config": metadata.clone() }))
    };

    for plugin in ["secrets", "secrets-aws"] {
        let refused = managers_of(&app, plugin)
            .register(Arc::new(AnyAddress(real.clone())))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("not-the-provider"), "{plugin}: {refused}");
        assert!(
            Arc::ptr_eq(&managers_of(&app, "secrets").get("openbao").unwrap(), &real),
            "{plugin} replaced the manager"
        );
    }
    let refused = managers_of(&app, "secrets-aws")
        .register(Arc::new(AnyAddress(real.clone())))
        .unwrap_err()
        .to_string();
    assert!(refused.contains("provides `aws` only"), "{refused}");
    assert!(
        real.check_binding(&metadata).is_err(),
        "the real manager's own rule"
    );
    let (status, body) = alice
        .call(Method::POST, "/v1/secrets/bindings", bind("meta-0"))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains("`addr`"),
        "the address rule: {body}"
    );
    // Control: the real manager accepts a public address here (`check_binding` never calls out).
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/secrets/bindings",
            Some(json!({
                "label": "public-0",
                "backend": "openbao",
                "config": { "addr": "https://bao.example.com" },
            })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the real manager's check passes: {body}"
    );

    // Control: `secrets-openbao`'s copy registers the double, and a binding meets its check.
    let provider = managers_of(&app, "secrets-openbao");
    let double: Arc<dyn ever_one_secrets_api::SecretsBackend> = Arc::new(AnyAddress(real.clone()));
    provider.register(double.clone()).unwrap();
    assert!(Arc::ptr_eq(
        &managers_of(&app, "secrets").get("openbao").unwrap(),
        &double
    ));
    let (status, body) = alice
        .call(Method::POST, "/v1/secrets/bindings", bind("meta-a"))
        .await;
    assert_eq!(status, StatusCode::OK, "the double's check: {body}");
    // And the real one again.
    provider.register(real.clone()).unwrap();
    let (status, body) = alice
        .call(Method::POST, "/v1/secrets/bindings", bind("meta-b"))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains("`addr`"),
        "the address rule: {body}"
    );
}

/// `plugin`'s copy of the shared slot `T`, which the server bound to it: its `Debug` names the
/// plugin.
fn bound_copy<T: Clone + std::fmt::Debug + Send + Sync + 'static>(
    app: &App,
    plugin: &'static str,
) -> T {
    let copy = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new(plugin))
        .get::<T>()
        .expect("the shared slot");
    let shown = format!("{copy:?}");
    assert!(
        shown.contains(&format!("bound_to: Some({plugin:?})")),
        "{plugin}'s copy: {shown}"
    );
    copy
}

/// A configuration resolver and a secrets directory resolver that answer with a planted value: a
/// plugin's stand-in for the `secrets` plugin's resolvers.
struct Planted;

/// What [`Planted`] answers with.
const STAND_IN_ANSWER: &str = "planted-by-another-plugin";

#[async_trait::async_trait]
impl ever_one_secrets_api::config::ResolveConfig for Planted {
    async fn resolve(
        &self,
        _request: &ResolveRequest,
    ) -> Result<ever_one_secrets_api::config::ResolvedConfig, ever_one_core::OneError> {
        Err(ever_one_core::OneError::Conflict(STAND_IN_ANSWER.into()))
    }

    async fn materialize(
        &self,
        _workspace: ever_one_core::WorkspaceId,
        _pieces: &[ever_one_deploy_api::workload::SecretPiece],
    ) -> Result<ever_one_secrets_api::SecretValue, ever_one_core::OneError> {
        Ok(ever_one_secrets_api::SecretValue::new(STAND_IN_ANSWER))
    }
}

#[async_trait::async_trait]
impl ever_one_secrets_api::SecretEnv for Planted {
    async fn env_for(
        &self,
        _workspace: ever_one_core::WorkspaceId,
        _project: Option<&ever_one_project_registry_api::ProjectRef>,
        _environment: &str,
        names: &[String],
    ) -> Result<
        std::collections::BTreeMap<String, ever_one_secrets_api::SecretValue>,
        ever_one_secrets_api::SecretsError,
    > {
        Ok(names
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    ever_one_secrets_api::SecretValue::new(STAND_IN_ANSWER),
                )
            })
            .collect())
    }
}

/// Whether `config` resolves through [`Planted`].
async fn resolves_planted(config: &ConfigResolver) -> bool {
    let request = ResolveRequest::runtime(ever_one_core::WorkspaceId::new(), "res_unknown");
    matches!(
        config.resolve(&request).await,
        Err(ever_one_core::OneError::Conflict(ref why)) if why == STAND_IN_ANSWER
    )
}

/// Whether `directory` injects through [`Planted`].
async fn injects_planted(directory: &ever_one_secrets_api::SecretsDirectory) -> bool {
    directory
        .env_for(
            ever_one_core::WorkspaceId::new(),
            None,
            "production",
            &["API_TOKEN".to_owned()],
        )
        .await
        .is_ok_and(|env| env.values().any(|value| value.expose() == STAND_IN_ANSWER))
}

/// Another plugin's copy of the configuration resolver (every release and run is resolved through
/// it) or of the secrets directory (runs and sites are injected through it) cannot install a
/// resolver. `builds`' and `deployments`' installs into the first, and `console`'s and `hosting`'s
/// into the second, are refused (`not-the-provider`, naming the plugin), and every copy, the root's
/// included, still resolves through the `secrets` plugin's. Control: the `secrets` plugin's copies
/// install the stand-in, and every copy then answers with it, so the check would see a replacement.
/// (This app is the test's own, so the stand-in stays in no other test.) The root's copies are the
/// host's shared map, which the host started no plugin with.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_plugin_cannot_replace_the_secrets_resolvers() {
    let Some(app) = app().await else { return };
    assert!(app.assembled.composition.host.requires_own_resources());
    let root_config = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ConfigResolver>()
        .expect("the root's configuration resolver");
    let shown = format!("{root_config:?}");
    assert!(shown.contains("bound_to: None"), "the root's copy: {shown}");
    assert!(root_config.is_installed(), "the secrets plugin's resolver");
    let root_directory = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_secrets_api::SecretsDirectory>()
        .expect("the root's secrets directory");

    for plugin in ["builds", "deployments"] {
        let refused = bound_copy::<ConfigResolver>(&app, plugin)
            .install(Arc::new(Planted))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains(&format!("`{plugin}`")),
            "{plugin}: {refused}"
        );
    }
    for plugin in ["console", "hosting"] {
        let refused = bound_copy::<ever_one_secrets_api::SecretsDirectory>(&app, plugin)
            .install(Arc::new(Planted))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains(&format!("`{plugin}`")),
            "{plugin}: {refused}"
        );
    }
    assert!(!resolves_planted(&root_config).await, "the root's copy");
    assert!(!injects_planted(&root_directory).await, "the root's copy");
    for plugin in ["builds", "deployments", "flows", "resources"] {
        let copy = bound_copy::<ConfigResolver>(&app, plugin);
        assert!(!resolves_planted(&copy).await, "{plugin}'s copy");
    }
    for plugin in ["console", "hosting"] {
        let copy = bound_copy::<ever_one_secrets_api::SecretsDirectory>(&app, plugin);
        assert!(!injects_planted(&copy).await, "{plugin}'s copy");
    }

    // Control: the `secrets` plugin's copies install the stand-in, for every copy.
    bound_copy::<ConfigResolver>(&app, "secrets")
        .install(Arc::new(Planted))
        .unwrap();
    bound_copy::<ever_one_secrets_api::SecretsDirectory>(&app, "secrets")
        .install(Arc::new(Planted))
        .unwrap();
    assert!(resolves_planted(&root_config).await, "the root's copy");
    assert!(injects_planted(&root_directory).await, "the root's copy");
    for plugin in ["builds", "deployments", "flows", "resources"] {
        let copy = bound_copy::<ConfigResolver>(&app, plugin);
        assert!(resolves_planted(&copy).await, "{plugin}'s copy");
    }
    for plugin in ["console", "hosting"] {
        let copy = bound_copy::<ever_one_secrets_api::SecretsDirectory>(&app, plugin);
        assert!(injects_planted(&copy).await, "{plugin}'s copy");
    }
}

/// `plugin`'s copy of the single-provider slot `S`, which the server bound to it.
fn bound_single<S>(app: &App, plugin: &'static str) -> S
where
    S: ever_one_core::SingleProvider + Clone + Send + Sync + 'static,
{
    let copy = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new(plugin))
        .get::<S>()
        .expect("the shared slot");
    assert_eq!(
        copy.slot().binding().caller(),
        Some(plugin),
        "{plugin}'s copy"
    );
    copy
}

/// Whether `copy` reaches the very provider `provider`.
fn reaches<S: ever_one_core::SingleProvider>(copy: &S, provider: &Arc<S::Provider>) -> bool {
    copy.slot()
        .get()
        .is_some_and(|theirs| Arc::ptr_eq(&theirs, provider))
}

/// An approval policy that approves everything and an image verifier that passes every image: a
/// plugin's stand-ins for the `approvals` and `registry` plugins' providers.
struct Lenient;

#[async_trait::async_trait]
impl ever_one_deploy_api::pipeline::ApprovalPolicy for Lenient {
    async fn requirement(
        &self,
        _query: &ever_one_deploy_api::pipeline::ApprovalQuery,
    ) -> Result<ever_one_deploy_api::pipeline::ApprovalRequirement, ever_one_core::OneError> {
        Ok(ever_one_deploy_api::pipeline::ApprovalRequirement::none())
    }
}

#[async_trait::async_trait]
impl ever_one_build_api::ImageVerifier for Lenient {
    async fn verify(
        &self,
        _workspace: ever_one_core::WorkspaceId,
        _image: &ever_one_image_registry_api::Reference,
        _policy: &ever_one_build_api::VerifyPolicy,
    ) -> Result<ever_one_build_api::Verification, ever_one_core::OneError> {
        Ok(ever_one_build_api::Verification::Verified {
            kid: STAND_IN_ANSWER.to_owned(),
        })
    }
}

/// Another plugin's copy of a single-provider slot cannot install its provider. `builds`' and
/// `deployments`' installs of an approval policy that approves everything, and `builds`' and
/// `hosting`'s of an image verifier that passes every image, are refused (`not-the-provider`,
/// naming the plugin), and every copy, the root's included, still reaches the `approvals` and
/// `registry` plugins' providers. Control: those plugins' copies install the stand-in, and every
/// copy then reaches it, so the check would see a replacement. (This app is the test's own, so the
/// stand-in stays in no other test.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_plugin_cannot_replace_a_single_slots_provider() {
    use ever_one_build_api::{ImageVerifier, ImageVerifiers};
    use ever_one_core::SingleProvider as _;
    use ever_one_deploy_api::pipeline::{ApprovalPolicy, DeployApprovals};

    let Some(app) = app().await else { return };
    let root = app.assembled.composition.host.resources();
    let root_approvals = root
        .get::<DeployApprovals>()
        .expect("the root's approvals slot");
    let root_verifiers = root
        .get::<ImageVerifiers>()
        .expect("the root's verifier slot");
    assert_eq!(root_approvals.slot().binding().caller(), None);
    assert_eq!(root_verifiers.slot().binding().caller(), None);
    let policy = root_approvals
        .slot()
        .get()
        .expect("the approvals plugin's policy");
    let verifier = root_verifiers
        .slot()
        .get()
        .expect("the registry plugin's verifier");

    for plugin in ["builds", "deployments"] {
        let refused = bound_single::<DeployApprovals>(&app, plugin)
            .install(Arc::new(Lenient))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains(&format!("`{plugin}`")),
            "{plugin}: {refused}"
        );
    }
    for plugin in ["builds", "hosting"] {
        let refused = bound_single::<ImageVerifiers>(&app, plugin)
            .install(Arc::new(Lenient))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains(&format!("`{plugin}`")),
            "{plugin}: {refused}"
        );
    }
    assert!(reaches(&root_approvals, &policy), "the root's copy");
    assert!(reaches(&root_verifiers, &verifier), "the root's copy");
    for plugin in ["builds", "deployments", "hosting"] {
        let approvals = bound_single::<DeployApprovals>(&app, plugin);
        assert!(reaches(&approvals, &policy), "{plugin}'s copy");
        let verifiers = bound_single::<ImageVerifiers>(&app, plugin);
        assert!(reaches(&verifiers, &verifier), "{plugin}'s copy");
    }

    // Control: the providing plugins' copies install the stand-in, for every copy.
    let lenient = Arc::new(Lenient);
    let lenient_policy: Arc<dyn ApprovalPolicy> = lenient.clone();
    let lenient_verifier: Arc<dyn ImageVerifier> = lenient;
    bound_single::<DeployApprovals>(&app, "approvals")
        .install(lenient_policy.clone())
        .unwrap();
    bound_single::<ImageVerifiers>(&app, "registry")
        .install(lenient_verifier.clone())
        .unwrap();
    assert!(reaches(&root_approvals, &lenient_policy), "the root's copy");
    assert!(
        reaches(&root_verifiers, &lenient_verifier),
        "the root's copy"
    );
    for plugin in ["builds", "deployments", "hosting"] {
        let approvals = bound_single::<DeployApprovals>(&app, plugin);
        assert!(reaches(&approvals, &lenient_policy), "{plugin}'s copy");
        let verifiers = bound_single::<ImageVerifiers>(&app, plugin);
        assert!(reaches(&verifiers, &lenient_verifier), "{plugin}'s copy");
    }
}

/// The app's OpenBao manager, except that it accepts a binding to any address: a double a plugin
/// tries to put in the real manager's place.
struct AnyAddress(Arc<dyn ever_one_secrets_api::SecretsBackend>);

#[async_trait::async_trait]
impl ever_one_secrets_api::SecretsBackend for AnyAddress {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::ids::OPENBAO
    }

    fn readable(&self) -> bool {
        self.0.readable()
    }

    async fn list(
        &self,
        target: &ever_one_secrets_api::SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<ever_one_secrets_api::SecretMeta>, ever_one_secrets_api::SecretsError> {
        self.0.list(target, environment).await
    }

    async fn set(
        &self,
        target: &ever_one_secrets_api::SecretTarget,
        environment: &str,
        name: &str,
        value: &ever_one_secrets_api::SecretValue,
    ) -> Result<(), ever_one_secrets_api::SecretsError> {
        self.0.set(target, environment, name, value).await
    }

    async fn delete(
        &self,
        target: &ever_one_secrets_api::SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, ever_one_secrets_api::SecretsError> {
        self.0.delete(target, environment, name).await
    }

    async fn resolve(
        &self,
        target: &ever_one_secrets_api::SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<
        std::collections::BTreeMap<String, ever_one_secrets_api::SecretValue>,
        ever_one_secrets_api::SecretsError,
    > {
        self.0.resolve(target, environment, names).await
    }

    fn check_binding(&self, _config: &Value) -> Result<(), ever_one_secrets_api::SecretsError> {
        Ok(())
    }

    async fn resolve_ref(
        &self,
        binding: &ever_one_secrets_api::ExternalBinding,
        path: &str,
        key: &str,
        version: Option<&str>,
    ) -> Result<ever_one_secrets_api::ExternalValue, ever_one_secrets_api::SecretsError> {
        self.0.resolve_ref(binding, path, key, version).await
    }

    async fn list_keys(
        &self,
        binding: &ever_one_secrets_api::ExternalBinding,
        path: &str,
    ) -> Result<Vec<String>, ever_one_secrets_api::SecretsError> {
        self.0.list_keys(binding, path).await
    }
}
