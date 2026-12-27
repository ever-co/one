//! The transactional outbox and the job queue.
//!
//! Both are written **inside the caller's transaction**: an event or a job can only exist if the
//! change that caused it committed. Both functions take `&mut PgConnection` rather than a pool for
//! exactly that reason — a pool would let a caller write outside the transaction by accident.

use ever_one_core::{JobSpec, PendingEvent, ordered_ulid};
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use ulid::Ulid;

use crate::error::{DbError, DbResult};

/// The core migration set: the outbox and the job queue. Identity and tenancy add theirs later.
pub const CORE_MIGRATIONS: &[ever_one_plugin_api::Migration] = &[
    ever_one_plugin_api::Migration {
        version: 20_261_020_000_100,
        name: "core_outbox",
        sql: include_str!("../migrations/20261020000100_core_outbox.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_020_000_200,
        name: "core_jobs",
        sql: include_str!("../migrations/20261020000200_core_jobs.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_020_000_400,
        name: "consumer_offsets",
        sql: include_str!("../migrations/20261020000400_consumer_offsets.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_020_000_500,
        name: "outbox_notify",
        sql: include_str!("../migrations/20261020000500_outbox_notify.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_020_000_600,
        name: "outbox_xid",
        sql: include_str!("../migrations/20261020000600_outbox_xid.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_022_000_100,
        name: "consumer_failures",
        sql: include_str!("../migrations/20261022000100_consumer_failures.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_022_000_200,
        name: "mail_unstripped",
        sql: include_str!("../migrations/20261022000200_mail_unstripped.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_022_000_300,
        name: "consumer_xid",
        sql: include_str!("../migrations/20261022000300_consumer_xid.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_202_000_100,
        name: "job_due_order",
        sql: include_str!("../migrations/20261202000100_job_due_order.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_220_000_100,
        name: "replicas",
        sql: include_str!("../migrations/20261220000100_replicas.sql"),
    },
];

/// The core's migration set.
#[must_use]
pub const fn core_migration_set() -> ever_one_plugin_api::MigrationSet {
    ever_one_plugin_api::MigrationSet {
        schema: "core",
        migrations: CORE_MIGRATIONS,
    }
}

/// A row as the dispatcher reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxRow {
    /// ULID; the consumer's idempotency key.
    pub id: Ulid,
    /// Gapless position within the topic.
    pub seq: i64,
    /// The fan-out key.
    pub topic: String,
    /// What happened.
    pub event_type: String,
    /// The facts.
    pub data: serde_json::Value,
    /// When the row was written.
    pub created_at: OffsetDateTime,
}

/// Writes and reads the outbox.
pub struct OutboxWriter;

impl OutboxWriter {
    /// Appends one event inside the caller's transaction, assigning its id and per-topic sequence
    /// under the topic counter's row lock (so concurrent writers to one topic serialise and
    /// neither produces a duplicate or a gap).
    ///
    /// # Errors
    /// [`DbError::Sql`] if the insert fails.
    pub async fn append(tx: &mut PgConnection, event: &PendingEvent) -> DbResult<OutboxRow> {
        let seq: i64 = sqlx::query(
            "INSERT INTO one_topic_seq (topic, last_seq) VALUES ($1, 1)
             ON CONFLICT (topic) DO UPDATE SET last_seq = one_topic_seq.last_seq + 1
             RETURNING last_seq",
        )
        .bind(&event.topic)
        .fetch_one(&mut *tx)
        .await
        .map_err(DbError::sql)?
        .try_get("last_seq")
        .map_err(DbError::sql)?;

        // Consumers read `(xid, id)`, so the ids of one transaction must sort as they were written.
        // An order within this process is enough: a transaction has one connection, and that
        // connection belongs to one process.
        let id = ordered_ulid();
        let created_at: OffsetDateTime = sqlx::query(
            "INSERT INTO one_outbox (id, topic, seq, event_type, data)
             VALUES ($1, $2, $3, $4, $5) RETURNING created_at",
        )
        .bind(id.to_string())
        .bind(&event.topic)
        .bind(seq)
        .bind(&event.event_type)
        .bind(&event.data)
        .fetch_one(&mut *tx)
        .await
        .map_err(DbError::sql)?
        .try_get("created_at")
        .map_err(DbError::sql)?;

        Ok(OutboxRow {
            id,
            seq,
            topic: event.topic.clone(),
            event_type: event.event_type.clone(),
            data: event.data.clone(),
            created_at,
        })
    }

    /// Undelivered rows in commit order, oldest first.
    ///
    /// # Errors
    /// [`DbError::Sql`] if the query fails.
    pub async fn undispatched(conn: &mut PgConnection, limit: i64) -> DbResult<Vec<OutboxRow>> {
        let rows = sqlx::query(
            "SELECT id, seq, topic, event_type, data, created_at FROM one_outbox
             WHERE dispatched_at IS NULL ORDER BY id LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&mut *conn)
        .await
        .map_err(DbError::sql)?;
        rows.iter().map(parse_row).collect()
    }

    /// A topic's history after `after_seq`, for a resuming subscriber.
    ///
    /// # Errors
    /// [`DbError::Sql`] if the query fails.
    pub async fn replay(
        conn: &mut PgConnection,
        topic: &str,
        after_seq: i64,
        limit: i64,
    ) -> DbResult<Vec<OutboxRow>> {
        let rows = sqlx::query(
            "SELECT id, seq, topic, event_type, data, created_at FROM one_outbox
             WHERE topic = $1 AND seq > $2 ORDER BY seq LIMIT $3",
        )
        .bind(topic)
        .bind(after_seq)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await
        .map_err(DbError::sql)?;
        rows.iter().map(parse_row).collect()
    }

    /// Marks rows delivered. Idempotent.
    ///
    /// # Errors
    /// [`DbError::Sql`] if the update fails.
    pub async fn mark_dispatched(conn: &mut PgConnection, ids: &[Ulid]) -> DbResult<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let as_text: Vec<String> = ids.iter().map(ToString::to_string).collect();
        let result = sqlx::query(
            "UPDATE one_outbox SET dispatched_at = now()
             WHERE id = ANY($1) AND dispatched_at IS NULL",
        )
        .bind(&as_text)
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
        Ok(result.rows_affected())
    }

    /// Seconds since the oldest undelivered row was written — the real-time lag metric.
    ///
    /// # Errors
    /// [`DbError::Sql`] if the query fails.
    pub async fn lag_seconds(conn: &mut PgConnection) -> DbResult<f64> {
        let row = sqlx::query(
            "SELECT COALESCE(EXTRACT(EPOCH FROM now() - MIN(created_at)), 0)::float8 AS lag
             FROM one_outbox WHERE dispatched_at IS NULL",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::sql)?;
        row.try_get("lag").map_err(DbError::sql)
    }
}

/// Where a durable consumer is in the outbox: the writing transaction and the id of the last event
/// it was handed. Consumers read events in `(xid, id)` order (see [`read_after`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerCursor {
    /// The writing transaction (`xid8`, as text).
    pub xid: String,
    /// The last event's id in it (empty: before every event of that transaction).
    pub id: String,
}

/// A consumer's cursor (`None` = never ran). A cursor saved before cursors carried the transaction
/// (an id alone) restarts at the oldest transaction that wrote an event after that id, or the
/// oldest still running: it may be handed a few events again, never miss one.
///
/// # Errors
/// [`DbError::Sql`] if the query fails.
pub async fn consumer_offset(
    conn: &mut PgConnection,
    consumer: &str,
) -> DbResult<Option<ConsumerCursor>> {
    let row = sqlx::query(
        "SELECT COALESCE(c.last_xid,
                         LEAST(pg_snapshot_xmin(pg_current_snapshot()),
                               (SELECT o.xid FROM one_outbox o WHERE o.id > c.last_id
                                 ORDER BY o.xid LIMIT 1)))::text AS xid,
                CASE WHEN c.last_xid IS NULL THEN '' ELSE c.last_id END AS last_id
           FROM one_consumer_offsets c WHERE c.consumer = $1",
    )
    .bind(consumer)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|r| {
        Ok(ConsumerCursor {
            xid: r.try_get("xid").map_err(DbError::sql)?,
            id: r.try_get("last_id").map_err(DbError::sql)?,
        })
    })
    .transpose()
}

/// Advances a consumer's cursor.
///
/// # Errors
/// [`DbError::Sql`] if the upsert fails.
pub async fn set_consumer_offset(
    conn: &mut PgConnection,
    consumer: &str,
    cursor: &ConsumerCursor,
) -> DbResult<()> {
    sqlx::query(
        "INSERT INTO one_consumer_offsets (consumer, last_xid, last_id) VALUES ($1, $2::xid8, $3)
         ON CONFLICT (consumer) DO UPDATE
           SET last_xid = EXCLUDED.last_xid, last_id = EXCLUDED.last_id, updated_at = now()",
    )
    .bind(consumer)
    .bind(&cursor.xid)
    .bind(&cursor.id)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(())
}

/// Committed events after `after`, in `(xid, id)` order, each with its own cursor: a durable
/// consumer's next batch.
///
/// Only events whose writing transaction is below this statement's snapshot `xmin` are read. Every
/// such transaction has finished, and every one still running or yet to start has an xid at or
/// above it, so no event can later commit behind the cursor. Ids alone could not promise that: they
/// are minted inside the writing transaction, which may commit long after. The price is that a
/// long-running writing transaction anywhere holds every consumer back until it ends: events wait,
/// none is lost ([`consumer_lags`] shows it).
///
/// `ORDER BY` names the table's columns: the text form selected beside them would sort `1000`
/// before `999`. The scan starts at the cursor in `one_outbox_xid_id`.
///
/// # Errors
/// [`DbError::Sql`] if the query fails.
pub async fn read_after(
    conn: &mut PgConnection,
    after: &ConsumerCursor,
    limit: i64,
) -> DbResult<Vec<(ConsumerCursor, OutboxRow)>> {
    let rows = sqlx::query(
        "SELECT xid::text AS xid_text, id, seq, topic, event_type, data, created_at
           FROM one_outbox
          WHERE xid >= $1::xid8
            AND (xid, id) > ($1::xid8, $2)
            AND xid < pg_snapshot_xmin(pg_current_snapshot())
          ORDER BY one_outbox.xid, one_outbox.id LIMIT $3",
    )
    .bind(&after.xid)
    .bind(&after.id)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|r| {
            let row = parse_row(r)?;
            let cursor = ConsumerCursor {
                xid: r.try_get("xid_text").map_err(DbError::sql)?,
                id: row.id.to_string(),
            };
            Ok((cursor, row))
        })
        .collect()
}

/// Where a new consumer starts: at the oldest transaction still running (or the next to start). It
/// handles every event of a transaction that had not finished, and none of one that had, bar a few
/// that committed out of order, which it may also see.
///
/// # Errors
/// [`DbError::Sql`] if the query fails.
pub async fn consumer_start(conn: &mut PgConnection) -> DbResult<ConsumerCursor> {
    let xid: String = sqlx::query("SELECT pg_snapshot_xmin(pg_current_snapshot())::text AS xid")
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::sql)?
        .try_get("xid")
        .map_err(DbError::sql)?;
    Ok(ConsumerCursor {
        xid,
        id: String::new(),
    })
}

/// Seconds the next event each consumer has yet to be handed has waited (`0` when it is caught up),
/// by consumer. A consumer that falls behind shows here, and so does a long-running writing
/// transaction that holds every consumer back ([`read_after`]).
///
/// # Errors
/// [`DbError::Sql`] if the query fails.
pub async fn consumer_lags(conn: &mut PgConnection) -> DbResult<Vec<(String, f64)>> {
    let rows = sqlx::query(
        "SELECT c.consumer,
                COALESCE(EXTRACT(EPOCH FROM now() - (
                  SELECT o.created_at FROM one_outbox o
                   WHERE o.xid >= c.last_xid AND (o.xid, o.id) > (c.last_xid, c.last_id)
                   ORDER BY o.xid, o.id LIMIT 1)), 0)::float8 AS lag
           FROM one_consumer_offsets c WHERE c.last_xid IS NOT NULL ORDER BY c.consumer",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|r| {
            Ok((
                r.try_get("consumer").map_err(DbError::sql)?,
                r.try_get("lag").map_err(DbError::sql)?,
            ))
        })
        .collect()
}

/// Whether `cursor` is ahead of this database's transaction counter. That happens only when the
/// database was restored from a dump or moved by logical replication: its new transactions then
/// sort behind every cursor, and no consumer would ever see their events.
///
/// Such a move is planned, not recovered from: stop `serve`, let every durable consumer catch up
/// (`one_consumer_lag_seconds` at 0), then stop the workers too (their jobs write events) and
/// dump. After the restore, before starting anything, put every event and cursor at xid `0`, each
/// cursor after the last event:
///
/// ```sql
/// UPDATE one_outbox SET xid = '0';
/// UPDATE one_consumer_offsets
///    SET last_xid = '0', last_id = COALESCE((SELECT max(id) FROM one_outbox), '');
/// ```
///
/// The log drains follow the same order and have steps of their own: `Position` in
/// `crates/plugins/logs/src/drains.rs`.
///
/// # Errors
/// [`DbError::Sql`] if the query fails.
pub async fn cursor_ahead(conn: &mut PgConnection, cursor: &ConsumerCursor) -> DbResult<bool> {
    // Strictly: an idle database's `xmin` is its `xmax`, and a new cursor starts at `xmin`.
    sqlx::query("SELECT $1::xid8 > pg_snapshot_xmax(pg_current_snapshot()) AS ahead")
        .bind(&cursor.xid)
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::sql)?
        .try_get("ahead")
        .map_err(DbError::sql)
}

fn parse_row(row: &sqlx::postgres::PgRow) -> DbResult<OutboxRow> {
    let id: String = row.try_get("id").map_err(DbError::sql)?;
    Ok(OutboxRow {
        id: Ulid::from_string(&id)
            .map_err(|e| DbError::Sql(format!("outbox row has a malformed ULID `{id}`: {e}")))?,
        seq: row.try_get("seq").map_err(DbError::sql)?,
        topic: row.try_get("topic").map_err(DbError::sql)?,
        event_type: row.try_get("event_type").map_err(DbError::sql)?,
        data: row.try_get("data").map_err(DbError::sql)?,
        created_at: row.try_get("created_at").map_err(DbError::sql)?,
    })
}

/// A job a worker claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedJob {
    /// Row id.
    pub id: i64,
    /// The handler's identifier.
    pub kind: String,
    /// Handler-defined arguments.
    pub payload: serde_json::Value,
    /// How many times it has been claimed, this claim included.
    pub attempts: i32,
}

