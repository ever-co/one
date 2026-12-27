//! Spec 036 / H15 on the assembled app: destinations through `backup-fake` (decisions 5-7), the
//! workspace's backup key (decision 16) and the backups-first gate's prover (decision 22).

use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_backup_api::{BackupProofs, ProofLevel, ProofSubject, Proven};
use serde_json::{Value, json};

use super::{Client, app, unique};

async fn act(client: &mut Client, action: &str, input: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/actions/{action}"),
            Some(json!({ "input": input })),
        )
        .await
}

async fn team(client: &mut Client, tag: &str) {
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Backups {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
}

fn fake(name: &str, access_key: &str, secret: &str) -> Value {
    json!({
        "name": name,
        "provider": "fake",
        "credentials": { "access_key": access_key, "secret_key": secret }
    })
}

/// A destination is kept only after its check passes; its credentials are sealed and never shown;
/// a check later records its health; another team neither sees nor checks it; a removed one
/// forgets its credentials. A workspace cannot name a directory on Ever One's disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_destination_is_checked_before_it_is_kept_and_its_credentials_stay_sealed() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();
    let mut alice = app.sign_in(&unique("bk-alice")).await;
    team(&mut alice, &tag).await;

    let (status, presets) = act(&mut alice, "backups.destinations.presets", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{presets}");
    let s3 = presets["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "s3")
        .unwrap_or_else(|| panic!("{presets}"));
    assert!(
        s3["presets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "custom")
    );

    // One's own disk is the operator's; credentials the destination refuses keep nothing.
    let (status, body) = act(
        &mut alice,
        "backups.destinations.add",
        json!({ "name": "Disk", "provider": "fs", "endpoint": "/tmp" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = act(
        &mut alice,
        "backups.destinations.add",
        fake("Refused", "denied", "x"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains("destination-check-failed"),
        "{body}"
    );

    let secret = format!("bk-secret-{tag}");
    let (status, added) = act(
        &mut alice,
        "backups.destinations.add",
        fake("Main", "ak", &secret),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    assert_eq!(added["health"], "healthy", "{added}");
    assert!(!added.to_string().contains(&secret));
    let id = added["id"].as_str().unwrap().to_owned();
    let sealed: String =
        sqlx::query_scalar("SELECT credentials_sealed FROM p_backups.destinations WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!sealed.contains(&secret), "the credentials are sealed");
    let (status, refused) = act(
        &mut alice,
        "backups.destinations.add",
        fake("main", "ak", &secret),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a name is one destination: {refused}"
    );

    // A check records health: the bucket refusing, then answering again.
    let store = ever_one_plugin_backup_fake::shared().destination(&id);
    store.refuse(true);
    let (status, failing) = act(
        &mut alice,
        "backups.destinations.check",
        json!({ "id": id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{failing}");
    assert_eq!(failing["health"], "failing", "{failing}");
    assert!(
        failing["last_error"]
            .as_str()
            .is_some_and(|e| e.contains("refused"))
    );
    store.refuse(false);
    let (_, healthy) = act(
        &mut alice,
        "backups.destinations.check",
        json!({ "id": id }),
    )
    .await;
    assert_eq!(healthy["health"], "healthy", "{healthy}");

    // Another team sees nothing of it.
    let mut bob = app.sign_in(&unique("bk-bob")).await;
    team(&mut bob, &format!("{tag}b")).await;
    let (_, theirs) = act(&mut bob, "backups.destinations.list", json!({})).await;
    assert_eq!(theirs["destinations"], json!([]), "{theirs}");
    let (status, _) = act(&mut bob, "backups.destinations.check", json!({ "id": id })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, listed) = act(&mut alice, "backups.destinations.list", json!({})).await;
    assert_eq!(
        listed["destinations"].as_array().unwrap().len(),
        1,
        "{listed}"
    );
    assert!(!listed.to_string().contains(&secret));
    let (status, removed) = act(
        &mut alice,
        "backups.destinations.remove",
        json!({ "id": id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    let kept: Option<String> =
        sqlx::query_scalar("SELECT credentials_sealed FROM p_backups.destinations WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(kept, None, "a removed destination forgets its credentials");
    let (_, listed) = act(&mut alice, "backups.destinations.list", json!({})).await;
    assert_eq!(listed["destinations"], json!([]), "{listed}");
}

/// A workspace's key is made on first use in mode `ever`, its identity sealed; a rotation to
/// `dual` adds the customer's recipient and retires the old key; `customer` keeps only theirs and
/// holds no identity; a bad recipient is refused. Each rotation is audited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_key_is_made_sealed_and_rotates_through_its_modes() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();
    let mut alice = app.sign_in(&unique("bk-keys")).await;
    team(&mut alice, &tag).await;

    let (status, keys) = act(&mut alice, "backups.keys.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{keys}");
    let first = &keys["keys"][0];
    assert_eq!(
        (first["mode"].as_str(), first["state"].as_str()),
        (Some("ever"), Some("active"))
    );
    assert_eq!(first["recipients"].as_array().unwrap().len(), 1);
    let first_id = first["id"].as_str().unwrap().to_owned();
    let sealed: Option<String> =
        sqlx::query_scalar("SELECT identity_sealed FROM p_backups.keys WHERE id = $1")
            .bind(&first_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(
        sealed.is_some_and(|s| !s.contains("AGE-SECRET-KEY")),
        "the identity is sealed"
    );

    let theirs = ever_one_workspace_export::generate().recipient;
    let (status, bad) = act(
        &mut alice,
        "backups.keys.rotate",
        json!({ "mode": "dual", "recipient": "age1notarecipient" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    let (status, dual) = act(
        &mut alice,
        "backups.keys.rotate",
        json!({ "mode": "dual", "recipient": theirs }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dual}");
    assert_eq!(dual["recipients"].as_array().unwrap().len(), 2, "{dual}");
    assert_eq!(dual["recipients"][1], json!(theirs));
    let (status, customer) = act(
        &mut alice,
        "backups.keys.rotate",
        json!({ "mode": "customer" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{customer}");
    assert_eq!(
        customer["recipients"],
        json!([theirs]),
        "the customer's recipient stays"
    );
    let customer_identity: Option<String> =
        sqlx::query_scalar("SELECT identity_sealed FROM p_backups.keys WHERE id = $1")
            .bind(customer["id"].as_str().unwrap())
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        customer_identity, None,
        "One holds no identity of a customer key"
    );

    let (_, keys) = act(&mut alice, "backups.keys.list", json!({})).await;
    let key_states: Vec<&str> = keys["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["state"].as_str().unwrap())
        .collect();
    assert_eq!(key_states, ["active", "retired", "retired"], "{keys}");
    let rotated = vec![
        dual["id"].as_str().unwrap().to_owned(),
        customer["id"].as_str().unwrap().to_owned(),
    ];
    let rotations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'backups.key_rotated' AND target = ANY($1)",
    )
    .bind(&rotated)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(rotations, 2);
}

/// Decision 22 on the catalogue: a subject with a recent verified backup and a restore proven
/// this week is proven, naming the backup; one with only an old backup, or none, needs one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gate_proves_a_recent_backup_with_a_proven_restore_and_nothing_else() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let proofs = app
        .assembled
        .composition
        .host
        .resources()
        .get::<BackupProofs>()
        .expect("the gate's slot");
    let insert =
        |id: String, subject: String, status: &'static str, age_h: i64, proven_h: Option<i64>| {
            sqlx::query(
                "INSERT INTO p_backups.backups
               (id, workspace_id, subject_kind, subject_id, subject, trigger, status,
                destination_id, started_at, restore_verified_at)
             VALUES ($1, NULL, 'database', $2, '{}', 'manual', $3, 'bkd_x',
                     now() - make_interval(hours => $4::int),
                     now() - make_interval(hours => $5::int))",
            )
            .bind(id)
            .bind(subject)
            .bind(status)
            .bind(i32::try_from(age_h).unwrap())
            .bind(proven_h.map(|h| i32::try_from(h).unwrap()))
            .execute(pool)
        };
    let proven = format!("res_proven_{tag}");
    let stale = format!("res_stale_{tag}");
    insert(
        format!("bk_a_{tag}"),
        proven.clone(),
        "restore-verified",
        3,
        Some(30),
    )
    .await
    .unwrap();
    insert(format!("bk_b_{tag}"), proven.clone(), "failed", 1, None)
        .await
        .unwrap();
    insert(
        format!("bk_c_{tag}"),
        stale.clone(),
        "restore-verified",
        40,
        Some(40),
    )
    .await
    .unwrap();
    let subject = |id: &str| ProofSubject {
        workspace: None,
        kind: "database".into(),
        id: id.to_owned(),
    };
    let day = Duration::from_hours(24);
    match proofs.prove(&subject(&proven), day).await.unwrap() {
        Proven::Proof(p) => {
            assert_eq!(
                p.backup_id,
                format!("bk_a_{tag}"),
                "a failed run never counts"
            );
            assert_eq!(p.level, ProofLevel::Restore);
        }
        other @ Proven::NeedsBackup { .. } => panic!("{other:?}"),
    }
    assert!(matches!(
        proofs.prove(&subject(&stale), day).await.unwrap(),
        Proven::NeedsBackup { .. }
    ));
    assert!(matches!(
        proofs
            .prove(&subject(&format!("res_none_{tag}")), day)
            .await
            .unwrap(),
        Proven::NeedsBackup { .. }
    ));
}
