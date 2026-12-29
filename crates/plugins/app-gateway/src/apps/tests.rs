//! The publisher's choices without a database, and its rows and documents with one (a transaction
//! that is rolled back, the tables too).

use ever_app_spec::{Right, hash_rights};
use ever_one_app_gateway_api::policy::{Access, AppSignIn, AppUpstream, DefaultAccess};
use ever_one_app_gateway_api::{AppRef, AppRoute, AppState, Published};
use ever_one_core::WorkspaceId;
use serde_json::{Value, json};
use sqlx::{Connection as _, PgConnection};
use time::OffsetDateTime;

use super::{InForce, publish_in, settle, told_in, withdraw_in};
use crate::keys::Signing;
use crate::testing::{Memory, database, gateway_of, tables};

fn now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_797_811_200).unwrap()
}

fn public_api() -> Right {
    serde_json::from_value(json!({ "kind": "public_route", "name": "/api/*" })).unwrap()
}

fn route(workspace: WorkspaceId, app: &str, target: &str, host: &str) -> AppRoute {
    AppRoute {
        app: AppRef {
            workspace,
            app: app.into(),
            environment: "production".into(),
        },
        target: target.into(),
        resource: None,
        host: host.into(),
        upstream: AppUpstream::Inner("notes.inner.test".into()),
        access: Access::default(),
        rights: Vec::new(),
        sign_in: AppSignIn::default(),
        closed_paths: Vec::new(),
        check_paths: vec!["/healthz".into()],
    }
}

fn access(value: &Access) -> Value {
    serde_json::to_value(value).unwrap()
}

/// What is in force and what waits: all of a route whose rights were agreed to; for one that asks
/// for more, the old access and rights (or, for a new app, nobody without a grant), and the wider
/// rights proposed, whatever approval comes with it until H69.
#[test]
fn wider_rights_wait_and_the_old_access_stays() {
    let workspace = WorkspaceId::new();
    let simple = route(workspace, "app_notes", "tgt_1", "notes.apps.example.com");
    let (in_force, waiting) = settle(&simple, None, None).unwrap();
    assert_eq!(in_force.access, access(&Access::default()));
    assert_eq!(in_force.hash, Some(hash_rights(&[])));
    assert!(waiting.is_none());

    let mut wider = simple.clone();
    wider.rights = vec![public_api()];
    wider.access.roles = vec!["editor".into()];
    let waiting_hash = hash_rights(&[public_api()]);
    for approval in [None, Some(waiting_hash.as_str())] {
        // A new app: nobody without a grant meanwhile.
        let (in_force, waiting) = settle(&wider, None, approval).unwrap();
        let invited = Access {
            default: DefaultAccess::Invited,
            ..Access::default()
        };
        assert_eq!(in_force.access, access(&invited));
        assert_eq!((in_force.rights, in_force.hash), (json!([]), None));
        let (waits, answer) = waiting.expect("the wider rights wait");
        let Published::Proposed {
            rights,
            wider: said,
        } = answer
        else {
            panic!("{answer:?}")
        };
        assert_eq!(rights, waiting_hash);
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(waits["hash"], json!(waiting_hash));
        assert_eq!(waits["rights"], json!([public_api()]));
        // An app that was given less: what it was given stays.
        let before = InForce {
            access: access(&Access::default()),
            rights: json!([]),
            hash: Some(hash_rights(&[])),
        };
        let (in_force, waiting) = settle(&wider, Some(before.clone()), approval).unwrap();
        assert_eq!(in_force, before);
        assert!(waiting.is_some());
    }

    // What was given already: all in force.
    let mut given = wider.clone();
    given.access.default = DefaultAccess::Public;
    let before = InForce {
        access: access(&Access::default()),
        rights: json!([public_api()]),
        hash: Some(waiting_hash.clone()),
    };
    let (in_force, waiting) = settle(&given, Some(before), None).unwrap();
    assert_eq!(in_force.access, access(&given.access));
    assert!(waiting.is_none());
    // A row whose rights are not the contract's is refused.
    let wrong = InForce {
        access: json!({}),
        rights: json!("everything"),
        hash: Some("h".into()),
    };
    assert!(settle(&wider, Some(wrong), None).is_err());
}

async fn version(conn: &mut PgConnection, gateway: &str) -> i64 {
    sqlx::query_scalar("SELECT policy_version FROM p_app_gateway.gateways WHERE id = $1")
        .bind(gateway)
        .fetch_one(&mut *conn)
        .await
        .unwrap()
}

