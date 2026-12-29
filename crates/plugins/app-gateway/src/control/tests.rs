//! The link's answers from the tables (a transaction that is rolled back, the tables too).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_one_app_gateway_api::Reported;
use ever_one_app_gateway_api::policy::{Access, AppSignIn, AppUpstream};
use ever_one_app_gateway_api::{AppRef, AppRoute};
use ever_one_core::WorkspaceId;
use ever_one_crypto::es256::Es256Signer;
use serde_json::{Value, json};
use sqlx::{Connection as _, PgConnection};
use time::OffsetDateTime;

use super::{MISSES_MOST, Misses, key_of, newest_after, part_of, report_in};
use crate::keys::Signing;
use crate::testing::{Memory, database, gateway_of, tables};

fn route(workspace: WorkspaceId) -> AppRoute {
    AppRoute {
        app: AppRef {
            workspace,
            app: "app_notes".into(),
            environment: "production".into(),
        },
        target: "tgt_1".into(),
        resource: None,
        host: "notes.apps.example.com".into(),
        upstream: AppUpstream::Inner("notes.inner.test".into()),
        access: Access::default(),
        rights: Vec::new(),
        sign_in: AppSignIn::default(),
        closed_paths: Vec::new(),
        check_paths: Vec::new(),
    }
}

async fn confirmed(conn: &mut PgConnection, gateway: &str) -> (i64, Value, i64) {
    sqlx::query_as(
        "SELECT g.confirmed_version, g.report,
                (SELECT count(*) FROM p_app_gateway.policies AS p
                 WHERE p.gateway_id = g.id AND p.confirmed_at IS NOT NULL)
         FROM p_app_gateway.gateways AS g WHERE g.id = $1",
    )
    .bind(gateway)
    .fetch_one(&mut *conn)
    .await
    .unwrap()
}

/// The control key by its thumbprint; the newest document above a version, and its parts; each
/// report's number once within a day, the newest report kept and the version it names confirmed.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one gateway's link from the key to the report, each answer checked against the tables"
)]
async fn the_link_is_answered_from_the_tables() {
    let Some(mut conn) = database().await else {
        return;
    };
    let mut tx = conn.begin().await.unwrap();
    tables(&mut tx).await;
    let workspace = WorkspaceId::new();
    let gateway = gateway_of(&mut tx, workspace, "tgt_1").await;
    let backend = Memory::default();
    let signing = Signing::new(&backend, None);
    let now = OffsetDateTime::from_unix_timestamp(1_797_811_200).unwrap();

    // The control key: by its thumbprint only.
    let (_, signer) = Es256Signer::generate().unwrap();
    let thumbprint = signer.public().thumbprint();
    sqlx::query("UPDATE p_app_gateway.gateways SET control_key_jwk = $2 WHERE id = $1")
        .bind(&gateway)
        .bind(signer.public().jwk(&thumbprint))
        .execute(&mut *tx)
        .await
        .unwrap();
    let key = key_of(&mut tx, &gateway, &thumbprint).await.unwrap();
    assert_eq!(
        key.and_then(|jwk| jwk.get("crv").cloned()),
        Some(json!("P-256"))
    );
    assert!(
        key_of(&mut tx, &gateway, "another")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        key_of(&mut tx, "gtw_none", &thumbprint)
            .await
            .unwrap()
            .is_none()
    );

    // The newest document above a version, as the gateway is offered it, and its parts.
    assert!(newest_after(&mut tx, &gateway, 0).await.unwrap().is_none());
    let notes = route(workspace);
    crate::apps::publish_in(&mut tx, &signing, &notes, None, now)
        .await
        .unwrap();
    crate::apps::told_in(
        &mut tx,
        &signing,
        &notes.app,
        ever_one_app_gateway_api::AppState::Ready,
        now,
    )
    .await
    .unwrap();
    let (head, signature, kept): (Vec<u8>, Vec<u8>, Vec<String>) = sqlx::query_as(
        "SELECT p.head, p.signature,
                ARRAY(SELECT digest FROM p_app_gateway.policy_parts WHERE gateway_id = $1)
         FROM p_app_gateway.policies AS p WHERE p.gateway_id = $1 AND p.version = 2",
    )
    .bind(&gateway)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let offered = newest_after(&mut tx, &gateway, 0).await.unwrap().unwrap();
    assert_eq!(offered["head"], json!(URL_SAFE_NO_PAD.encode(&head)));
    assert_eq!(
        offered["signature"],
        json!(URL_SAFE_NO_PAD.encode(&signature))
    );
    assert!(newest_after(&mut tx, &gateway, 2).await.unwrap().is_none());
    assert!(!kept.is_empty(), "the documents come in parts");
    for digest in &kept {
        assert!(part_of(&mut tx, &gateway, digest).await.unwrap().is_some());
    }
    assert!(
        part_of(&mut tx, &gateway, "sha256:none")
            .await
            .unwrap()
            .is_none()
    );

    // Reports: each number once; the newest kept; the version in force confirmed.
    let report = |number: u64, stored: u64| {
        let policy = json!({ "stored": stored });
        json!({ "gateway": gateway, "number": number, "policy": policy })
    };
    let first = report(5, 1);
    assert_eq!(
        report_in(&mut tx, &gateway, 5, &first).await.unwrap(),
        Reported::Taken
    );
    assert_eq!(
        report_in(&mut tx, &gateway, 5, &first).await.unwrap(),
        Reported::Seen
    );
    let earlier = report(4, 2);
    assert_eq!(
        report_in(&mut tx, &gateway, 4, &earlier).await.unwrap(),
        Reported::Taken
    );
    assert_eq!(confirmed(&mut tx, &gateway).await, (2, first.clone(), 2));
    // A number seen more than a day ago counts again.
    sqlx::query(
        "UPDATE p_app_gateway.reports_seen SET seen_at = now() - interval '25 hours'
         WHERE gateway_id = $1 AND number = 5",
    )
    .bind(&gateway)
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        report_in(&mut tx, &gateway, 5, &first).await.unwrap(),
        Reported::Taken
    );
    tx.rollback().await.unwrap();
}