/// The statement [`claim_job`] runs (`$1`: the kinds); its plan is checked in the integration tests.
pub const CLAIM_JOB: &str = "WITH fresh AS (
             SELECT id, COALESCE(run_at, created_at) AS due FROM one_job
              WHERE claimed_at IS NULL AND completed_at IS NULL AND parked_at IS NULL
                AND COALESCE(run_at, created_at) <= now()
                AND kind = ANY($1)
              ORDER BY COALESCE(run_at, created_at), id
              LIMIT 1
                FOR UPDATE SKIP LOCKED
         ), dead AS (
             SELECT id, COALESCE(run_at, created_at) AS due FROM one_job
              WHERE claimed_at IS NOT NULL AND claimed_at < now() - interval '5 minutes'
                AND completed_at IS NULL AND parked_at IS NULL
                AND kind = ANY($1)
              ORDER BY claimed_at, id
              LIMIT 1
                FOR UPDATE SKIP LOCKED
         )
         UPDATE one_job SET claimed_at = now(), attempts = attempts + 1
          WHERE id = (SELECT id FROM (SELECT id, due FROM fresh
                                      UNION ALL SELECT id, due FROM dead) next
                       ORDER BY due, id LIMIT 1)
         RETURNING id, kind, payload, attempts";

/// Claims one due job, or returns `None`.
///
/// First due, first served across every kind (spec 038 / H17): a job queued with no time is due
/// when it was made, so one plugin's backlog of untimed jobs does not hold back another's due jobs.
/// `FOR UPDATE SKIP LOCKED` lets many workers drain the queue concurrently without coordinating. A
/// claim older than five minutes belongs to a worker that died mid-job; its transaction rolled back
/// with it, so re-claiming is safe. `kinds` restricts the claim to handlers this worker has. Each
/// of the two candidates (the earliest due unclaimed job, the oldest dead claim) is found through
/// an index of its own (`one_job_due`, `one_job_claimed`), and the earlier due wins.
///
/// # Errors
/// [`DbError::Sql`] if the query fails.
pub async fn claim_job(conn: &mut PgConnection, kinds: &[String]) -> DbResult<Option<ClaimedJob>> {
    let row = sqlx::query(CLAIM_JOB)
        .bind(kinds)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::sql)?;

    row.map(|row| {
        Ok(ClaimedJob {
            id: row.try_get("id").map_err(DbError::sql)?,
            kind: row.try_get("kind").map_err(DbError::sql)?,
            payload: row.try_get("payload").map_err(DbError::sql)?,
            attempts: row.try_get("attempts").map_err(DbError::sql)?,
        })
    })
    .transpose()
}

