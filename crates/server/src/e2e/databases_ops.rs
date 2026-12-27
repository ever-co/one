//! Spec 035 / H14 on the fake target and the fake engine: a database's rollout that succeeds runs
//! its bootstrap and role ops in its process through the target's `exec`, each op's passwords on
//! standard input; an op that fails, echoing what it read, fails the program with its output
//! redacted, and the password is nowhere: not in the program's state or steps, not in any event,
//! not in what the API answers.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_secrets_api::{SecretTarget, SecretsBackends};
use serde_json::{Value, json};

use super::{App, Client, app_with, unique};

const URL: &str = "http://localhost:8973";

async fn app() -> Option<App> {
    app_with(
        URL,
        json!({ "databases": { "enabled": true }, "db-fake": { "enabled": true } }),
    )
    .await
}

/// A team, an app project and the team's own fake target; (client, project slug, team id,
/// target id).
pub(super) async fn setup(app: &App, tag: &str) -> (Client, String, String, String) {
    let mut alice = app.sign_in(&unique("dbops")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Database ops {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("dbops-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": format!("ops-{tag}"), "config": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    (
        alice,
        project["slug"].as_str().unwrap().to_owned(),
        team["id"].as_str().unwrap().to_owned(),
        target["id"].as_str().unwrap().to_owned(),
    )
}

/// Places a fake database `name` with `spec` on `target`, rolls it out, and runs the bootstrap
/// its success starts; the database and the program's row (`id`, `status`).
pub(super) async fn rolled_out(
    app: &App,
    alice: &mut Client,
    slug: &str,
    name: &str,
    spec: Value,
    target: &str,
) -> (Value, String, String) {
    let (status, db) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "database",
                         "name": name, "spec": spec, "placement": { "target": target } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{db}");
    let id = db["id"].as_str().unwrap().to_owned();
    app.drain_consumer("databases.credentials").await;
    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": id })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let deployment = started["deployment"]["id"].as_str().unwrap().to_owned();
    let rollout = started["program"].as_str().unwrap().to_owned();
    let mut ready = false;
    for _ in 0..super::looks(250) {
        app.drive_program(&rollout).await;
        let (_, row) = alice
            .call(Method::GET, &format!("/v1/deployments/{deployment}"), None)
            .await;
        match row["status"].as_str() {
            Some("ready") => {
                ready = true;
                break;
            }
            Some("error" | "canceled") => panic!("the rollout ended: {row}"),
            _ => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
    assert!(ready, "the rollout of `{name}` is ready");
    let pool = app.assembled.state.pool.clone();
    let mut program = None;
    for _ in 0..super::looks(250) {
        app.drain_consumer("databases.bootstrap").await;
        program = sqlx::query_scalar::<_, String>(
            "SELECT id FROM one_program WHERE kind = 'databases.bootstrap' AND subject = $1
              ORDER BY id DESC LIMIT 1",
        )
        .bind(&id)
        .fetch_optional(&pool)
        .await
        .unwrap();
        if program.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let program = program.expect("a succeeded rollout starts the bootstrap");
    let mut status = String::new();
    for _ in 0..super::looks(250) {
        app.drive_program(&program).await;
        status = sqlx::query_scalar("SELECT status FROM one_program WHERE id = $1")
            .bind(&program)
            .fetch_one(&pool)
            .await
            .unwrap();
        if matches!(status.as_str(), "succeeded" | "failed") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    (db, program, status)
}

/// The bootstrap runs on a node target, and a failed op's password is nowhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: a bootstrap that runs, one that fails, and every record searched"
)]
async fn a_databases_ops_run_in_its_process_and_a_failed_ones_password_is_nowhere() {
    let Some(app) = app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug, team, target) = setup(&app, &tag).await;

    // ── the control: every op runs (the fake's `cat`), and the program succeeds ──
    let (_, _, status) = rolled_out(
        &app,
        &mut alice,
        &slug,
        "okdb",
        json!({ "engine": "fake" }),
        &target,
    )
    .await;
    assert_eq!(status, "succeeded");

    // ── an op that reads a password fails, echoing what it read (the fake's `fail`) ──
    let (db, program, status) = rolled_out(
        &app,
        &mut alice,
        &slug,
        "faildb",
        json!({ "engine": "fake", "params": { "fake_ops": "fail" } }),
        &target,
    )
    .await;
    assert_eq!(status, "failed");
    // The password the failed op read: the monitoring login's (decision 28).
    let backends = app
        .assembled
        .composition
        .host
        .resources()
        .get::<SecretsBackends>()
        .unwrap();
    let slot = SecretTarget {
        workspace: team.parse().unwrap(),
        project: None,
        actor: None,
        slot: Some(format!(
            "db_{}.production.faildb",
            db["project_id"].as_str().unwrap()
        )),
    };
    let held = backends
        .get("ever")
        .unwrap()
        .resolve(&slot, "_", &["MONITOR".to_owned()])
        .await
        .unwrap();
    let password = held["MONITOR"].expose().to_owned();
    assert_eq!(password.len(), 40, "a password's shape");

    let pool = app.assembled.state.pool.clone();
    let row: Value = sqlx::query_scalar("SELECT to_jsonb(p) FROM one_program p WHERE id = $1")
        .bind(&program)
        .fetch_one(&pool)
        .await
        .unwrap();
    let text = row.to_string();
    assert!(
        text.contains("[redacted]") && text.contains("exited 1"),
        "the failure says what it was, redacted"
    );
    assert!(
        !text.contains(&password),
        "the program's row holds no password"
    );
    for (what, sql) in [
        (
            "the program's steps",
            "SELECT count(*) FROM one_program_event e WHERE e.program_id = $2 AND to_jsonb(e)::text LIKE '%' || $1 || '%'",
        ),
        (
            "an event",
            "SELECT count(*) FROM one_outbox o WHERE to_jsonb(o)::text LIKE '%' || $1 || '%' AND $2 <> ''",
        ),
    ] {
        let found: i64 = sqlx::query_scalar(sql)
            .bind(&password)
            .bind(&program)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(found, 0, "{what} holds the password");
    }
    for path in [
        format!("/v1/programs/{program}"),
        format!("/v1/programs/{program}/events"),
    ] {
        let (status, body) = alice.call(Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert!(
            !body.to_string().contains(&password),
            "{path} answers the password"
        );
    }
}

/// Decision 20 and A-H14-16 on the fake target: a person's temporary login joins the `ro` role
/// (`app` only with `write`), its password is answered once, is no app password and is in no record
/// (the audit names the login only), and once its TTL passes the revoke program drops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: a login made, every record searched, its TTL ended"
)]
async fn a_temporary_login_is_shown_once_read_only_audited_and_dropped() {
    let Some(app) = app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug, team, target) = setup(&app, &tag).await;
    let spec = json!({ "engine": "fake",
                       "roles": [{ "name": "app", "kind": "app" }, { "name": "ro", "kind": "ro" }] });
    let (db, _, status) = rolled_out(&app, &mut alice, &slug, "tmpdb", spec, &target).await;
    assert_eq!(status, "succeeded");
    let id = db["id"].as_str().unwrap().to_owned();

    let (status, made) = alice
        .call(
            Method::POST,
            "/v1/actions/databases.ephemeral_credential",
            Some(json!({ "input": { "database": id, "ttl_seconds": 1 } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let login = made["login"].as_str().unwrap().to_owned();
    let password = made["password"].as_str().unwrap().to_owned();
    assert!(login.starts_with("tmp_"), "{made}");
    assert_eq!(password.len(), 40);
    assert_eq!(made["role"], "ro", "read-only without `write`");
    assert!(
        made["url"].as_str().is_some_and(|u| u.contains(&login)),
        "{made}"
    );

    // Never an app password.
    let backends = app
        .assembled
        .composition
        .host
        .resources()
        .get::<SecretsBackends>()
        .unwrap();
    let slot = SecretTarget {
        workspace: team.parse().unwrap(),
        project: None,
        actor: None,
        slot: Some(format!(
            "db_{}.production.tmpdb",
            db["project_id"].as_str().unwrap()
        )),
    };
    let held = backends
        .get("ever")
        .unwrap()
        .resolve(&slot, "_", &["TMPDB_APP_PASSWORD".to_owned()])
        .await
        .unwrap();
    assert!(
        held.get("TMPDB_APP_PASSWORD")
            .is_some_and(|v| v.expose() != password),
        "an app password is there, and it is not the login's"
    );

    // Audited by its login; the password is in no record. Read through the inspection pool: in
    // the role modes the core runtime cannot read `one_audit`.
    let pool = app.inspect().clone();
    let audited: Value = sqlx::query_scalar(
        "SELECT to_jsonb(a) FROM one_audit a WHERE a.action = 'databases.ephemeral_credential'
           AND a.target = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(format!("resource:{id}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(audited.to_string().contains(&login), "{audited}");
    for (what, sql) in [
        (
            "the audit",
            "SELECT count(*) FROM one_audit a WHERE to_jsonb(a)::text LIKE '%' || $1 || '%'",
        ),
        (
            "an event",
            "SELECT count(*) FROM one_outbox o WHERE to_jsonb(o)::text LIKE '%' || $1 || '%'",
        ),
        (
            "a program",
            "SELECT count(*) FROM one_program p WHERE to_jsonb(p)::text LIKE '%' || $1 || '%'",
        ),
    ] {
        let found: i64 = sqlx::query_scalar(sql)
            .bind(&password)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(found, 0, "{what} holds the login's password");
    }

    // Its TTL passes: the revoke program drops it.
    let revoke: String = sqlx::query_scalar(
        "SELECT id FROM one_program WHERE kind = 'databases.ephemeral_revoke' AND subject = $1
          ORDER BY id DESC LIMIT 1",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut ended = String::new();
    for _ in 0..super::looks(250) {
        app.drive_program(&revoke).await;
        ended = sqlx::query_scalar("SELECT status FROM one_program WHERE id = $1")
            .bind(&revoke)
            .fetch_one(&pool)
            .await
            .unwrap();
        if matches!(ended.as_str(), "succeeded" | "failed") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        ended, "succeeded",
        "the login is dropped once its TTL passes"
    );

    // A database without an `ro` role has no read-only login to give, and says so.
    let (plain, _, _) = rolled_out(
        &app,
        &mut alice,
        &slug,
        "plaindb",
        json!({ "engine": "fake" }),
        &target,
    )
    .await;
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/actions/databases.ephemeral_credential",
            Some(json!({ "input": { "database": plain["id"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("`ro` role"), "{refused}");
}

/// Spec 035 / H14 (the `ConfigDrift` slot): an app whose `DATABASE_URL` is a database's `url`
/// output reads the database's stored URL through a reference without a version, so it is what the
/// URL's address reaches (its replicas hold the value they started with); another value reaches
/// nothing, and nothing is pinned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: a database, an app reading it, and the slot asked"
)]
async fn a_stored_value_reaches_the_running_resources_that_read_it() {
    use ever_one_deploy_api::workload::SecretAddress;
    use ever_one_secrets_api::drift::ConfigDrift;

    let Some(app) = app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug, team, target) = setup(&app, &tag).await;
    let (db, _, status) = rolled_out(
        &app,
        &mut alice,
        &slug,
        "rotdb",
        json!({ "engine": "fake" }),
        &target,
    )
    .await;
    assert_eq!(status, "succeeded");
    let workspace: ever_one_core::WorkspaceId = team.parse().unwrap();
    let slot = SecretTarget {
        workspace,
        project: None,
        actor: None,
        slot: Some(format!(
            "db_{}.production.rotdb",
            db["project_id"].as_str().unwrap()
        )),
    };
    let url = SecretAddress {
        backend: "ever".into(),
        address: slot.address("_", "ROTDB_APP_URL"),
        version: None,
    };
    let drift = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ConfigDrift>()
        .unwrap();
    assert!(drift.is_installed(), "the secrets plugin fills the slot");

    // An app reading the URL, rolled out on the same target.
    let digest = format!("sha256:{}", "a".repeat(64));
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": slug, "environment": "production", "kind": "app", "name": "web",
                         "spec": { "image": format!("ghcr.io/acme/web@{digest}"),
                                   "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }] },
                         "placement": { "target": target } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    let (status, set) = alice
        .call(
            Method::POST,
            "/v1/secrets/variables",
            Some(json!({ "resource": web, "name": "DATABASE_URL", "value": "${{ rotdb.url }}" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    // Not running yet: the value reaches nothing.
    assert_eq!(
        drift.changed_by(workspace, &url).await.unwrap(),
        ever_one_secrets_api::drift::DriftedBy::default()
    );
    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": web })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let rollout = started["program"].as_str().unwrap().to_owned();
    let deployment = started["deployment"]["id"].as_str().unwrap().to_owned();
    let mut ready = false;
    for _ in 0..super::looks(250) {
        app.drive_program(&rollout).await;
        let (_, row) = alice
            .call(Method::GET, &format!("/v1/deployments/{deployment}"), None)
            .await;
        if row["status"] == "ready" {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(ready, "the app runs");

    let reached = drift.changed_by(workspace, &url).await.unwrap();
    assert_eq!(reached.changed, std::slice::from_ref(&web), "{reached:?}");
    assert!(reached.pinned.is_empty(), "{reached:?}");
    // Another value of the database reaches nothing (the control).
    let other = SecretAddress {
        address: slot.address("_", "ROTDB_OWNER_URL"),
        ..url.clone()
    };
    assert_eq!(
        drift.changed_by(workspace, &other).await.unwrap(),
        ever_one_secrets_api::drift::DriftedBy::default()
    );
}
