//! Spec 036 / H15 (decisions 11-13, 18) on the assembled app: a fake database on the fake target,
//! backed up to the in-repo S3 double through `backup-s3`. The dump is an H19 system run that
//! `deploy-fake` carries out with the helper's fake dump, for real: part URLs, packing and
//! encryption, the upload, One's completion and its full verification.
//!
//! A database named `refuse-login` fails its dump with a message that repeats the password (as a
//! careless client might): the run fails and the password is nowhere One keeps or answers.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_provisioner_mocks::s3::{S3Config, S3Mock};
use ever_one_secrets_api::{SecretTarget, SecretsBackends};
use serde_json::{Value, json};

use super::databases_ops::{rolled_out, setup};
use super::{App, Client, app_with};

const URL: &str = "http://localhost:8974";
const BUCKET: &str = "ever-one-archive-test";

async fn act(client: &mut Client, action: &str, input: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/actions/{action}"),
            Some(json!({ "input": input })),
        )
        .await
}

/// Runs `backups.run` for `backup` to its end; its status.
async fn run_to_end(app: &App, subject: &str) -> (String, String) {
    let pool = app.inspect().clone();
    let program: String = sqlx::query_scalar(
        "SELECT id FROM one_program WHERE kind = 'backups.run' AND subject = $1
          ORDER BY id DESC LIMIT 1",
    )
    .bind(format!("backup:{subject}"))
    .fetch_one(&pool)
    .await
    .unwrap();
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
    (program, status)
}

/// A database's dump runs on its own target, reaches the bucket only as ciphertext, and is
/// verified by One in full; a failed dump keeps no password anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: a backup that is verified, one that fails, and every record searched"
)]
async fn a_databases_dump_is_verified_and_a_failed_ones_password_is_nowhere() {
    let Some(app) = app_with(
        URL,
        json!({ "databases": { "enabled": true }, "db-fake": { "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let pool = app.inspect().clone();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();
    let (mut alice, slug, team, target) = setup(&app, &tag).await;
    let s3 = S3Mock::spawn(S3Config::default()).await.unwrap();
    let (access, secret, region) = s3.credentials();
    let (status, destination) = act(
        &mut alice,
        "backups.destinations.add",
        json!({ "name": "Bucket", "provider": "s3", "endpoint": s3.base_url, "region": region,
                "bucket": BUCKET, "prefix": format!("t{tag}"), "path_style": true,
                "credentials": { "access_key": access, "secret_key": secret } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{destination}");
    let destination = destination["id"].as_str().unwrap().to_owned();

    // ── a dump that runs: verified ──
    let (db, _, ready) = rolled_out(
        &app,
        &mut alice,
        &slug,
        "okdb",
        json!({ "engine": "fake" }),
        &target,
    )
    .await;
    assert_eq!(ready, "succeeded", "the database is up");
    let subject = db["id"].as_str().unwrap().to_owned();
    let (status, started) = act(
        &mut alice,
        "backups.run-now",
        json!({ "subject": subject, "destination": destination }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let backup = started["backup"].as_str().unwrap().to_owned();
    let (_, status) = run_to_end(&app, &subject).await;
    let row: Value =
        sqlx::query_scalar("SELECT to_jsonb(b) FROM p_backups.backups b WHERE id = $1")
            .bind(&backup)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "succeeded", "{row}");
    assert_eq!(row["status"], "verified", "{row}");
    let key = row["object_key"].as_str().unwrap().to_owned();
    let object = s3
        .object(BUCKET, &format!("t{tag}/{key}"))
        .unwrap_or_else(|| panic!("the object at t{tag}/{key}"));
    assert_eq!(
        Some(object.len() as u64),
        row["bytes_cipher"].as_u64(),
        "{row}"
    );
    let text = String::from_utf8_lossy(&object);
    assert!(
        !text.contains("fake_rows") && !text.contains("CREATE TABLE"),
        "the bucket holds no plaintext SQL"
    );
    assert_eq!(s3.open_uploads(), 0, "the upload was completed");

    // ── a dump whose client repeats the password: failed, the password nowhere ──
    let (db, _, ready) = rolled_out(
        &app,
        &mut alice,
        &slug,
        "refuse-login",
        json!({ "engine": "fake" }),
        &target,
    )
    .await;
    assert_eq!(ready, "succeeded");
    let subject = db["id"].as_str().unwrap().to_owned();
    let (status, started) = act(
        &mut alice,
        "backups.run-now",
        json!({ "subject": subject, "destination": destination }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let backup = started["backup"].as_str().unwrap().to_owned();
    let (program, status) = run_to_end(&app, &subject).await;
    assert_eq!(status, "failed");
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
            "db_{}.production.refuse-login",
            db["project_id"].as_str().unwrap()
        )),
    };
    let held = backends
        .get("ever")
        .unwrap()
        .resolve(&slot, "_", &["ADMIN".to_owned()])
        .await
        .unwrap();
    let password = held["ADMIN"].expose().to_owned();
    assert_eq!(password.len(), 40, "a password's shape");
    let row: Value =
        sqlx::query_scalar("SELECT to_jsonb(b) FROM p_backups.backups b WHERE id = $1")
            .bind(&backup)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row["status"], "failed", "{row}");
    let error = row["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("[redacted]") && error.contains("password authentication failed"),
        "the failure says what it was, redacted: {error}"
    );
    for (what, sql) in [
        (
            "the backup's row",
            "SELECT count(*) FROM p_backups.backups b WHERE to_jsonb(b)::text LIKE '%' || $1 || '%' AND $2 <> ''",
        ),
        (
            "the program's row",
            "SELECT count(*) FROM one_program p WHERE p.id = $2 AND to_jsonb(p)::text LIKE '%' || $1 || '%'",
        ),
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
