//! The core primitives against real Postgres: migrations, the outbox → hub path, the job queue and
//! the audit log. Skips (with a message) when `DATABASE_URL` is not set.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "assertions in tests are the point; a skip message is for the human running them"
)]

use std::sync::Arc;

use ever_one_core::{JobSpec, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{ConsumerCursor, OutboxRow, OutboxWriter, PgOutboxSource, PgPool};
use ever_one_realtime::{Delivery, Dispatcher, Hub, PublicProjection};
use serde_json::json;
use ulid::Ulid;

async fn pool() -> Option<PgPool> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL not set; skipping (run `just db`)");
        return None;
    };
    let pool = ever_one_db::connect(&url, 5).await.expect("connect");
    ever_one_db::apply(&pool, &ever_one_db::core_migration_set())
        .await
        .expect("core migrations");
    ever_one_db::apply(&pool, &ever_one_audit::migration_set())
        .await
        .expect("audit migrations");
    // Every audit row reads tenancy's `one_support_grants` (spec 044 decision 25), and tenancy's
    // tables reference auth's `one_accounts`: without them this file passes only after another
    // test has migrated tenancy into the shared database.
    for set in [
        ever_one_auth::migration_set(),
        ever_one_tenancy::migration_set(),
    ] {
        ever_one_db::apply(&pool, &set)
            .await
            .expect("auth and tenancy migrations");
    }
    Some(pool)
}

#[tokio::test]
async fn migrations_are_idempotent() {
    let Some(pool) = pool().await else { return };
    let report = ever_one_db::apply(&pool, &ever_one_db::core_migration_set())
        .await
        .expect("re-apply");
    assert!(report.applied.is_empty(), "a second run applies nothing");
}

#[tokio::test]
async fn a_committed_event_reaches_a_subscriber_and_a_rolled_back_one_never_does() {
    let Some(pool) = pool().await else { return };
    let topic = format!("it:{}", Ulid::new());

    // Rolled back: must never be seen.
    let mut tx = pool.begin().await.unwrap();
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(topic.clone(), "it.ghost", json!({ "n": 0 })),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();

    // Committed.
    let mut tx = pool.begin().await.unwrap();
    let row = OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(topic.clone(), "it.real", json!({ "n": 1, "secret": "x" })),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        row.seq, 1,
        "the rolled-back append returned its sequence number"
    );

    let hub = Hub::new();
    let mut subscriber = hub.subscribe(&topic);
    let dispatcher = Dispatcher::new(
        Arc::new(PgOutboxSource::new(pool.clone())),
        hub,
        PublicProjection::nothing().publishing("it.real", &["n"]),
    );
    // Other tests share the database; drain until our event arrives.
    for _ in 0..1_200 {
        dispatcher.run_once().await.unwrap();
        if let Ok(Some(Delivery::Event(event))) =
            tokio::time::timeout(std::time::Duration::from_millis(50), subscriber.recv()).await
        {
            assert_eq!(event.event_type, "it.real");
            assert_eq!(
                event.data,
                json!({ "n": 1 }),
                "projected: the secret stays behind"
            );
            return;
        }
    }
    panic!("the committed event never reached the subscriber");
}

/// Durable consumers read one transaction's events in the order they were written, also when many
/// are written in the same millisecond.
#[tokio::test]
async fn the_events_of_one_transaction_are_read_in_the_order_they_were_written() {
    const EVENTS: i64 = 500;

    let Some(pool) = pool().await else { return };
    let topic = format!("it:{}", Ulid::new());
    let mut tx = pool.begin().await.unwrap();
    let mut written = Vec::new();
    for n in 0..EVENTS {
        let event = PendingEvent::new(topic.clone(), "it.ordered", json!({ "n": n }));
        written.push(OutboxWriter::append(&mut tx, &event).await.unwrap());
    }
    let xid: String = sqlx::query_scalar("SELECT pg_current_xact_id()::text")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Another test's older transaction holds the events back until it ends.
    let before = ConsumerCursor {
        xid,
        id: String::new(),
    };
    let mut conn = pool.acquire().await.unwrap();
    let mut read: Vec<OutboxRow> = Vec::new();
    for _ in 0..1_200 {
        read = ever_one_db::read_after(&mut conn, &before, EVENTS)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, row)| row)
            .collect();
        if !read.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let order = |rows: &[OutboxRow]| rows.iter().map(|row| row.seq).collect::<Vec<_>>();
    assert_eq!(order(&read), order(&written));
}

/// Spec 038 / H17: first due, first served across every plugin's jobs. One plugin's backlog of
/// untimed jobs (due when made) does not hold back another plugin's timed job that fell due
/// earlier; a job not yet due waits. Control: the order `run_at NULLS FIRST` would hand out the
/// whole untimed backlog first.
#[tokio::test]
async fn a_due_job_is_not_held_back_by_another_plugins_backlog() {
    let Some(pool) = pool().await else { return };
    let tag = Ulid::new();
    let (a, b) = (format!("it.a.{tag}"), format!("it.b.{tag}"));
    let kinds = [a.clone(), b.clone()];
    let mut conn = pool.acquire().await.unwrap();
    // Plugin B's job fell due 10 s ago; plugin A's backlog comes after, untimed; B's next is
    // not due for an hour.
    let past = time::OffsetDateTime::now_utc() - time::Duration::seconds(10);
    let b_due = ever_one_db::enqueue_job(&mut conn, &JobSpec::at(b.clone(), json!({}), past))
        .await
        .unwrap();
    let mut backlog = Vec::new();
    for n in 0..3 {
        backlog.push(
            ever_one_db::enqueue_job(&mut conn, &JobSpec::now(a.clone(), json!({ "n": n })))
                .await
                .unwrap(),
        );
    }
    let later = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
    ever_one_db::enqueue_job(&mut conn, &JobSpec::at(b.clone(), json!({}), later))
        .await
        .unwrap();
    let mut order = Vec::new();
    while let Some(job) = ever_one_db::claim_job(&mut conn, &kinds).await.unwrap() {
        order.push(job.id);
        ever_one_db::complete_job(&mut conn, job.id).await.unwrap();
    }
    let mut expected = vec![b_due];
    expected.extend(backlog);
    assert_eq!(
        order, expected,
        "B's due job first, then A's backlog; B's later one waits"
    );
}