/// A key that is no gateway's is remembered, by gateway and thumbprint, and at most
/// [`MISSES_MOST`] of them.
#[test]
fn keys_that_are_no_gateways_are_remembered_a_while() {
    let misses = Misses::default();
    assert!(!misses.knows("gtw_1", "k1"));
    misses.note("gtw_1", "k1");
    assert!(misses.knows("gtw_1", "k1"));
    assert!(!misses.knows("gtw_2", "k1"));
    assert!(!misses.knows("gtw_1", "k2"));
    for n in 0..=MISSES_MOST {
        misses.note("gtw_9", &format!("k{n}"));
    }
    let kept = misses.0.lock().unwrap().len();
    assert_eq!(kept, MISSES_MOST);
}

#[tokio::test]
async fn stale_or_unready_enrollment_cannot_dispatch_or_accept_a_private_check() {
    use super::probe_allowed;
    let Some(mut conn) = database().await else {
        return;
    };
    let mut tx = conn.begin().await.unwrap();
    tables(&mut tx).await;
    let workspace = WorkspaceId::new();
    let gateway = gateway_of(&mut tx, workspace, "tgt_local").await;
    let (_, signer) = Es256Signer::generate().unwrap();
    let key = signer.public().thumbprint();
    let program = format!("sha256:{}", "a".repeat(64));
    let another = format!("sha256:{}", "b".repeat(64));
    sqlx::query(
        "UPDATE p_app_gateway.gateways SET control_key_jwk=$2, policy_version=3 WHERE id=$1",
    )
    .bind(&gateway)
    .bind(signer.public().jwk(&key))
    .execute(&mut *tx)
    .await
    .unwrap();
    // A server gateway can also live in a cluster without a node row.
    assert!(
        probe_allowed(&mut tx, &gateway, &key, &program, 3)
            .await
            .unwrap()
    );
    for stale in [0, 2, 4, u64::MAX] {
        assert!(
            !probe_allowed(&mut tx, &gateway, &key, &program, stale)
                .await
                .unwrap()
        );
    }
    assert!(
        !probe_allowed(&mut tx, &gateway, "rotated", &program, 3)
            .await
            .unwrap()
    );
    sqlx::query("INSERT INTO p_app_gateway.node_installations
        (gateway_id,workspace_id,target_id,home_host,owner,digest,policy_kid,control_kid,initial_version,installed_at)
        VALUES ($1,$2,'tgt_local','apps.example.org','cp_test',$3,'pin',$4,1,now())")
        .bind(&gateway).bind(workspace.to_string()).bind(&program).bind(&key)
        .execute(&mut *tx).await.unwrap();
    assert!(
        !probe_allowed(&mut tx, &gateway, &key, &program, 3)
            .await
            .unwrap()
    );
    sqlx::query("UPDATE p_app_gateway.node_installations SET ready=true WHERE gateway_id=$1")
        .bind(&gateway)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        probe_allowed(&mut tx, &gateway, &key, &program, 3)
            .await
            .unwrap()
    );
    let forged =
        json!({"number":1,"gateway":gateway,"program":{"digest":another},"policy":{"stored":4}});
    report_in(&mut tx, &gateway, 1, &forged).await.unwrap();
    assert!(
        !probe_allowed(&mut tx, &gateway, &key, &another, 3)
            .await
            .unwrap()
    );
    assert!(
        !probe_allowed(&mut tx, &gateway, &key, &program, 4)
            .await
            .unwrap()
    );
    sqlx::query("UPDATE p_app_gateway.gateways SET removed_at=now() WHERE id=$1")
        .bind(&gateway)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        !probe_allowed(&mut tx, &gateway, &key, &program, 3)
            .await
            .unwrap()
    );
    tx.rollback().await.unwrap();
}
