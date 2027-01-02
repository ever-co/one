//! Spec 034 / H13: the `volumes` plugin's `volume` kind replaces the provisional one while the
//! plugin is on, and the provisional one is back when it is off (the remove-a-plugin test).

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::{App, Client, app_with, unique};

const URL: &str = "http://localhost:8971";

/// A signed-in owner of a fresh team with an app project; its slug.
async fn owner(app: &App, tag: &str) -> (Client, String) {
    let mut alice = app.sign_in(&unique("volumes")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Volumes {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("vol-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    (alice, project["slug"].as_str().unwrap().to_owned())
}

async fn volume_kind(client: &mut Client) -> Value {
    let (status, kinds) = client.call(Method::GET, "/v1/resources/kinds", None).await;
    assert_eq!(status, StatusCode::OK, "{kinds}");
    kinds
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["id"] == "volume")
        .cloned()
        .unwrap_or_else(|| panic!("{kinds}"))
}

async fn create(client: &mut Client, slug: &str, name: &str, spec: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "volume",
                         "name": name, "spec": spec }),
            ),
        )
        .await
}

/// With the plugin on, `volume` is its real kind (data-bearing, decision 2's spec); with it off,
/// the provisional kind is back and knows only a size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_volume_kind_is_the_plugins_only_while_it_is_on() {
    let Some(app) = app_with(URL, json!({ "volumes": { "enabled": true } })).await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug) = owner(&app, &tag).await;
    let kind = volume_kind(&mut alice).await;
    assert_eq!(
        (&kind["provisional"], &kind["data_bearing"]),
        (&json!(false), &json!(true)),
        "{kind}"
    );
    let full = json!({ "size_gib": 10, "access": "exclusive", "encrypted": "required",
                       "io_limits": { "write_iops": 500 }, "auto_grow": { "max_gib": 40 } });
    let (status, data) = create(&mut alice, &slug, "data", full.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{data}");
    // A size from before H13 still reads.
    let (status, legacy) = create(&mut alice, &slug, "legacy", json!({ "size_mib": 2048 })).await;
    assert_eq!(status, StatusCode::CREATED, "{legacy}");
    // The kind's schema refuses what decision 2 does not allow.
    let (status, bad) = create(&mut alice, &slug, "bad", json!({ "size_gib": 0 })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    // The schema migrated, with the sealed key column.
    let sealed: Option<String> = sqlx::query_scalar(
        "SELECT data_type::text FROM information_schema.columns \
         WHERE table_schema = 'p_volumes' AND table_name = 'volumes' AND column_name = 'key_sealed'",
    )
    .fetch_optional(app.inspect())
    .await
    .unwrap();
    assert_eq!(sealed.as_deref(), Some("text"));

    // Control: with the plugin off, the provisional kind is back (one app at a time).
    drop((alice, app));
    let Some(off) = app_with(URL, json!({ "volumes": { "enabled": false } })).await else {
        return;
    };
    let (mut bob, slug) = owner(&off, &format!("{tag}o")).await;
    let kind = volume_kind(&mut bob).await;
    assert_eq!(kind["provisional"], json!(true), "{kind}");
    let (status, refused) = create(&mut bob, &slug, "data", full).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, sized) = create(&mut bob, &slug, "sized", json!({ "size_mib": 2048 })).await;
    assert_eq!(status, StatusCode::CREATED, "{sized}");
}