/// Publishing at a gateway: each change signs its next document; wider rights wait with the old
/// access in force; a host is one app's; a target without a gateway is not found.
#[tokio::test]
async fn publishing_signs_the_next_document_and_wider_rights_wait() {
    let Some(mut conn) = database().await else {
        return;
    };
    let mut tx = conn.begin().await.unwrap();
    tables(&mut tx).await;
    let workspace = WorkspaceId::new();
    let gateway = gateway_of(&mut tx, workspace, "tgt_1").await;
    let backend = Memory::default();
    let signing = Signing::new(&backend, None);
    let notes = route(workspace, "app_notes", "tgt_1", "notes.apps.example.com");
    let published = publish_in(&mut tx, &signing, &notes, None, now()).await;
    assert_eq!(published.unwrap(), Published::Accepted { version: 1 });
    // What the change signed, for the programs it starts.
    assert_eq!(signing.signed(), [(gateway.clone(), 1)]);

    let mut wider = notes.clone();
    wider.rights = vec![public_api()];
    wider.access.roles = vec!["editor".into()];
    wider.check_paths = vec!["/ready".into()];
    let published = publish_in(&mut tx, &signing, &wider, Some("anything"), now()).await;
    let published = published.unwrap();
    assert!(
        matches!(published, Published::Proposed { .. }),
        "{published:?}"
    );
    assert_eq!(version(&mut tx, &gateway).await, 2, "the rest is in force");
    let (kept, checks, proposed): (Value, Value, Value) = sqlx::query_as(
        "SELECT access, check_paths, proposed FROM p_app_gateway.apps
         WHERE gateway_id = $1 AND app_id = 'app_notes'",
    )
    .bind(&gateway)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(kept, access(&Access::default()));
    assert_eq!(checks, json!(["/ready"]));
    assert_eq!(proposed["hash"], json!(hash_rights(&[public_api()])));

    // Another app on that host: refused, and nothing signed.
    let other = route(workspace, "app_wiki", "tgt_1", "notes.apps.example.com");
    let refused = publish_in(&mut tx, &signing, &other, None, now()).await;
    assert!(
        matches!(refused, Ok(Published::Refused { .. })),
        "{refused:?}"
    );
    assert_eq!(version(&mut tx, &gateway).await, 2);
    // No gateway on that target.
    let nowhere = route(workspace, "app_wiki", "tgt_9", "wiki.apps.example.com");
    assert!(
        publish_in(&mut tx, &signing, &nowhere, None, now())
            .await
            .is_err()
    );
    // The documents are written as this installation's.
    let owner = crate::owner::of(&mut tx).await.unwrap();
    assert!(owner.starts_with(crate::owner::PREFIX), "{owner}");
    tx.rollback().await.unwrap();
}

/// Told, withdrawn and moved: a change signs again, the same again signs nothing; a withdrawn
/// app's host is kept for it; an app published on another target leaves its old gateway and
/// takes along what it was given.
#[tokio::test]
async fn told_withdrawn_and_moved_apps_sign_again() {
    let Some(mut conn) = database().await else {
        return;
    };
    let mut tx = conn.begin().await.unwrap();
    tables(&mut tx).await;
    let workspace = WorkspaceId::new();
    let gateway = gateway_of(&mut tx, workspace, "tgt_1").await;
    let backend = Memory::default();
    let signing = Signing::new(&backend, None);
    let notes = route(workspace, "app_notes", "tgt_1", "notes.apps.example.com");
    publish_in(&mut tx, &signing, &notes, None, now())
        .await
        .unwrap();
    let app = notes.app.clone();
    for (state, signed) in [
        (AppState::Paused, 2),
        (AppState::Paused, 2),
        (AppState::Ready, 3),
    ] {
        told_in(&mut tx, &signing, &app, state, now())
            .await
            .unwrap();
        assert_eq!(version(&mut tx, &gateway).await, signed, "{state:?}");
    }
    for _ in 0..2 {
        withdraw_in(&mut tx, &signing, &app, 30, now())
            .await
            .unwrap();
        assert_eq!(version(&mut tx, &gateway).await, 4);
    }
    let kept: bool = sqlx::query_scalar(
        "SELECT keep_until > now() + interval '29 days' FROM p_app_gateway.apps
         WHERE gateway_id = $1 AND app_id = 'app_notes' AND closed_at IS NOT NULL",
    )
    .bind(&gateway)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert!(kept);
    let other = route(workspace, "app_wiki", "tgt_1", "notes.apps.example.com");
    let refused = publish_in(&mut tx, &signing, &other, None, now()).await;
    assert!(
        matches!(refused, Ok(Published::Refused { .. })),
        "{refused:?}"
    );

    // On another target: open there, closed here (its host free at once), both signed again.
    let elsewhere = gateway_of(&mut tx, workspace, "tgt_2").await;
    publish_in(&mut tx, &signing, &notes, None, now())
        .await
        .unwrap();
    let mut moved = notes.clone();
    moved.target = "tgt_2".into();
    let published = publish_in(&mut tx, &signing, &moved, None, now()).await;
    assert_eq!(published.unwrap(), Published::Accepted { version: 1 });
    assert_eq!(version(&mut tx, &gateway).await, 6);
    let open: Vec<String> = sqlx::query_scalar(
        "SELECT gateway_id FROM p_app_gateway.apps
         WHERE app_id = 'app_notes' AND closed_at IS NULL",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert_eq!(open, [elsewhere]);
    let freed = publish_in(&mut tx, &signing, &other, None, now()).await;
    assert!(matches!(freed, Ok(Published::Accepted { .. })), "{freed:?}");
    tx.rollback().await.unwrap();
}
