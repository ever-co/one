use super::*;
use ever_one_app_gateway_api::LocalChange;
use serde_json::json;

fn row(number: u64, effect: Effect) -> Entry {
    Entry {
        change: LocalChange {
            number,
            id: format!("lch_{number:024x}"),
        },
        who: "per_local".into(),
        at: 1_798_500_000_000,
        effect,
    }
}

fn batch(workspace: WorkspaceId, gateway: &str, entries: Vec<Entry>) -> Batch {
    Batch {
        gateway: gateway.into(),
        workspace: format!("wks_{workspace}"),
        after: None,
        entries,
    }
}

fn remove(number: u64) -> Entry {
    row(
        number,
        Effect::Remove {
            person: "per_removed".into(),
        },
    )
}

fn close(number: u64, environment: &str) -> Entry {
    row(
        number,
        Effect::Close {
            app: "app_notes".into(),
            environment: environment.into(),
        },
    )
}

#[test]
fn rejects_ambiguous_types_gaps_and_private_values() {
    let gateway = "gtw_one";
    let workspace = WorkspaceId::new();
    let good = batch(workspace, gateway, vec![remove(1), close(2, "production")]);
    assert!(good.valid_for(gateway));
    assert!(!good.valid_for("gtw_another"));
    assert!(!batch(workspace, gateway, vec![remove(2)]).valid_for(gateway));
    let mut invalid = good.clone();
    invalid.entries[1]
        .change
        .id
        .clone_from(&good.entries[0].change.id);
    assert!(!invalid.valid_for(gateway));
    let mut doc = serde_json::to_value(good).unwrap();
    doc["entries"][0]["effect"]["person"] = json!("per_ada@example.org");
    assert!(
        !serde_json::from_value::<Batch>(doc.clone())
            .unwrap()
            .valid_for(gateway)
    );
    doc["entries"][0]["effect"]["extra"] = json!("unsupported");
    assert!(serde_json::from_value::<Batch>(doc).is_err());
}

use crate::keys::Signing;
use crate::publish::sign_next;
use crate::testing::{Memory, database, gateway_of, tables};
use ever_one_core::WorkspaceId;
use ever_one_crypto::es256::{Es256PublicKey, Es256Signer};
use time::OffsetDateTime;

async fn rotate(conn: &mut PgConnection, gateway: &str) -> String {
    let (_, signer) = Es256Signer::generate().unwrap();
    let kid = signer.public().thumbprint();
    sqlx::query("UPDATE p_app_gateway.gateways SET control_key_jwk = $2 WHERE id = $1")
        .bind(gateway)
        .bind(signer.public().jwk(&kid))
        .execute(&mut *conn)
        .await
        .unwrap();
    kid
}

async fn setup(conn: &mut PgConnection, workspace: WorkspaceId) -> (String, String) {
    tables(conn).await;
    let gateway = gateway_of(conn, workspace, "tgt_local").await;
    for env in ["production", "staging"] {
        sqlx::query(
            "INSERT INTO p_app_gateway.apps
             (gateway_id, app_id, environment, host, route, access, sign_in)
             VALUES ($1, 'app_notes', $2, $3, $4, '{}', '{}')",
        )
        .bind(&gateway)
        .bind(env)
        .bind(format!("{env}.example.org"))
        .bind(json!({ "port": if env == "production" { 3000 } else { 3001 } }))
        .execute(&mut *conn)
        .await
        .unwrap();
    }
    let key = rotate(conn, &gateway).await;
    (gateway, key)
}

