//! Cron schedules in the worker (spec 040 decision 6, acceptance A-H19-16): two workers that see
//! the same occurrence at the same instant enqueue it once between them, through the queue's
//! dedupe key; each occurrence is a job of its own; a worker that starts late runs only the newest
//! occurrence still within the starting deadline.

use ever_one_plugin_api::CronSchedule;
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::worker::{CronCursor, cron_entries, cron_key, cron_pass};

fn at(text: &str) -> OffsetDateTime {
    OffsetDateTime::parse(text, &Rfc3339).expect("an instant")
}

/// The jobs of `kind` in the queue: their dedupe keys and payloads, oldest first.
async fn queued(pool: &sqlx::PgPool, kind: &str) -> Vec<(String, serde_json::Value)> {
    sqlx::query_as("SELECT dedupe_key, payload FROM one_job WHERE kind = $1 ORDER BY dedupe_key")
        .bind(kind)
        .fetch_all(pool)
        .await
        .expect("the queue")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cron_occurrence_is_enqueued_once_across_two_workers() {
    let Some(app) = super::app().await else {
        return;
    };
    let pool = app.assembled.state.pool.clone();
    // A kind of this run's own: the queue keeps every key it ever held.
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let kind: &'static str = Box::leak(format!("e2e.cron.{tag}").into_boxed_str());
    let (entries, refused) = cron_entries(vec![CronSchedule::new(
        kind,
        "*/5 * * * *",
        json!({ "scope": "all" }),
    )]);
    assert!(refused.is_empty(), "{refused:?}");
    let start = at("2026-01-01T10:02:00Z");
    let mut first = vec![CronCursor::start(entries[0].clone(), start)];
    let mut second = vec![CronCursor::start(entries[0].clone(), start)];

    // Both workers see 10:05 due at the same instant, on separate connections.
    let now = at("2026-01-01T10:05:10Z");
    let (a, b) = tokio::join!(
        cron_pass(&pool, &mut first, now),
        cron_pass(&pool, &mut second, now)
    );
    assert_eq!(a + b, 1, "one of the two workers enqueued 10:05");
    let jobs = queued(&pool, kind).await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].0, cron_key(kind, at("2026-01-01T10:05:00Z")));
    assert_eq!(
        jobs[0].1,
        json!({ "scope": "all", "occurrence": "2026-01-01T10:05:00Z" })
    );

    // The next occurrence is a job of its own, again once (known-good control: a second job does
    // appear, so the dedupe above is not a queue that refuses everything).
    let now = at("2026-01-01T10:10:01Z");
    let (a, b) = tokio::join!(
        cron_pass(&pool, &mut first, now),
        cron_pass(&pool, &mut second, now)
    );
    assert_eq!(a + b, 1);
    assert_eq!(queued(&pool, kind).await.len(), 2);

    // A third worker started meanwhile finds 10:10 already enqueued: nothing new.
    let mut third = vec![CronCursor::start(
        entries[0].clone(),
        at("2026-01-01T10:12:00Z"),
    )];
    assert_eq!(
        cron_pass(&pool, &mut third, at("2026-01-01T10:12:00Z")).await,
        0
    );
    assert_eq!(queued(&pool, kind).await.len(), 2);

    // After a pause of the first two: at 10:21 the newest occurrence (10:20) runs, 10:15 is passed over.
    let now = at("2026-01-01T10:21:00Z");
    let (a, b) = tokio::join!(
        cron_pass(&pool, &mut first, now),
        cron_pass(&pool, &mut second, now)
    );
    assert_eq!(a + b, 1);
    let keys: Vec<String> = queued(&pool, kind).await.into_iter().map(|j| j.0).collect();
    assert_eq!(
        keys,
        [
            cron_key(kind, at("2026-01-01T10:05:00Z")),
            cron_key(kind, at("2026-01-01T10:10:00Z")),
            cron_key(kind, at("2026-01-01T10:20:00Z")),
        ]
    );

    // No worker handles this kind: leave the queue as it was.
    sqlx::query("DELETE FROM one_job WHERE kind = $1")
        .bind(kind)
        .execute(&pool)
        .await
        .expect("cleanup");
}