/// Spec 034 / H13 decision 25: a snapshot is taken through the volume's target and
/// recorded (a manual one without an expiry, an automatic one for 30 days); over ten, the oldest
/// automatic one is deleted to make room, and a full set of manual ones refuses; a target that
/// refuses leaves no row; delete forgets it once the target deleted it, and only the volume's
/// workspace sees or deletes it; expired and set-aside snapshots are due to the next pass.
#[cfg(feature = "plugin-volumes")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story of a volume's snapshots: take, fill, evict, refuse, delete, expire"
)]
async fn snapshots_are_recorded_and_kept_to_decision_25s_limits() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::volume_target::{
        Consistency, Snapshot, SnapshotKind, SnapshotLocation, SnapshotReason, SnapshotSpec,
        VolumeAccess, VolumeDriver, VolumeRef,
    };
    use ever_one_plugin_volumes::snapshots::{MAX_PER_VOLUME, SnapshotTarget, Snapshots};

    #[derive(Default)]
    struct Target {
        deleted: Mutex<Vec<String>>,
        refuse: AtomicBool,
        refuse_delete: AtomicBool,
        /// How long a snapshot takes, in milliseconds.
        slow_ms: AtomicU64,
    }

    #[async_trait::async_trait]
    impl SnapshotTarget for Target {
        async fn snapshot(&self, spec: &SnapshotSpec) -> Result<Snapshot, String> {
            if self.refuse.load(Ordering::SeqCst) {
                return Err("the pool does not copy files by reference".into());
            }
            let slow = self.slow_ms.load(Ordering::SeqCst);
            if slow > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(slow)).await;
            }
            Ok(Snapshot {
                id: spec.id.clone(),
                kind: SnapshotKind::Native,
                location: SnapshotLocation::Node,
                location_ref: format!("/p/.snapshots/{}.img", spec.id),
                size_bytes: Some(4096),
                consistency: spec.consistency,
                key_version: Some(2),
            })
        }

        async fn delete(&self, snapshot: &Snapshot) -> Result<(), String> {
            if self.refuse_delete.load(Ordering::SeqCst) {
                return Err("the node is not linked".into());
            }
            self.deleted.lock().unwrap().push(snapshot.id.clone());
            Ok(())
        }
    }

    let Some(app) = super::app().await else {
        return;
    };
    let store = Snapshots::new(app.inspect().clone());
    let volume = |tag: &str| VolumeRef {
        id: format!(
            "res_snap{tag}{}",
            ulid::Ulid::new().to_string().to_lowercase()
        ),
        replica: None,
        external_name: "ever-res_snap".into(),
        driver: VolumeDriver::Image,
        class: None,
        node: Some("tgt_node1".into()),
        namespace: None,
        size_gib: 1,
        access: VolumeAccess::default(),
        encrypted: true,
        key_version: 2,
    };
    let native = (SnapshotKind::Native, SnapshotLocation::Node);
    let crash = Consistency::Crash;
    let ws = WorkspaceId::new();
    let target = Target::default();
    let v = volume("a");
    let count = |rows: &[ever_one_plugin_volumes::snapshots::SnapshotRow]| {
        i64::try_from(rows.len()).unwrap()
    };

    let manual = store
        .take(
            ws,
            &v,
            SnapshotReason::Manual,
            crash,
            Some("usr_1"),
            native,
            &target,
        )
        .await
        .unwrap();
    assert!(manual.manual && manual.state == "available", "{manual:?}");
    assert_eq!(
        manual.snapshot.location_ref,
        format!("/p/.snapshots/{}.img", manual.snapshot.id)
    );
    let expiries: Vec<(bool, bool)> = sqlx::query_as(
        "SELECT manual, expires_at IS NOT NULL FROM p_volumes.snapshots WHERE volume_id = $1",
    )
    .bind(&v.id)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        expiries,
        [(true, false)],
        "a manual one stays until deleted"
    );

    // Nine automatic ones fill the set; the next one deletes the oldest automatic one first.
    let mut automatic = Vec::new();
    for _ in 0..MAX_PER_VOLUME - 1 {
        let row = store
            .take(
                ws,
                &v,
                SnapshotReason::PreGrow,
                crash,
                None,
                native,
                &target,
            )
            .await
            .unwrap();
        automatic.push(row.snapshot.id);
    }
    // The eleventh is slow to take: its 30 days run from when it was taken.
    target.slow_ms.store(1200, Ordering::SeqCst);
    let eleventh = store
        .take(
            ws,
            &v,
            SnapshotReason::PreRelease,
            crash,
            None,
            native,
            &target,
        )
        .await
        .unwrap();
    target.slow_ms.store(0, Ordering::SeqCst);
    assert_eq!(*target.deleted.lock().unwrap(), [automatic[0].clone()]);
    let held = store.list(ws, &v.id).await.unwrap();
    assert_eq!(count(&held), MAX_PER_VOLUME);
    assert!(held.iter().any(|r| r.snapshot.id == manual.snapshot.id));
    assert!(held.iter().any(|r| r.snapshot.id == eleventh.snapshot.id));
    assert!(held.iter().all(|r| r.snapshot.id != automatic[0]));
    let automatic_expiry: bool = sqlx::query_scalar(
        "SELECT expires_at >= created_at + interval '30 days 1 second' \
         FROM p_volumes.snapshots WHERE id = $1",
    )
    .bind(&eleventh.snapshot.id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(
        automatic_expiry,
        "an automatic one lives 30 days from when it was taken, not from its reservation"
    );

    // Another workspace sees none of it, and cannot snapshot or delete it.
    let other = WorkspaceId::new();
    assert_eq!(
        store.list(other, &v.id).await.unwrap(),
        [] as [ever_one_plugin_volumes::snapshots::SnapshotRow; 0]
    );
    let foreign = store
        .take(
            other,
            &v,
            SnapshotReason::Manual,
            crash,
            None,
            native,
            &target,
        )
        .await;
    assert!(foreign.is_err());
    let foreign = store
        .delete(other, &v.id, &manual.snapshot.id, &target)
        .await
        .unwrap();
    assert!(!foreign);

    // A full set of manual ones refuses a new snapshot, manual or automatic.
    let full = volume("b");
    for _ in 0..MAX_PER_VOLUME {
        store
            .take(
                ws,
                &full,
                SnapshotReason::Manual,
                crash,
                None,
                native,
                &target,
            )
            .await
            .unwrap();
    }
    for reason in [SnapshotReason::Manual, SnapshotReason::PreGrow] {
        let refused = store
            .take(ws, &full, reason, crash, None, native, &target)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("manual snapshots"),
            "{refused}"
        );
    }

    // A target that refuses leaves no row, and costs no snapshot: the one set aside to make room
    // stays.
    let deleted_before = target.deleted.lock().unwrap().len();
    target.refuse.store(true, Ordering::SeqCst);
    let refused = store
        .take(ws, &v, SnapshotReason::Manual, crash, None, native, &target)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("copy files by reference"),
        "{refused}"
    );
    let after = store.list(ws, &v.id).await.unwrap();
    assert_eq!(count(&after), MAX_PER_VOLUME);
    assert!(after.iter().all(|r| r.state == "available"), "{after:?}");
    assert_eq!(target.deleted.lock().unwrap().len(), deleted_before);
    target.refuse.store(false, Ordering::SeqCst);

    // Delete: through the target, then forgotten; again, nothing to delete.
    let deleted = store
        .delete(ws, &v.id, &manual.snapshot.id, &target)
        .await
        .unwrap();
    assert!(deleted);
    let again = store
        .delete(ws, &v.id, &manual.snapshot.id, &target)
        .await
        .unwrap();
    assert!(!again);

    // A target that cannot delete leaves it set aside; it is due to the next pass, with the
    // automatic ones past their life.
    target.refuse_delete.store(true, Ordering::SeqCst);
    let undeleted = store
        .delete(ws, &v.id, &eleventh.snapshot.id, &target)
        .await;
    assert!(undeleted.is_err());
    sqlx::query(
        "UPDATE p_volumes.snapshots SET expires_at = now() - interval '1 day' WHERE id = $1",
    )
    .bind(&automatic[1])
    .execute(app.inspect())
    .await
    .unwrap();
    // One stopped between a reservation and the target's answer a day ago.
    sqlx::query(
        "UPDATE p_volumes.snapshots SET state = 'creating', created_at = now() - interval '2 days' \
         WHERE id = $1",
    )
    .bind(&automatic[3])
    .execute(app.inspect())
    .await
    .unwrap();
    let due: Vec<String> = store
        .due()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.volume_id == v.id)
        .map(|r| r.snapshot.id)
        .collect();
    assert!(
        due.contains(&eleventh.snapshot.id)
            && due.contains(&automatic[1])
            && due.contains(&automatic[3]),
        "{due:?}"
    );
    assert!(!due.contains(&automatic[2]), "a live one is not due");
    for id in &due {
        store.forget(id).await.unwrap();
    }
    assert_eq!(
        count(&store.list(ws, &v.id).await.unwrap()),
        MAX_PER_VOLUME - 4
    );
}