async fn count(conn: &mut PgConnection, gateway: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM p_app_gateway.local_changes WHERE gateway_id = $1")
        .bind(gateway)
        .fetch_one(&mut *conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn only_consistent_ordered_batches_from_the_current_enrollment_survive() {
    let Some(mut conn) = database().await else {
        return;
    };
    let mut tx = conn.begin().await.unwrap();
    let workspace = WorkspaceId::new();
    let (gateway, key) = setup(&mut tx, workspace).await;
    let wrong = batch(WorkspaceId::new(), &gateway, vec![remove(1)]);
    assert_eq!(
        receive(&mut tx, &key, &wrong).await.unwrap(),
        Delivery::Conflict
    );
    let mut two = batch(workspace, &gateway, vec![remove(1), close(2, "unknown")]);
    let other = rotate(&mut tx, &gateway).await;
    assert_eq!(
        receive(&mut tx, &key, &two).await.unwrap(),
        Delivery::Conflict
    );
    // The second row names no app. Even the valid first one must roll back.
    assert_eq!(
        receive(&mut tx, &other, &two).await.unwrap(),
        Delivery::Conflict
    );
    assert_eq!(count(&mut tx, &gateway).await, 0);
    two.entries[1] = close(2, "production");
    assert_eq!(
        receive(&mut tx, &key, &two).await.unwrap(),
        Delivery::Conflict
    );
    for _ in 0..2 {
        assert_eq!(
            receive(&mut tx, &other, &two).await.unwrap(),
            Delivery::Stored
        );
    }
    let mut changed = two.clone();
    changed.entries[1].at += 1;
    assert_eq!(
        receive(&mut tx, &other, &changed).await.unwrap(),
        Delivery::Conflict
    );
    changed.entries[1] = close(2, "staging");
    assert_eq!(
        receive(&mut tx, &other, &changed).await.unwrap(),
        Delivery::Conflict
    );
    changed.entries[1].change.id = remove(99).change.id;
    assert_eq!(
        receive(&mut tx, &other, &changed).await.unwrap(),
        Delivery::Conflict
    );
    let mut tail = batch(workspace, &gateway, vec![remove(3)]);
    let mut anchor = two.entries[1].change.clone();
    anchor.id = remove(98).change.id;
    tail.after = Some(anchor);
    assert_eq!(
        receive(&mut tx, &other, &tail).await.unwrap(),
        Delivery::Conflict
    );
    tail.after = Some(two.entries[1].change.clone());
    tail.entries[0].change.id = remove(1).change.id;
    assert_eq!(
        receive(&mut tx, &other, &tail).await.unwrap(),
        Delivery::Conflict
    );
    assert_eq!(count(&mut tx, &gateway).await, 2);
    tail.entries[0] = remove(3);
    assert_eq!(
        receive(&mut tx, &other, &tail).await.unwrap(),
        Delivery::Stored
    );
    assert_eq!(count(&mut tx, &gateway).await, 3);
    sqlx::query("UPDATE p_app_gateway.gateways SET removed_at = now() WHERE id = $1")
        .bind(&gateway)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        receive(&mut tx, &other, &tail).await.unwrap(),
        Delivery::Conflict
    );
    tx.rollback().await.unwrap();
}

fn now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_797_811_200).unwrap()
}

// Read exactly what the gateway would receive, including the signature,
// digests and pinned identities. No inspection of pre-signing structs.
async fn issued(
    conn: &mut PgConnection,
    signing: &Signing<'_>,
    workspace: WorkspaceId,
    gateway: &str,
) -> ever_app_policy::PolicyDocument {
    let signed = sign_next(conn, signing, gateway, "cp_1", now())
        .await
        .unwrap();
    let public: Value = sqlx::query_scalar(
        "SELECT public_jwk FROM p_app_gateway.policy_keys
         WHERE workspace_id = $1 AND state = 'signing'",
    )
    .bind(workspace.to_string())
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    let head = ever_app_policy::SignedHead {
        head: &signed.head,
        signature: &signed.signature,
        next_signature: None,
    };
    let expected = ever_app_policy::PolicyExpected {
        gateway,
        workspace: &format!("wks_{workspace}"),
        owner: "cp_1",
        key: public.as_object().unwrap(),
        newer_than: 0,
    };
    let read = ever_app_policy::read_policy(
        head,
        |digest| {
            signed
                .parts
                .iter()
                .find(|p| p.digest == digest)
                .map(|p| p.bytes.clone())
        },
        expected,
        |key, signature, text| {
            Es256PublicKey::from_jwk(&Value::Object(key.clone()))
                .is_some_and(|key| key.verifies(text, signature))
        },
        None,
    )
    .unwrap();
    read.policy.document().clone()
}

