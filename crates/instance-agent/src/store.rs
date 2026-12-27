//! The runtime's state (IA §2.1, §7.1, §9.3): SQLite in WAL mode on the data volume. Every state
//! change is written here first and acted on after, so a crash cannot lose a transition. Tables:
//! `kv`, `tasks`, `outbox` (durable up frames, monotonic `seq`), `meter_spool`, `diary`,
//! `handled_down` (down frame ids, 7 days), `actions` (pending gated actions per task).

use std::path::Path;
use std::str::FromStr as _;

use anyhow::Context as _;
use ever_one_instance_proto::link::{Body, FRAME_VERSION, Frame};
use ever_one_instance_proto::routes::MeterEvent;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row as _, SqliteConnection, SqlitePool};
use time::OffsetDateTime;

const MIGRATIONS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS tasks (
        task_id TEXT PRIMARY KEY,
        state TEXT NOT NULL,
        priority INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        assign TEXT NOT NULL,
        run_id TEXT,
        session_ref TEXT,
        attempts INTEGER NOT NULL DEFAULT 0,
        working_ms INTEGER NOT NULL DEFAULT 0,
        reason TEXT NOT NULL DEFAULT '',
        fingerprint TEXT NOT NULL DEFAULT '',
        fingerprint_count INTEGER NOT NULL DEFAULT 0,
        resumed INTEGER NOT NULL DEFAULT 0,
        updated_at TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS outbox (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        id TEXT NOT NULL,
        ts TEXT NOT NULL,
        body TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS meter_spool (
        boot_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        event_id TEXT NOT NULL UNIQUE,
        kind TEXT NOT NULL,
        payload TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        PRIMARY KEY (boot_id, seq))",
    "CREATE TABLE IF NOT EXISTS diary (
        hour_start TEXT PRIMARY KEY,
        record TEXT NOT NULL,
        sent_revision INTEGER NOT NULL DEFAULT 0)",
    "CREATE TABLE IF NOT EXISTS handled_down (id TEXT PRIMARY KEY, at TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS actions (
        action_id TEXT PRIMARY KEY,
        task_id TEXT NOT NULL,
        kind TEXT NOT NULL,
        status TEXT NOT NULL,
        created_at TEXT NOT NULL)",
];

/// The store.
#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
}