/// Marks a claimed job finished.
///
/// # Errors
/// [`DbError::Sql`] if the update fails.
pub async fn complete_job(conn: &mut PgConnection, id: i64) -> DbResult<()> {
    sqlx::query("UPDATE one_job SET completed_at = now(), last_error = NULL WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(())
}

/// Marks a claimed job finished, keeping only `payload` of what it was given (a handler whose
/// payload must not outlive the work).
///
/// # Errors
/// [`DbError::Sql`] if the update fails.
pub async fn complete_job_keeping(
    conn: &mut PgConnection,
    id: i64,
    payload: &serde_json::Value,
) -> DbResult<()> {
    sqlx::query(
        "UPDATE one_job SET completed_at = now(), last_error = NULL, payload = $2 WHERE id = $1",
    )
    .bind(id)
    .bind(payload)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(())
}

/// Enqueues a job inside the caller's transaction.
///
/// # Errors
/// [`DbError::Sql`] if the insert fails.
pub async fn enqueue_job(tx: &mut PgConnection, job: &JobSpec) -> DbResult<i64> {
    sqlx::query("INSERT INTO one_job (kind, payload, run_at) VALUES ($1, $2, $3) RETURNING id")
        .bind(&job.kind)
        .bind(&job.payload)
        .bind(job.run_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(DbError::sql)?
        .try_get("id")
        .map_err(DbError::sql)
}

/// Enqueues a job **at most once** for `dedupe_key`. Returns `None` when a job already holds the
/// key — a success: the work is already queued or done. The partial unique index decides, so two
/// concurrent callers on separate connections cannot both insert.
///
/// # Errors
/// [`DbError::Sql`] if the insert fails.
pub async fn enqueue_job_once(
    tx: &mut PgConnection,
    job: &JobSpec,
    dedupe_key: &str,
) -> DbResult<Option<i64>> {
    let row = sqlx::query(
        "INSERT INTO one_job (kind, payload, run_at, dedupe_key) VALUES ($1, $2, $3, $4)
         ON CONFLICT (dedupe_key) WHERE dedupe_key IS NOT NULL DO NOTHING
         RETURNING id",
    )
    .bind(&job.kind)
    .bind(&job.payload)
    .bind(job.run_at)
    .bind(dedupe_key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    row.map(|row| row.try_get("id").map_err(DbError::sql))
        .transpose()
}

/// Releases a failed job back to the queue after an exponential backoff.
///
/// # Errors
/// [`DbError::Sql`] if the update fails.
pub async fn release_job_with_backoff(
    conn: &mut PgConnection,
    id: i64,
    attempts: i32,
    error: &str,
) -> DbResult<()> {
    sqlx::query(
        "UPDATE one_job SET claimed_at = NULL, last_error = $2,
                run_at = now() + make_interval(secs => $3)
         WHERE id = $1",
    )
    .bind(id)
    .bind(error)
    .bind(f64::from(backoff_seconds(attempts)))
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(())
}

/// Stops a job permanently and records why. Parked is **not** completed: the work did not happen,
/// and the row stays visible to an operator.
///
/// # Errors
/// [`DbError::Sql`] if the update fails.
pub async fn park_job(conn: &mut PgConnection, id: i64, error: &str) -> DbResult<()> {
    sqlx::query("UPDATE one_job SET parked_at = now(), last_error = $2 WHERE id = $1")
        .bind(id)
        .bind(error)
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(())
}

/// How many jobs are parked — an operator metric.
///
/// # Errors
/// [`DbError::Sql`] if the query fails.
pub async fn parked_job_count(conn: &mut PgConnection) -> DbResult<i64> {
    sqlx::query("SELECT count(*) AS n FROM one_job WHERE parked_at IS NOT NULL")
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::sql)?
        .try_get("n")
        .map_err(DbError::sql)
}

/// The first retry waits this long.
pub const BACKOFF_BASE_SECONDS: i32 = 15;
/// No retry waits longer than this.
pub const BACKOFF_CAP_SECONDS: i32 = 600;

/// The delay before retry number `attempts`: doubling from the base, capped.
#[must_use]
pub const fn backoff_seconds(attempts: i32) -> i32 {
    let exponent = if attempts <= 1 { 0 } else { attempts - 1 };
    if exponent >= 16 {
        return BACKOFF_CAP_SECONDS;
    }
    let delay = BACKOFF_BASE_SECONDS << exponent;
    if delay > BACKOFF_CAP_SECONDS {
        BACKOFF_CAP_SECONDS
    } else {
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::{BACKOFF_BASE_SECONDS, BACKOFF_CAP_SECONDS, CORE_MIGRATIONS, backoff_seconds};

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff_seconds(1), BACKOFF_BASE_SECONDS);
        assert_eq!(backoff_seconds(2), BACKOFF_BASE_SECONDS * 2);
        assert_eq!(backoff_seconds(3), BACKOFF_BASE_SECONDS * 4);
        assert_eq!(backoff_seconds(30), BACKOFF_CAP_SECONDS);
        assert_eq!(backoff_seconds(0), BACKOFF_BASE_SECONDS);
    }

    /// A migration file that is not registered does not exist as far as the database is concerned,
    /// and nothing else fails. This reads the directory and requires every `.sql` to be listed.
    #[test]
    fn every_migration_file_is_registered() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let registered: Vec<&str> = CORE_MIGRATIONS.iter().map(|m| m.name).collect();
        for entry in std::fs::read_dir(dir).expect("migrations dir") {
            let name = entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .to_string();
            if let Some(stem) = name.strip_suffix(".sql") {
                let logical = stem.split_once('_').map_or(stem, |(_, rest)| rest);
                assert!(
                    registered.contains(&logical),
                    "{name} exists on disk but is not in CORE_MIGRATIONS"
                );
            }
        }
    }

    #[test]
    fn versions_are_ascending() {
        assert!(super::core_migration_set().is_well_ordered());
    }
}