/// Calls the action `name` with `input`; `(status, answer)`.
#[cfg(feature = "plugin-volumes")]
async fn act(client: &mut Client, name: &str, input: Value) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            &format!("/v1/actions/{name}"),
            Some(json!({ "input": input })),
        )
        .await
}

/// Drives `program` until it ends (or `rounds` pass); its status and outcome.
#[cfg(feature = "plugin-volumes")]
async fn driven(app: &App, program: &str, rounds: u32) -> (String, Value) {
    let mut last = (String::new(), Value::Null);
    for _ in 0..rounds {
        app.drive_program(program).await;
        let row: Option<(String, Option<Value>)> =
            sqlx::query_as("SELECT status, outcome FROM one_program WHERE id = $1")
                .bind(program)
                .fetch_optional(app.inspect())
                .await
                .unwrap();
        if let Some((status, outcome)) = row {
            last = (status, outcome.unwrap_or(Value::Null));
            if matches!(last.0.as_str(), "succeeded" | "failed" | "canceled") {
                return last;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    last
}

/// A 1 GiB volume `data` of the project `slug` placed on a new fake target and rolled out; its
/// id and the target's.
#[cfg(feature = "plugin-volumes")]
async fn rolled_out(app: &App, alice: &mut Client, slug: &str, tag: &str) -> (String, String) {
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": format!("vol-{tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target = target["id"].as_str().unwrap().to_owned();
    let (status, data) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "volume",
                         "name": "data", "spec": { "size_gib": 1 },
                         "placement": { "target": target } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{data}");
    let volume = data["id"].as_str().unwrap().to_owned();
    let (status, started) = alice
        .call(
            Method::POST,
            "/v1/deployments/rollouts",
            Some(json!({ "resource": volume })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let (status, outcome) = driven(app, started["program"].as_str().unwrap(), 80).await;
    assert_eq!(status, "succeeded", "the volume's rollout: {outcome}");
    (volume, target)
}

/// Spec 034 / H13 decision 25 through the plugin's actions: `volumes.snapshot`
/// starts the program that takes a manual snapshot through the volume's target (the fake's
/// archive) and records it; `volumes.snapshots.list` shows it (never where the target keeps it);
/// `volumes.snapshot_delete` deletes it there and forgets it; the expiry pass deletes an
/// automatic snapshot past its 30 days through the target. Another workspace can neither take,
/// list nor delete one; a volume not placed is refused with the reason.
#[cfg(feature = "plugin-volumes")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story of a volume's snapshots through its actions: take, list, refuse, delete, expire"
)]
async fn a_volumes_snapshots_are_taken_listed_and_deleted_through_its_actions() {
    let Some(app) = super::app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug) = owner(&app, &tag).await;
    let (volume, _) = rolled_out(&app, &mut alice, &slug, &tag).await;

    // ── take: the program records what the target took ─────────────────────────────────────
    let (status, asked) = act(&mut alice, "volumes.snapshot", json!({ "volume": volume })).await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let snapshot = asked["snapshot"].as_str().unwrap().to_owned();
    assert!(snapshot.starts_with("snap_"), "{asked}");
    let (status, outcome) = driven(&app, asked["program"].as_str().unwrap(), 40).await;
    assert_eq!(status, "succeeded", "{outcome}");
    assert_eq!(outcome["snapshot"], json!(snapshot), "{outcome}");
    assert_eq!(outcome["kind"], json!("archive"), "the fake keeps archives");

    let (status, listed) = act(
        &mut alice,
        "volumes.snapshots.list",
        json!({ "volume": volume }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let [shown] = listed["snapshots"].as_array().unwrap().as_slice() else {
        panic!("{listed}")
    };
    assert_eq!(
        (
            &shown["id"],
            &shown["state"],
            &shown["manual"],
            &shown["reason"]
        ),
        (
            &json!(snapshot),
            &json!("available"),
            &json!(true),
            &json!("manual")
        ),
        "{shown}"
    );
    assert!(
        shown.get("location_ref").is_none(),
        "never where the target keeps it: {shown}"
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'volumes.snapshot' AND target = $1",
    )
    .bind(&snapshot)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited, 1);

    // ── another workspace sees and touches nothing ─────────────────────────────────────────
    let (mut bob, _) = owner(&app, &format!("{tag}b")).await;
    let (status, refused) = act(&mut bob, "volumes.snapshot", json!({ "volume": volume })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    let (status, theirs) = act(
        &mut bob,
        "volumes.snapshots.list",
        json!({ "volume": volume }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{theirs}");
    assert_eq!(theirs["snapshots"], json!([]));
    let (status, refused) = act(
        &mut bob,
        "volumes.snapshot_delete",
        json!({ "volume": volume, "snapshot": snapshot }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");

    // A volume placed nowhere is refused, with the reason.
    let (status, loose) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "volume",
                         "name": "loose", "spec": { "size_gib": 1 } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{loose}");
    let (status, refused) = act(
        &mut alice,
        "volumes.snapshot",
        json!({ "volume": loose["id"] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("not placed"), "{refused}");

    // ── delete: through the target, then forgotten ─────────────────────────────────────────
    let (status, asked) = act(
        &mut alice,
        "volumes.snapshot_delete",
        json!({ "volume": volume, "snapshot": snapshot }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let (status, outcome) = driven(&app, asked["program"].as_str().unwrap(), 40).await;
    assert_eq!(status, "succeeded", "{outcome}");
    assert_eq!(outcome["deleted"], json!(true), "{outcome}");
    let (_, listed) = act(
        &mut alice,
        "volumes.snapshots.list",
        json!({ "volume": volume }),
    )
    .await;
    assert_eq!(listed["snapshots"], json!([]));

    // ── expiry: an automatic snapshot past its 30 days goes through the target ─────────────
    let (_, asked) = act(&mut alice, "volumes.snapshot", json!({ "volume": volume })).await;
    let old = asked["snapshot"].as_str().unwrap().to_owned();
    let (status, _) = driven(&app, asked["program"].as_str().unwrap(), 40).await;
    assert_eq!(status, "succeeded");
    sqlx::query(
        "UPDATE p_volumes.snapshots SET manual = false, reason = 'pre-release', \
             expires_at = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(&old)
    .execute(app.inspect())
    .await
    .unwrap();
    super::run_job(&app, ever_one_plugin_volumes::expiry::EXPIRE_JOB).await;
    let (_, listed) = act(
        &mut alice,
        "volumes.snapshots.list",
        json!({ "volume": volume }),
    )
    .await;
    assert_eq!(listed["snapshots"], json!([]), "the expired snapshot went");
}

/// Spec 034 / H13 decision 26 through the plugin's action: `volumes.restore` starts
/// the program that takes an automatic snapshot of what the restore replaces (`pre-restore`, kept
/// 30 days) and restores the snapshot into the same volume through its target. A restore refuses
/// to start beside another of the volume's lifecycle programs; another workspace cannot restore;
/// a snapshot being taken is refused. With ten snapshots held, the one before the restore makes
/// room with the oldest automatic one that is not the snapshot restored.
#[cfg(feature = "plugin-volumes")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story of a volume restored through its action: restore, refuse, make room"
)]
async fn a_volume_is_restored_from_its_snapshot_through_its_action() {
    let Some(app) = super::app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug) = owner(&app, &tag).await;
    let (volume, _) = rolled_out(&app, &mut alice, &slug, &tag).await;
    let (status, asked) = act(&mut alice, "volumes.snapshot", json!({ "volume": volume })).await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let source = asked["snapshot"].as_str().unwrap().to_owned();
    let (status, outcome) = driven(&app, asked["program"].as_str().unwrap(), 40).await;
    assert_eq!(status, "succeeded", "{outcome}");

    // ── refusals: another workspace, an unknown snapshot ───────────────────────────────────
    let (mut bob, _) = owner(&app, &format!("{tag}b")).await;
    let (status, refused) = act(
        &mut bob,
        "volumes.restore",
        json!({ "volume": volume, "snapshot": source }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    let (status, refused) = act(
        &mut alice,
        "volumes.restore",
        json!({ "volume": volume, "snapshot": "snap_none" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");

    // ── restore: one at a time, after a snapshot of what it replaces ───────────────────────
    let (status, asked) = act(
        &mut alice,
        "volumes.restore",
        json!({ "volume": volume, "snapshot": source }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let before = asked["before"].as_str().unwrap().to_owned();
    assert!(before.starts_with("snap_") && before != source, "{asked}");
    let (status, refused) = act(
        &mut alice,
        "volumes.restore",
        json!({ "volume": volume, "snapshot": source }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "one restore at a time: {refused}"
    );
    let (status, outcome) = driven(&app, asked["program"].as_str().unwrap(), 40).await;
    assert_eq!(status, "succeeded", "{outcome}");
    assert_eq!(
        (&outcome["restored"], &outcome["before"]),
        (&json!(source), &json!(before)),
        "{outcome}"
    );
    let (_, listed) = act(
        &mut alice,
        "volumes.snapshots.list",
        json!({ "volume": volume }),
    )
    .await;
    let shown: Vec<(String, String, bool)> = listed["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["id"].as_str().unwrap().to_owned(),
                s["reason"].as_str().unwrap().to_owned(),
                s["manual"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (source.clone(), "manual".to_owned(), true),
            (before.clone(), "pre-restore".to_owned(), false),
        ],
        "{listed}"
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'volumes.restore' AND target = $1",
    )
    .bind(&volume)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited, 1);

    // ── room: the snapshot restored is never the one set aside ─────────────────────────────
    // The source becomes the oldest automatic snapshot, an hour from its expiry, then eight
    // manual ones fill the ten.
    sqlx::query(
        "UPDATE p_volumes.snapshots SET manual = false, reason = 'pre-grow', \
             expires_at = now() + interval '1 hour' WHERE id = $1",
    )
    .bind(&source)
    .execute(app.inspect())
    .await
    .unwrap();
    for n in 0..8 {
        sqlx::query(
            "INSERT INTO p_volumes.snapshots (id, volume_id, kind, location, location_ref, \
                 reason, manual, state) \
             VALUES ($1, $2, 'archive', 'node', 'held', 'manual', true, 'available')",
        )
        .bind(format!("snap_{tag}held{n}"))
        .bind(&volume)
        .execute(app.inspect())
        .await
        .unwrap();
    }
    let (status, asked) = act(
        &mut alice,
        "volumes.restore",
        json!({ "volume": volume, "snapshot": source }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let again = asked["before"].as_str().unwrap().to_owned();
    // No expiry pass deletes it while the restore may still read it: it lives a day longer.
    let kept: bool = sqlx::query_scalar(
        "SELECT expires_at >= now() + interval '23 hours' FROM p_volumes.snapshots WHERE id = $1",
    )
    .bind(&source)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(kept, "the snapshot restored outlives the restore");
    let (status, outcome) = driven(&app, asked["program"].as_str().unwrap(), 40).await;
    assert_eq!(status, "succeeded", "{outcome}");
    let held: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, state FROM p_volumes.snapshots WHERE volume_id = $1 AND id = ANY($2)",
    )
    .bind(&volume)
    .bind(vec![source.clone(), before.clone(), again.clone()])
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let state = |id: &str| held.iter().find(|(i, _)| i == id).map(|(_, s)| s.clone());
    assert_eq!(state(&source).as_deref(), Some("available"), "{held:?}");
    assert_eq!(state(&again).as_deref(), Some("available"), "{held:?}");
    assert_ne!(
        state(&before).as_deref(),
        Some("available"),
        "the earlier pre-restore snapshot made room: {held:?}"
    );
}

/// Drives `program` and every active program of `subjects` (a consumer's deployments) until it
/// ends; its status and outcome (`{"error": …}` for one that failed).
#[cfg(feature = "plugin-volumes")]
async fn driven_with(app: &App, program: &str, subjects: &[&str], rounds: u32) -> (String, Value) {
    let subjects: Vec<String> = subjects.iter().map(|s| (*s).to_owned()).collect();
    let mut last = (String::new(), Value::Null);
    for _ in 0..rounds {
        let active: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM one_program WHERE subject = ANY($1) AND id <> $2 \
               AND status NOT IN ('succeeded', 'failed', 'canceled')",
        )
        .bind(&subjects)
        .bind(program)
        .fetch_all(app.inspect())
        .await
        .unwrap();
        for id in &active {
            app.drive_program(id).await;
        }
        app.drive_program(program).await;
        let row: Option<(String, Option<Value>, Option<String>)> =
            sqlx::query_as("SELECT status, outcome, last_error FROM one_program WHERE id = $1")
                .bind(program)
                .fetch_optional(app.inspect())
                .await
                .unwrap();
        if let Some((status, outcome, error)) = row {
            let outcome = outcome.unwrap_or_else(|| json!({ "error": error }));
            last = (status, outcome);
            if matches!(last.0.as_str(), "succeeded" | "failed" | "canceled") {
                return last;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    last
}

/// An app `web` that mounts the volume `data` at `/data`, placed on `target` and deployed; its id.
#[cfg(feature = "plugin-volumes")]
async fn consumer(app: &App, alice: &mut Client, slug: &str, target: &str) -> String {
    let image = format!("registry.ever.test/shop@sha256:{}", "7".repeat(64));
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": "web",
                "spec": {
                    "image": image,
                    "volumes": [{ "name": "data", "resource": "data" }],
                    "processes": [{ "name": "web",
                                    "mounts": [{ "volume": "data", "path": "/data" }] }],
                    "deploy": { "rollout": { "verify_seconds": 0 } },
                },
                "placement": { "target": target },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    let (status, started) = act(alice, "deployments.deploy", json!({ "resource": web })).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let deployment = started["deployment"].as_str().unwrap().to_owned();
    for _ in 0..super::looks(250) {
        let active: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM one_program WHERE subject = $1 \
               AND status NOT IN ('succeeded', 'failed', 'canceled')",
        )
        .bind(&web)
        .fetch_all(app.inspect())
        .await
        .unwrap();
        for id in &active {
            app.drive_program(id).await;
        }
        let (_, row) = alice
            .call(Method::GET, &format!("/v1/deployments/{deployment}"), None)
            .await;
        match row["status"].as_str() {
            Some("ready") => return web,
            Some("error" | "canceled" | "skipped" | "rolled_back" | "superseded") => {
                panic!("the consumer's deployment ended: {row}")
            }
            _ => tokio::time::sleep(std::time::Duration::from_millis(250)).await,
        }
    }
    panic!("the consumer's deployment never ended");
}

/// The lifecycle deployments of `resource` (H03's stop and start), oldest first: each one's
/// action and status.
#[cfg(feature = "plugin-volumes")]
async fn lifecycles(alice: &mut Client, resource: &str) -> Vec<(String, String)> {
    let (status, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments?resource={resource}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let mut out = Vec::new();
    for item in listed["items"].as_array().cloned().unwrap_or_default() {
        if item["trigger"] != "restart" {
            continue;
        }
        let id = item["id"].as_str().unwrap().to_owned();
        let (status, row) = alice
            .call(Method::GET, &format!("/v1/deployments/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{row}");
        out.push((
            row["triggerDetail"]["action"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
            row["status"].as_str().unwrap_or("").to_owned(),
        ));
    }
    out.reverse();
    out
}

/// Spec 034 / H13 decision 26 with the consumers (plan §4): `volumes.restore` stops
/// each process that mounts the volume through H03's lifecycle (its release at 0 replicas),
/// waits until nothing mounts it, takes the snapshot before the restore of the volume at rest,
/// restores, and starts the consumer again on the release it ran. A restore that fails before
/// the content is touched (the snapshot restored went meanwhile) starts its consumers again too.
#[cfg(feature = "plugin-volumes")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_stops_the_volumes_consumers_and_starts_them_again() {
    let Some(app) = super::app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug) = owner(&app, &tag).await;
    let (volume, target) = rolled_out(&app, &mut alice, &slug, &tag).await;
    let web = consumer(&app, &mut alice, &slug, &target).await;
    let (status, asked) = act(&mut alice, "volumes.snapshot", json!({ "volume": volume })).await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let source = asked["snapshot"].as_str().unwrap().to_owned();
    let (status, outcome) = driven(&app, asked["program"].as_str().unwrap(), 40).await;
    assert_eq!(status, "succeeded", "{outcome}");

    // ── restored: stopped, restored, started ────────────────────────────────────────────────
    let (status, asked) = act(
        &mut alice,
        "volumes.restore",
        json!({ "volume": volume, "snapshot": source }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let program = asked["program"].as_str().unwrap().to_owned();
    let (status, outcome) = driven_with(&app, &program, &[&volume, &web], 200).await;
    assert_eq!(status, "succeeded", "{outcome}");
    assert_eq!(outcome["restored"], source.as_str(), "{outcome}");
    assert_eq!(outcome["started"], json!([web]), "{outcome}");
    assert_eq!(outcome["not_started"], json!([]), "{outcome}");
    // The start is asked, not awaited: drive it to its end.
    for _ in 0..80 {
        if lifecycles(&mut alice, &web)
            .await
            .iter()
            .all(|(_, s)| s == "ready")
        {
            break;
        }
        let _ = driven_with(&app, &program, &[&web], 1).await;
    }
    assert_eq!(
        lifecycles(&mut alice, &web).await,
        [
            ("stop".to_owned(), "ready".to_owned()),
            ("start".to_owned(), "ready".to_owned())
        ],
    );
    // Each stop and start names who asked for the restore, as the person's own deploy of `web`
    // names them, and the restore that asked.
    let (status, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments?resource={web}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let (mut asked_by, mut details) = (Value::Null, Vec::new());
    for item in listed["items"].as_array().cloned().unwrap_or_default() {
        let id = item["id"].as_str().unwrap().to_owned();
        let (_, row) = alice
            .call(Method::GET, &format!("/v1/deployments/{id}"), None)
            .await;
        if item["trigger"] == "restart" {
            details.push(row["triggerDetail"].clone());
        } else {
            asked_by = row["triggerDetail"]["actor"].clone();
        }
    }
    assert!(asked_by.is_string(), "the deploy names who asked: {listed}");
    assert_eq!(details.len(), 2, "{details:?}");
    for detail in &details {
        assert_eq!(detail["actor"], asked_by, "{detail}");
        assert_eq!(detail["program"], program.as_str(), "{detail}");
        assert_eq!(detail["volume"], volume.as_str(), "{detail}");
        assert_eq!(detail["snapshot"], source.as_str(), "{detail}");
    }

    // ── failed before the content was touched: the consumer starts again ───────────────────
    let (status, asked) = act(
        &mut alice,
        "volumes.restore",
        json!({ "volume": volume, "snapshot": source }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let program = asked["program"].as_str().unwrap().to_owned();
    // The snapshot restored goes before the restore reads it.
    sqlx::query("UPDATE p_volumes.snapshots SET state = 'deleting' WHERE id = $1")
        .bind(&source)
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, outcome) = driven_with(&app, &program, &[&volume, &web], 200).await;
    assert_eq!(status, "failed", "{outcome}");
    assert!(
        outcome.to_string().contains("to restore any more"),
        "{outcome}"
    );
    for _ in 0..80 {
        let shown = lifecycles(&mut alice, &web).await;
        if shown.len() == 4 && shown.iter().all(|(_, s)| s == "ready") {
            break;
        }
        let _ = driven_with(&app, &program, &[&web], 1).await;
    }
    let shown = lifecycles(&mut alice, &web).await;
    assert_eq!(
        shown.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(),
        ["stop", "start", "stop", "start"],
        "{shown:?}"
    );
}

/// Spec 034 / H13 decision 27: `volumes.reset` asks for the volume's name typed
/// again, then stops the volume's consumers, takes a `pre-reset` snapshot of the volume at rest,
/// empties the volume through its target and starts the consumers again on the release they ran.
/// Another workspace cannot reset it, and a reset refuses to start beside another of the volume's
/// lifecycle programs.
#[cfg(feature = "plugin-volumes")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_empties_the_volume_after_a_snapshot_and_starts_its_consumers_again() {
    let Some(app) = super::app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug) = owner(&app, &tag).await;
    let (volume, target) = rolled_out(&app, &mut alice, &slug, &tag).await;
    let web = consumer(&app, &mut alice, &slug, &target).await;

    // ── refusals: a name not typed again, another workspace ───────────────────────────────
    let (status, refused) = act(
        &mut alice,
        "volumes.reset",
        json!({ "volume": volume, "confirm": "not-it" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("`data`"), "{refused}");
    let (mut bob, _) = owner(&app, &format!("{tag}b")).await;
    let (status, refused) = act(
        &mut bob,
        "volumes.reset",
        json!({ "volume": volume, "confirm": "data" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");

    // ── reset: one at a time, stopped, snapshot, emptied, started ─────────────────────────
    let (status, asked) = act(
        &mut alice,
        "volumes.reset",
        json!({ "volume": volume, "confirm": "data" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let before = asked["before"].as_str().unwrap().to_owned();
    let program = asked["program"].as_str().unwrap().to_owned();
    let (status, refused) = act(
        &mut alice,
        "volumes.reset",
        json!({ "volume": volume, "confirm": "data" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "one at a time: {refused}");
    let (status, outcome) = driven_with(&app, &program, &[&volume, &web], 200).await;
    assert_eq!(status, "succeeded", "{outcome}");
    assert_eq!(outcome["reset"], true, "{outcome}");
    assert_eq!(outcome["before"], before.as_str(), "{outcome}");
    assert_eq!(outcome["started"], json!([web]), "{outcome}");
    // The start is asked, not awaited: drive it to its end.
    for _ in 0..80 {
        let shown = lifecycles(&mut alice, &web).await;
        if shown.len() == 2 && shown.iter().all(|(_, s)| s == "ready") {
            break;
        }
        let _ = driven_with(&app, &program, &[&web], 1).await;
    }
    assert_eq!(
        lifecycles(&mut alice, &web).await,
        [
            ("stop".to_owned(), "ready".to_owned()),
            ("start".to_owned(), "ready".to_owned())
        ],
    );
    let (_, listed) = act(
        &mut alice,
        "volumes.snapshots.list",
        json!({ "volume": volume }),
    )
    .await;
    let shown: Vec<(String, String)> = listed["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["id"].as_str().unwrap().to_owned(),
                s["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(shown, [(before, "pre-reset".to_owned())], "{listed}");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'volumes.reset' AND target = $1",
    )
    .bind(&volume)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

/// The state of a volume's row in `p_volumes.volumes`; `None` when it has none.
#[cfg(feature = "plugin-volumes")]
async fn volume_row(app: &App, volume: &str) -> Option<String> {
    sqlx::query_scalar("SELECT state FROM p_volumes.volumes WHERE resource_id = $1")
        .bind(volume)
        .fetch_optional(app.inspect())
        .await
        .unwrap()
}

/// Spec 034 / H13 decision 33: a deleted volume keeps its data and its snapshots on its target
/// through its tombstone (its row `retained`), and is in use again once restored. Once its
/// tombstone is purged (its destroy confirmed), `volumes.destroy` deletes its snapshots on the
/// target and its data, and forgets it; the purge starts it once. H01 purges a placed tombstone
/// only once H02's destroy program has taken its workload off its target and cleared its placement
/// (H01); until that program exists, this test clears the placement as it will.
#[cfg(feature = "plugin-volumes")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_purged_volume_is_destroyed_on_its_target() {
    let Some(app) = super::app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug) = owner(&app, &tag).await;
    let (volume, _) = rolled_out(&app, &mut alice, &slug, &tag).await;
    let (status, asked) = act(&mut alice, "volumes.snapshot", json!({ "volume": volume })).await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let (status, outcome) = driven(&app, asked["program"].as_str().unwrap(), 40).await;
    assert_eq!(status, "succeeded", "{outcome}");
    // A data-bearing resource in production is kept from deletion by default (H01 decision 30).
    sqlx::query("UPDATE p_resources.resources SET prevent_destroy = false WHERE id = $1")
        .bind(&volume)
        .execute(app.inspect())
        .await
        .unwrap();

    // ── a tombstone keeps it, a restore brings it back ─────────────────────────────────────
    let path = format!("/v1/resources/{volume}");
    let (status, gone) = alice.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    app.drain_consumers().await;
    assert_eq!(volume_row(&app, &volume).await.as_deref(), Some("retained"));
    let (status, back) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{volume}/restore"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{back}");
    app.drain_consumers().await;
    assert_eq!(
        volume_row(&app, &volume).await.as_deref(),
        Some("available")
    );

    // ── purged: destroyed on its target, once ──────────────────────────────────────────────
    let (status, gone) = alice.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    app.drain_consumers().await;
    sqlx::query(
        "UPDATE p_resources.resources
            SET purge_after = now() - interval '1 minute',
                destroy_confirmed = '{\"by\": \"e2e\"}'::jsonb,
                placement = NULL
          WHERE id = $1",
    )
    .bind(&volume)
    .execute(app.inspect())
    .await
    .unwrap();
    super::run_job(&app, "resources.purge").await;
    app.drain_consumers().await;
    let programs: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM one_program WHERE subject = $1 AND kind = 'volumes.destroy'",
    )
    .bind(&volume)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        programs.len(),
        1,
        "the purge starts one destroy: {programs:?}"
    );
    let (status, outcome) = driven(&app, &programs[0], 40).await;
    assert_eq!(status, "succeeded", "{outcome}");
    assert_eq!(outcome["deleted"], true, "{outcome}");
    assert_eq!(volume_row(&app, &volume).await, None, "forgotten");
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_volumes.snapshots WHERE volume_id = $1")
            .bind(&volume)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(left, 0, "its snapshots on the target went with it");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'volumes.destroy' AND target = $1",
    )
    .bind(&volume)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

/// The usage events of `volume`, oldest first, and its row's level.
#[cfg(feature = "plugin-volumes")]
async fn usage_told(app: &App, volume: &str) -> (Vec<String>, i16) {
    let told: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM one_outbox \
         WHERE event_type IN ('volume.usage_high', 'volume.full') AND data->>'id' = $1 \
         ORDER BY created_at, seq",
    )
    .bind(volume)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    let level: i16 =
        sqlx::query_scalar("SELECT usage_level FROM p_volumes.volumes WHERE resource_id = $1")
            .bind(volume)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    (told, level)
}

/// Spec 034 / H13 decision 10, A-H13-13: the usage pass measures each placed volume
/// on its target and keeps what it uses; crossing 80 % tells `volume.usage_high` once, crossing
/// 95 % tells `volume.full` once, on `volumes:<workspace>`; falling back resets, so the next
/// crossing is told again. The fake target is filled by its `volume_fill_percent`.
#[cfg(feature = "plugin-volumes")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_events_fire_at_80_and_95_per_cent_once_each() {
    let Some(app) = super::app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug) = owner(&app, &tag).await;
    let (volume, target) = rolled_out(&app, &mut alice, &slug, &tag).await;
    // The plugin's consumer records the placed volume for the pass.
    app.drain_consumers().await;
    let fill = |percent: u64| {
        let target = target.clone();
        let app = &app;
        async move {
            sqlx::query(
                "UPDATE p_compute.targets \
                 SET config = config || jsonb_build_object('volume_fill_percent', $2::bigint) \
                 WHERE id = $1",
            )
            .bind(&target)
            .bind(i64::try_from(percent).unwrap())
            .execute(app.inspect())
            .await
            .unwrap();
            let outcome = app
                .jobs
                .handler("volumes.usage")
                .unwrap()
                .run(json!({}))
                .await;
            assert!(
                matches!(outcome, ever_one_plugin_api::JobOutcome::Done),
                "{outcome:?}"
            );
        }
    };

    fill(10).await;
    assert_eq!(usage_told(&app, &volume).await, (vec![], 0));
    let used: Option<i64> =
        sqlx::query_scalar("SELECT used_bytes FROM p_volumes.volumes WHERE resource_id = $1")
            .bind(&volume)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(used.is_some_and(|b| b > 0), "measured: {used:?}");

    fill(85).await;
    fill(85).await;
    assert_eq!(
        usage_told(&app, &volume).await,
        (vec!["volume.usage_high".to_owned()], 80),
        "told once"
    );
    fill(96).await;
    fill(97).await;
    assert_eq!(
        usage_told(&app, &volume).await,
        (
            vec!["volume.usage_high".to_owned(), "volume.full".to_owned()],
            95
        )
    );
    // Falling back resets; the next crossing is told again.
    fill(20).await;
    fill(90).await;
    let (told, level) = usage_told(&app, &volume).await;
    assert_eq!(level, 80);
    assert_eq!(told.len(), 3, "{told:?}");
    let topic: String = sqlx::query_scalar(
        "SELECT topic FROM one_outbox WHERE event_type = 'volume.full' AND data->>'id' = $1",
    )
    .bind(&volume)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(topic.starts_with("volumes:"), "{topic}");
}

/// What `volumes.orphans` reports for `target`.
#[cfg(feature = "plugin-volumes")]
async fn orphans(alice: &mut Client, target: &str) -> Vec<Value> {
    let (status, listed) = act(alice, "volumes.orphans", json!({ "target": target })).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    listed["orphans"].as_array().cloned().unwrap_or_default()
}

/// Spec 034 / H13 plan §4's reconcile: `volumes.orphans` lists the volumes carrying
/// One's label on a target of the workspace that no volume names any more, and deletes nothing.
/// A volume in use, or one its purge is destroying, is not an orphan; one whose resource is purged
/// and whose row is gone (a destroy that never ran) is. Another workspace cannot read the target.
#[cfg(feature = "plugin-volumes")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_no_resource_names_is_reported_as_an_orphan_and_kept() {
    let Some(app) = super::app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, slug) = owner(&app, &tag).await;
    let (volume, target) = rolled_out(&app, &mut alice, &slug, &tag).await;
    app.drain_consumers().await;
    assert!(
        orphans(&mut alice, &target).await.is_empty(),
        "in use: no orphan"
    );

    // Purged, its destroy never run, its row gone: an orphan, kept.
    sqlx::query("UPDATE p_resources.resources SET prevent_destroy = false WHERE id = $1")
        .bind(&volume)
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, gone) = alice
        .call(
            Method::DELETE,
            &format!("/v1/resources/{volume}?no_export=true&confirm=data"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    app.drain_consumers().await;
    sqlx::query(
        "UPDATE p_resources.resources
            SET purge_after = now() - interval '1 minute', placement = NULL
          WHERE id = $1",
    )
    .bind(&volume)
    .execute(app.inspect())
    .await
    .unwrap();
    super::run_job(&app, "resources.purge").await;
    app.drain_consumers().await;
    assert!(
        orphans(&mut alice, &target).await.is_empty(),
        "being destroyed: no orphan"
    );
    sqlx::query("DELETE FROM p_volumes.volumes WHERE resource_id = $1")
        .bind(&volume)
        .execute(app.inspect())
        .await
        .unwrap();
    let found = orphans(&mut alice, &target).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["resource"], volume.as_str());
    assert_eq!(found[0]["external_name"], format!("ever-{volume}"));
    assert_eq!(
        orphans(&mut alice, &target).await.len(),
        1,
        "reported, never deleted"
    );

    let (mut bob, _) = owner(&app, &format!("{tag}b")).await;
    let (status, refused) = act(&mut bob, "volumes.orphans", json!({ "target": target })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
}