fn ts(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn parse_ts(s: &str) -> OffsetDateTime {
    OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// A task row (IA §7.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRow {
    /// The task.
    pub task_id: String,
    /// `queued`, `briefing`, `working`, `waiting_client`, `waiting_operator`, `review`, `done`,
    /// `failed`, `cancelled`.
    pub state: String,
    /// 0 urgent, 1 normal, 2 low.
    pub priority: i64,
    /// When it was assigned.
    pub created_at: OffsetDateTime,
    /// The `task.assign` payload (JSON).
    pub assign: String,
    /// The current run.
    pub run_id: Option<String>,
    /// The runtime's session reference (for resume).
    pub session_ref: Option<String>,
    /// Attempts so far.
    pub attempts: i64,
    /// Accumulated working milliseconds.
    pub working_ms: i64,
    /// The last transition's reason.
    pub reason: String,
    /// The last failure's fingerprint.
    pub fingerprint: String,
    /// How many times in a row.
    pub fingerprint_count: i64,
    /// The task has worked before (the next start is a resume).
    pub resumed: bool,
}

impl TaskRow {
    fn from_row(r: &sqlx::sqlite::SqliteRow) -> sqlx::Result<Self> {
        Ok(Self {
            task_id: r.try_get("task_id")?,
            state: r.try_get("state")?,
            priority: r.try_get("priority")?,
            created_at: parse_ts(&r.try_get::<String, _>("created_at")?),
            assign: r.try_get("assign")?,
            run_id: r.try_get("run_id")?,
            session_ref: r.try_get("session_ref")?,
            attempts: r.try_get("attempts")?,
            working_ms: r.try_get("working_ms")?,
            reason: r.try_get("reason")?,
            fingerprint: r.try_get("fingerprint")?,
            fingerprint_count: r.try_get("fingerprint_count")?,
            resumed: r.try_get::<i64, _>("resumed")? != 0,
        })
    }

    /// Whether the task still counts (not `done`, `failed` or `cancelled`).
    #[must_use]
    pub fn active(&self) -> bool {
        !matches!(self.state.as_str(), "done" | "failed" | "cancelled")
    }
}

impl Store {
    /// Opens (creating) the database.
    ///
    /// # Errors
    /// The file cannot be opened or migrated.
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
            .context("the database path")?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .with_context(|| format!("open {}", path.display()))?;
        for sql in MIGRATIONS {
            sqlx::query(sqlx::AssertSqlSafe(*sql))
                .execute(&pool)
                .await
                .context("migrate the state database")?;
        }
        Ok(Self { pool })
    }

    /// The pool.
    #[must_use]
    pub const fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// A transaction (one per state change).
    ///
    /// # Errors
    /// SQLite.
    pub async fn begin(&self) -> sqlx::Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        self.pool.begin().await
    }

    // ── kv ──────────────────────────────────────────────────────────────────────────────────────

    /// A value.
    ///
    /// # Errors
    /// SQLite.
    pub async fn kv(&self, key: &str) -> sqlx::Result<Option<String>> {
        sqlx::query_scalar("SELECT value FROM kv WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
    }

    /// Sets a value.
    ///
    /// # Errors
    /// SQLite.
    pub async fn set_kv(conn: &mut SqliteConnection, key: &str, value: &str) -> sqlx::Result<()> {
        sqlx::query("INSERT INTO kv (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(key)
            .bind(value)
            .execute(conn)
            .await
            .map(|_| ())
    }

    // ── outbox ──────────────────────────────────────────────────────────────────────────────────

    /// Writes a durable up frame; returns its `seq`.
    ///
    /// # Errors
    /// SQLite or serialisation.
    pub async fn outbox_push(conn: &mut SqliteConnection, body: &Body) -> anyhow::Result<u64> {
        let seq: i64 =
            sqlx::query_scalar("INSERT INTO outbox (id, ts, body) VALUES (?, ?, ?) RETURNING seq")
                .bind(ulid::Ulid::new().to_string())
                .bind(ts(OffsetDateTime::now_utc()))
                .bind(serde_json::to_string(body)?)
                .fetch_one(conn)
                .await?;
        Ok(u64::try_from(seq).unwrap_or_default())
    }

    /// The durable frames after `seq`, oldest first.
    ///
    /// # Errors
    /// SQLite or a stored frame that no longer parses.
    pub async fn outbox_after(&self, seq: u64, limit: i64) -> anyhow::Result<Vec<Frame>> {
        let rows =
            sqlx::query("SELECT seq, id, ts, body FROM outbox WHERE seq > ? ORDER BY seq LIMIT ?")
                .bind(i64::try_from(seq).unwrap_or(i64::MAX))
                .bind(limit)
                .fetch_all(&self.pool)
                .await?;
        rows.iter()
            .map(|r| {
                let body: Body = serde_json::from_str(&r.try_get::<String, _>("body")?)?;
                Ok(Frame {
                    v: FRAME_VERSION,
                    id: r.try_get("id")?,
                    seq: Some(u64::try_from(r.try_get::<i64, _>("seq")?).unwrap_or_default()),
                    ts: parse_ts(&r.try_get::<String, _>("ts")?),
                    body,
                })
            })
            .collect()
    }

    /// Deletes what the controller persisted (`uack`).
    ///
    /// # Errors
    /// SQLite.
    pub async fn outbox_ack(&self, up_to: u64) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM outbox WHERE seq <= ?")
            .bind(i64::try_from(up_to).unwrap_or(i64::MAX))
            .execute(&self.pool)
            .await
            .map(|_| ())
    }

    /// Frames waiting, and the newest `seq` ever used.
    ///
    /// # Errors
    /// SQLite.
    pub async fn outbox_state(&self) -> sqlx::Result<(u64, u64)> {
        let depth: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox")
            .fetch_one(&self.pool)
            .await?;
        let head: i64 = sqlx::query_scalar(
            "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name = 'outbox'), 0)",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok((
            u64::try_from(depth).unwrap_or_default(),
            u64::try_from(head).unwrap_or_default(),
        ))
    }

    // ── meter spool ─────────────────────────────────────────────────────────────────────────────

    /// Spools a meter event (in the transaction of its transition, IA §9.2 rule 1).
    ///
    /// # Errors
    /// SQLite or serialisation.
    pub async fn spool_push(conn: &mut SqliteConnection, event: &MeterEvent) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO meter_spool (boot_id, seq, event_id, kind, payload, created_at) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(&event.boot_id)
            .bind(i64::try_from(event.seq).unwrap_or(i64::MAX))
            .bind(&event.event_id)
            .bind(serde_json::to_value(event.kind)?.as_str().unwrap_or_default().to_owned())
            .bind(serde_json::to_string(event)?)
            .bind(OffsetDateTime::now_utc().unix_timestamp())
            .execute(conn)
            .await?;
        Ok(())
    }

    /// The next replay batch in (`boot_id`, `seq`) order, at most `limit` events and `max_bytes`.
    ///
    /// # Errors
    /// SQLite or a stored event that no longer parses.
    pub async fn spool_batch(
        &self,
        limit: usize,
        max_bytes: usize,
    ) -> anyhow::Result<Vec<MeterEvent>> {
        let rows = sqlx::query("SELECT payload FROM meter_spool ORDER BY rowid LIMIT ?")
            .bind(i64::try_from(limit).unwrap_or(500))
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::new();
        let mut bytes = 0;
        for r in rows {
            let payload: String = r.try_get("payload")?;
            if bytes + payload.len() > max_bytes && !out.is_empty() {
                break;
            }
            bytes += payload.len();
            out.push(serde_json::from_str(&payload)?);
        }
        Ok(out)
    }

    /// Deletes what the controller acknowledged (`acked[boot_id]`), and the events it rejected.
    ///
    /// # Errors
    /// SQLite.
    pub async fn spool_ack(
        &self,
        boot_id: &str,
        up_to: u64,
        rejected: &[String],
    ) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM meter_spool WHERE boot_id = ? AND seq <= ?")
            .bind(boot_id)
            .bind(i64::try_from(up_to).unwrap_or(i64::MAX))
            .execute(&self.pool)
            .await?;
        for id in rejected {
            sqlx::query("DELETE FROM meter_spool WHERE event_id = ?")
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    /// Events waiting.
    ///
    /// # Errors
    /// SQLite.
    pub async fn spool_depth(&self) -> sqlx::Result<u64> {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM meter_spool")
            .fetch_one(&self.pool)
            .await?;
        Ok(u64::try_from(n).unwrap_or_default())
    }

    /// IA §9.3: at capacity the oldest heartbeats go first; transitions are never dropped. Also
    /// drops what is older than `max_age_days` (heartbeats only). Returns how many were dropped.
    ///
    /// # Errors
    /// SQLite.
    pub async fn spool_trim(&self, max_events: u64, max_age_days: u64) -> sqlx::Result<u64> {
        let cutoff = OffsetDateTime::now_utc()
            - time::Duration::days(i64::try_from(max_age_days).unwrap_or(7));
        let aged =
            sqlx::query("DELETE FROM meter_spool WHERE kind = 'heartbeat' AND created_at < ?")
                .bind(cutoff.unix_timestamp())
                .execute(&self.pool)
                .await?
                .rows_affected();
        let depth = self.spool_depth().await?;
        let over = depth.saturating_sub(max_events);
        let mut dropped = aged;
        if over > 0 {
            dropped += sqlx::query(
                "DELETE FROM meter_spool WHERE rowid IN (SELECT rowid FROM meter_spool WHERE kind = 'heartbeat' ORDER BY rowid LIMIT ?)",
            )
            .bind(i64::try_from(over).unwrap_or(i64::MAX))
            .execute(&self.pool)
            .await?
            .rows_affected();
        }
        Ok(dropped)
    }

    // ── tasks ───────────────────────────────────────────────────────────────────────────────────

    /// Inserts or replaces a task row.
    ///
    /// # Errors
    /// SQLite.
    pub async fn task_put(conn: &mut SqliteConnection, t: &TaskRow) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO tasks (task_id, state, priority, created_at, assign, run_id, session_ref, attempts,
                 working_ms, reason, fingerprint, fingerprint_count, resumed, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(task_id) DO UPDATE SET state = excluded.state, run_id = excluded.run_id,
                 session_ref = excluded.session_ref, attempts = excluded.attempts, working_ms = excluded.working_ms,
                 reason = excluded.reason, fingerprint = excluded.fingerprint,
                 fingerprint_count = excluded.fingerprint_count, resumed = excluded.resumed,
                 updated_at = excluded.updated_at",
        )
        .bind(&t.task_id)
        .bind(&t.state)
        .bind(t.priority)
        .bind(ts(t.created_at))
        .bind(&t.assign)
        .bind(&t.run_id)
        .bind(&t.session_ref)
        .bind(t.attempts)
        .bind(t.working_ms)
        .bind(&t.reason)
        .bind(&t.fingerprint)
        .bind(t.fingerprint_count)
        .bind(i64::from(t.resumed))
        .bind(ts(OffsetDateTime::now_utc()))
        .execute(conn)
        .await
        .map(|_| ())
    }

    /// Every task still active, in queue order (priority, then age).
    ///
    /// # Errors
    /// SQLite.
    pub async fn tasks_active(&self) -> sqlx::Result<Vec<TaskRow>> {
        let rows = sqlx::query(
            "SELECT * FROM tasks WHERE state NOT IN ('done', 'failed', 'cancelled') ORDER BY priority, created_at",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(TaskRow::from_row).collect()
    }

    /// One task.
    ///
    /// # Errors
    /// SQLite.
    pub async fn task(&self, task_id: &str) -> sqlx::Result<Option<TaskRow>> {
        let row = sqlx::query("SELECT * FROM tasks WHERE task_id = ?")
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(TaskRow::from_row).transpose()
    }

    // ── down frames ─────────────────────────────────────────────────────────────────────────────

    /// Whether a down frame was handled already (idempotency by `id`, 7 days).
    ///
    /// # Errors
    /// SQLite.
    pub async fn handled(&self, id: &str) -> sqlx::Result<bool> {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM handled_down WHERE id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        Ok(n > 0)
    }

    /// Marks a down frame handled (in the transaction of what it caused).
    ///
    /// # Errors
    /// SQLite.
    pub async fn mark_handled(conn: &mut SqliteConnection, id: &str) -> sqlx::Result<()> {
        sqlx::query("INSERT OR IGNORE INTO handled_down (id, at) VALUES (?, ?)")
            .bind(id)
            .bind(ts(OffsetDateTime::now_utc()))
            .execute(conn)
            .await
            .map(|_| ())
    }

    /// Forgets handled ids older than 7 days.
    ///
    /// # Errors
    /// SQLite.
    pub async fn prune_handled(&self) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM handled_down WHERE at < ?")
            .bind(ts(OffsetDateTime::now_utc() - time::Duration::days(7)))
            .execute(&self.pool)
            .await
            .map(|_| ())
    }

    // ── actions ─────────────────────────────────────────────────────────────────────────────────

    /// Records an action and its status (`executed`, `queued`, `refused`, then the result's).
    ///
    /// # Errors
    /// SQLite.
    pub async fn action_put(
        conn: &mut SqliteConnection,
        action_id: &str,
        task_id: &str,
        kind: &str,
        status: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO actions (action_id, task_id, kind, status, created_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(action_id) DO UPDATE SET status = excluded.status",
        )
        .bind(action_id)
        .bind(task_id)
        .bind(kind)
        .bind(status)
        .bind(ts(OffsetDateTime::now_utc()))
        .execute(conn)
        .await
        .map(|_| ())
    }

    /// A task's actions still waiting for a decision.
    ///
    /// # Errors
    /// SQLite.
    pub async fn pending_actions(&self, task_id: &str) -> sqlx::Result<Vec<String>> {
        sqlx::query_scalar("SELECT action_id FROM actions WHERE task_id = ? AND status = 'queued'")
            .bind(task_id)
            .fetch_all(&self.pool)
            .await
    }

    // ── diary ───────────────────────────────────────────────────────────────────────────────────

    /// The diary record of an hour (JSON) and the revision last sent.
    ///
    /// # Errors
    /// SQLite.
    pub async fn diary(&self, hour: &str) -> sqlx::Result<Option<(String, i64)>> {
        let row = sqlx::query("SELECT record, sent_revision FROM diary WHERE hour_start = ?")
            .bind(hour)
            .fetch_optional(&self.pool)
            .await?;
        row.map(|r| Ok((r.try_get("record")?, r.try_get("sent_revision")?)))
            .transpose()
    }

    /// Stores an hour's record.
    ///
    /// # Errors
    /// SQLite.
    pub async fn diary_put(
        conn: &mut SqliteConnection,
        hour: &str,
        record: &str,
        sent_revision: i64,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO diary (hour_start, record, sent_revision) VALUES (?, ?, ?)
             ON CONFLICT(hour_start) DO UPDATE SET record = excluded.record, sent_revision = excluded.sent_revision",
        )
        .bind(hour)
        .bind(record)
        .bind(sent_revision)
        .execute(conn)
        .await
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_instance_proto::link::{Alert, Body};
    use ever_one_instance_proto::routes::{InstanceState, MeterEvent, MeterKind, RuntimeKind};

    use super::Store;

    fn event(boot: &str, seq: u64, kind: MeterKind) -> MeterEvent {
        MeterEvent {
            schema: ever_one_instance_proto::routes::METER_SCHEMA.to_owned(),
            event_id: ulid::Ulid::new().to_string(),
            instance_id: "i".into(),
            boot_id: boot.into(),
            seq,
            kind,
            state: InstanceState::Working,
            prev_state: None,
            reason: None,
            task_id: Some("t".into()),
            occurred_at: time::OffsetDateTime::now_utc(),
            mono_ms: seq * 1000,
            release: "r@1".into(),
            runtime: RuntimeKind::ClaudeCode,
        }
    }

    async fn store() -> (Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ia-store-{}", ulid::Ulid::new()));
        (Store::open(&dir.join("state.sqlite")).await.unwrap(), dir)
    }

    #[tokio::test]
    async fn the_outbox_keeps_order_and_forgets_acked_frames() {
        let (s, dir) = store().await;
        let mut tx = s.begin().await.unwrap();
        for code in ["a", "b", "c"] {
            Store::outbox_push(
                &mut tx,
                &Body::Alert(Alert {
                    code: code.into(),
                    severity: "info".into(),
                    task_id: None,
                    detail: serde_json::Value::Null,
                }),
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
        let frames = s.outbox_after(0, 10).await.unwrap();
        assert_eq!(
            frames.iter().map(|f| f.seq.unwrap()).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        s.outbox_ack(2).await.unwrap();
        assert_eq!(s.outbox_after(0, 10).await.unwrap().len(), 1);
        assert_eq!(
            s.outbox_state().await.unwrap(),
            (1, 3),
            "the head seq is never reused"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// IA §9.3: heartbeats are dropped first; transitions never.
    #[tokio::test]
    async fn the_spool_drops_heartbeats_first() {
        let (s, dir) = store().await;
        let mut tx = s.begin().await.unwrap();
        Store::spool_push(&mut tx, &event("b1", 1, MeterKind::StateChange))
            .await
            .unwrap();
        for seq in 2..=5 {
            Store::spool_push(&mut tx, &event("b1", seq, MeterKind::Heartbeat))
                .await
                .unwrap();
        }
        Store::spool_push(&mut tx, &event("b1", 6, MeterKind::StateChange))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(s.spool_trim(3, 7).await.unwrap(), 3);
        let left = s.spool_batch(500, 512 * 1024).await.unwrap();
        assert_eq!(
            left.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![1, 5, 6]
        );
        s.spool_ack("b1", 5, &[]).await.unwrap();
        assert_eq!(s.spool_depth().await.unwrap(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