#[tokio::test]
async fn only_signed_incorporation_advances_the_marker_and_holds_survive_reissue() {
    use ever_app_policy::PolicyState;
    let Some(mut conn) = database().await else {
        return;
    };
    let mut tx = conn.begin().await.unwrap();
    let workspace = WorkspaceId::new();
    let (gateway, key) = setup(&mut tx, workspace).await;
    let backend = Memory::default();
    let signing = Signing::new(&backend, None);
    let person = "per_held".to_owned();
    let changes = batch(
        workspace,
        &gateway,
        vec![
            row(
                1,
                Effect::Pause {
                    person: person.clone(),
                },
            ),
            close(2, "production"),
            row(
                3,
                Effect::Resume {
                    person: person.clone(),
                },
            ),
            row(4, Effect::EndSessions { person }),
            remove(5),
        ],
    );
    // Reports, even perfectly shaped ones, are purely observational.
    let forged = json!({"gateway":gateway, "number":1, "changes":changes.entries});
    super::super::report_in(&mut tx, &gateway, 1, &forged)
        .await
        .unwrap();
    let before = issued(&mut tx, &signing, workspace, &gateway).await;
    assert!(before.local_seen.is_none() && before.people.is_empty());
    assert_eq!(
        receive(&mut tx, &key, &changes).await.unwrap(),
        Delivery::Stored
    );
    let version: i64 =
        sqlx::query_scalar("SELECT policy_version FROM p_app_gateway.gateways WHERE id=$1")
            .bind(&gateway)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(version, 1); // No publication on receipt.
    for _ in 0..2 {
        let doc = issued(&mut tx, &signing, workspace, &gateway).await;
        let marker = doc.local_seen.unwrap();
        assert_eq!(marker.number, 2);
        assert_eq!(marker.id, changes.entries[1].change.id);
        assert_eq!(doc.apps[0].environment, "production");
        assert_eq!(doc.apps[0].state, Some(PolicyState::Off));
        assert_eq!(doc.apps[1].environment, "staging");
        assert_eq!(doc.apps[1].state, None);
        assert!(doc.people.iter().all(|p| p.groups.is_empty()));
        assert!(
            doc.people
                .iter()
                .any(|p| p.id == "per_held" && p.status == "paused")
        );
        assert!(
            doc.people
                .iter()
                .any(|p| p.id == "per_removed" && p.status == "removed")
        );
        // A later deployment and control key rotation cannot restore access.
        sqlx::query(
            "UPDATE p_app_gateway.apps SET told_state = 'ready'
                     WHERE gateway_id = $1 AND environment = 'production'",
        )
        .bind(&gateway)
        .execute(&mut *tx)
        .await
        .unwrap();
        rotate(&mut tx, &gateway).await;
    }
    let unrelated = gateway_of(&mut tx, workspace, "tgt_elsewhere").await;
    let other = issued(&mut tx, &signing, workspace, &unrelated).await;
    assert!(other.people.is_empty() && other.local_seen.is_none());
    sqlx::query("UPDATE p_app_gateway.gateways SET removed_at = now() WHERE id = $1")
        .bind(&gateway)
        .execute(&mut *tx)
        .await
        .unwrap();
    let new = gateway_of(&mut tx, workspace, "tgt_local").await;
    assert!(
        sign_next(&mut tx, &signing, &new, "cp_1", now())
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn an_unrepresentable_first_action_blocks_ack_even_across_batches() {
    let Some(mut conn) = database().await else {
        return;
    };
    let mut tx = conn.begin().await.unwrap();
    let workspace = WorkspaceId::new();
    let (gateway, key) = setup(&mut tx, workspace).await;
    let backend = Memory::default();
    let signing = Signing::new(&backend, None);
    let first = row(
        1,
        Effect::EndSessions {
            person: "per_local_user".into(),
        },
    );
    let head = batch(workspace, &gateway, vec![first.clone()]);
    assert_eq!(
        receive(&mut tx, &key, &head).await.unwrap(),
        Delivery::Stored
    );
    let mut tail = batch(workspace, &gateway, vec![remove(2)]);
    tail.after = Some(first.change);
    assert_eq!(
        receive(&mut tx, &key, &tail).await.unwrap(),
        Delivery::Stored
    );
    let doc = issued(&mut tx, &signing, workspace, &gateway).await;
    assert!(doc.local_seen.is_none());
    assert_eq!(doc.people[0].status, "removed");
    // A normal update cannot rewrite the history or discard a hold.
    let mut attempted = tx.begin().await.unwrap();
    let error = sqlx::query(
        "UPDATE p_app_gateway.local_changes SET entry = '{}' WHERE gateway_id=$1 AND number=1",
    )
    .bind(&gateway)
    .execute(&mut *attempted)
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    attempted.rollback().await.unwrap();
    // If a damaged restore contains an unreadable action the publisher
    // must stop rather than skip it and sign a guessed replacement.
    sqlx::query(
        "INSERT INTO p_app_gateway.local_changes
         (gateway_id, workspace_id, target_id, number, change_id, control_kid, entry)
         SELECT gateway_id, workspace_id, target_id, 3, 'unreadable', control_kid, '{}'
         FROM p_app_gateway.local_changes WHERE gateway_id=$1 AND number=1",
    )
    .bind(&gateway)
    .execute(&mut *tx)
    .await
    .unwrap();
    assert!(
        sign_next(&mut tx, &signing, &gateway, "cp_1", now())
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn an_absent_app_cannot_be_acknowledged_and_cannot_reopen_on_return() {
    let Some(mut conn) = database().await else {
        return;
    };
    let mut tx = conn.begin().await.unwrap();
    let workspace = WorkspaceId::new();
    let (gateway, key) = setup(&mut tx, workspace).await;
    let backend = Memory::default();
    let signing = Signing::new(&backend, None);
    let changes = batch(workspace, &gateway, vec![close(1, "production")]);
    assert_eq!(
        receive(&mut tx, &key, &changes).await.unwrap(),
        Delivery::Stored
    );
    sqlx::query(
        "UPDATE p_app_gateway.apps SET closed_at = now()
                 WHERE gateway_id=$1 AND environment='production'",
    )
    .bind(&gateway)
    .execute(&mut *tx)
    .await
    .unwrap();
    let doc = issued(&mut tx, &signing, workspace, &gateway).await;
    assert!(doc.local_seen.is_none());
    assert_eq!(doc.apps.len(), 1);
    sqlx::query(
        "UPDATE p_app_gateway.apps SET closed_at = NULL
                 WHERE gateway_id=$1 AND environment='production'",
    )
    .bind(&gateway)
    .execute(&mut *tx)
    .await
    .unwrap();
    let doc = issued(&mut tx, &signing, workspace, &gateway).await;
    assert_eq!(doc.local_seen.unwrap().id, changes.entries[0].change.id);
    assert_eq!(doc.apps[0].state, Some(ever_app_policy::PolicyState::Off));
    tx.rollback().await.unwrap();
}