/// The claim is served by its two indexes: the earliest due unclaimed job through `one_job_due`, a
/// dead worker's job through `one_job_claimed`, never a scan of the queue. Sequential scans are off
/// for the check, so it asks whether the indexes can serve the claim, whatever the table's size in
/// this database.
#[tokio::test]
async fn the_claim_is_served_by_its_indexes() {
    let Some(pool) = pool().await else { return };
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let explain = format!("EXPLAIN {}", ever_one_db::CLAIM_JOB);
    let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(explain))
        .bind(vec!["it.plan".to_owned()])
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let plan = plan.join(
        "
",
    );
    assert!(plan.contains("one_job_due"), "{plan}");
    assert!(plan.contains("one_job_claimed"), "{plan}");
    assert!(!plan.contains("Seq Scan on one_job"), "{plan}");
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn jobs_are_claimed_once_completed_and_parked() {
    let Some(pool) = pool().await else { return };
    let kind = format!("it.job.{}", Ulid::new());
    let mut conn = pool.acquire().await.unwrap();
    let id = ever_one_db::enqueue_job(&mut conn, &JobSpec::now(kind.clone(), json!({ "a": 1 })))
        .await
        .unwrap();

    let claimed = ever_one_db::claim_job(&mut conn, std::slice::from_ref(&kind))
        .await
        .unwrap()
        .expect("due job");
    assert_eq!(claimed.id, id);
    assert!(
        ever_one_db::claim_job(&mut conn, std::slice::from_ref(&kind))
            .await
            .unwrap()
            .is_none(),
        "a claimed job is not handed out twice"
    );
    ever_one_db::complete_job(&mut conn, id).await.unwrap();

    // Dedupe: the second enqueue with the same key is a no-op.
    let key = format!("dedupe:{}", Ulid::new());
    let first =
        ever_one_db::enqueue_job_once(&mut conn, &JobSpec::now(kind.clone(), json!({})), &key)
            .await
            .unwrap();
    let second =
        ever_one_db::enqueue_job_once(&mut conn, &JobSpec::now(kind.clone(), json!({})), &key)
            .await
            .unwrap();
    assert!(first.is_some() && second.is_none());

    let parked = first.unwrap();
    let _ = ever_one_db::claim_job(&mut conn, std::slice::from_ref(&kind))
        .await
        .unwrap();
    ever_one_db::park_job(&mut conn, parked, "boom")
        .await
        .unwrap();
    assert!(
        ever_one_db::claim_job(&mut conn, std::slice::from_ref(&kind))
            .await
            .unwrap()
            .is_none(),
        "a parked job is never claimed again"
    );
}

#[tokio::test]
async fn audit_entries_commit_with_their_change_and_list_newest_first() {
    let Some(pool) = pool().await else { return };
    let workspace = WorkspaceId::new();
    let actor = Principal::System;

    let mut tx = pool.begin().await.unwrap();
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&actor, "it.first").in_workspace(workspace),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&actor, "it.rolled_back").in_workspace(workspace),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&actor, "it.second")
            .in_workspace(workspace)
            .reason("because")
            .undo(json!({ "action": "it.first" })),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut conn = pool.acquire().await.unwrap();
    let entries = ever_one_audit::list(&mut conn, workspace, None, 10)
        .await
        .unwrap();
    let actions: Vec<_> = entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, vec!["it.second", "it.first"]);
    assert_eq!(entries[0].reason.as_deref(), Some("because"));
}

/// The entries one transaction writes are listed newest first, also when several are written in
/// the same millisecond.
#[tokio::test]
async fn the_audit_entries_of_one_transaction_list_in_the_order_they_were_written() {
    const ENTRIES: i64 = 200;

    let Some(pool) = pool().await else { return };
    let workspace = WorkspaceId::new();
    let actor = Principal::System;
    let mut tx = pool.begin().await.unwrap();
    for n in 0..ENTRIES {
        let entry = ever_one_audit::Entry::new(&actor, "it.ordered")
            .in_workspace(workspace)
            .target(n.to_string());
        ever_one_audit::record(&mut tx, &entry).await.unwrap();
    }
    tx.commit().await.unwrap();

    let mut conn = pool.acquire().await.unwrap();
    let entries = ever_one_audit::list(&mut conn, workspace, None, ENTRIES)
        .await
        .unwrap();
    let listed: Vec<i64> = entries
        .iter()
        .map(|e| e.target.as_deref().unwrap().parse().unwrap())
        .collect();
    let newest_first: Vec<i64> = (0..ENTRIES).rev().collect();
    assert_eq!(listed, newest_first);
}
