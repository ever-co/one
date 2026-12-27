//! The program row and the SQL around it. Every statement takes its times from the engine's clock
//! (bound as parameters), never from `now()`, so the fake clock drives the whole engine.

use std::collections::BTreeMap;

use ever_one_core::{OneError, PendingEvent};
use ever_one_db::{DbError, OutboxWriter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;
use time::macros::datetime;

use crate::model::{Child, ProgramId, Returned, Status, WaitReason};

/// "Never, unless something wakes it": the `next_run_at` of a program parked with no time.
pub(crate) const FAR: OffsetDateTime = datetime!(2200-01-01 0:00 UTC);

/// The `NOTIFY` channel wake-ups travel on (decision 4a).
pub const WAKE_CHANNEL: &str = "one_program_wake";

/// The outbox topic of a program's events: its workspace's, or the installation's (staff).
#[must_use]
pub fn topic_for(workspace: Option<&str>) -> String {
    workspace.map_or_else(|| STAFF_TOPIC.to_owned(), |w| format!("programs:{w}"))
}

/// The topic of programs that belong to no workspace. No subscription rule names it, so only
/// staff surfaces (which read the table) see them.
pub const STAFF_TOPIC: &str = "programs-staff";

#[allow(clippy::needless_pass_by_value, reason = "the shape `map_err` passes")]
pub(crate) fn sql(error: sqlx::Error) -> OneError {
    OneError::from(DbError::from_sqlx(&error))
}

/// A suspended caller on the frame stack (decision 6a).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Frame {
    pub(crate) kind: String,
    pub(crate) then: String,
    pub(crate) state: Value,
}

/// A program row, as the engine reads and writes it.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub(crate) id: ProgramId,
    pub(crate) kind: String,
    pub(crate) owner_plugin: String,
    pub(crate) subject: Option<String>,
    pub(crate) workspace_id: Option<String>,
    pub(crate) exclusive_group: Option<String>,
    pub(crate) queued_group: Option<String>,
    pub(crate) active_kind: String,
    pub(crate) label: String,
    pub(crate) state: Value,
    pub(crate) frames: Vec<Frame>,
    pub(crate) returned: Option<Returned>,
    pub(crate) outcome: Option<Value>,
    pub(crate) status: Status,
    pub(crate) wait_reason: Option<WaitReason>,
    pub(crate) ending: Option<Status>,
    pub(crate) parent_id: Option<ProgramId>,
    pub(crate) parent_handles_failure: bool,
    pub(crate) attempts: i32,
    pub(crate) step_seq: i64,
    pub(crate) signal_seq: i64,
    pub(crate) last_error: Option<String>,
    pub(crate) lease_owner: Option<String>,
    pub(crate) lease_until: Option<OffsetDateTime>,
    pub(crate) next_run_at: OffsetDateTime,
    pub(crate) label_started_at: OffsetDateTime,
    pub(crate) waiting_since: Option<OffsetDateTime>,
    pub(crate) wait_until: Option<OffsetDateTime>,
    pub(crate) wait_window: Option<Value>,
    pub(crate) window_end: Option<OffsetDateTime>,
    pub(crate) deadline_at: Option<OffsetDateTime>,
    pub(crate) hard_deadline_at: Option<OffsetDateTime>,
    pub(crate) overdue_sent: bool,
    pub(crate) overdue_label: Option<String>,
    pub(crate) created_by: Option<String>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) updated_at: OffsetDateTime,
    pub(crate) ended_at: Option<OffsetDateTime>,
}

fn returned_to_json(r: Option<&Returned>) -> Option<Value> {
    r.map(|r| match r {
        Returned::Done(v) => json!({ "done": v }),
        Returned::Failed(m) => json!({ "failed": m }),
    })
}

fn returned_from_json(v: Option<Value>) -> Option<Returned> {
    let v = v?;
    if let Some(m) = v.get("failed").and_then(Value::as_str) {
        return Some(Returned::Failed(m.to_owned()));
    }
    v.get("done").cloned().map(Returned::Done)
}

impl Row {
    pub(crate) fn from_pg(r: &PgRow) -> Result<Self, OneError> {
        let get_status = |col: &str| -> Result<Option<Status>, OneError> {
            let text: Option<String> = r.try_get(col).map_err(sql)?;
            text.map(|t| {
                Status::parse(&t).ok_or_else(|| OneError::internal(format!("bad {col} `{t}`")))
            })
            .transpose()
        };
        let wait: Option<String> = r.try_get("wait_reason").map_err(sql)?;
        let frames: Value = r.try_get("frames").map_err(sql)?;
        Ok(Self {
            id: ProgramId::from_db(r.try_get("id").map_err(sql)?),
            kind: r.try_get("kind").map_err(sql)?,
            owner_plugin: r.try_get("owner_plugin").map_err(sql)?,
            subject: r.try_get("subject").map_err(sql)?,
            workspace_id: r.try_get("workspace_id").map_err(sql)?,
            exclusive_group: r.try_get("exclusive_group").map_err(sql)?,
            queued_group: r.try_get("queued_group").map_err(sql)?,
            active_kind: r.try_get("active_kind").map_err(sql)?,
            label: r.try_get("label").map_err(sql)?,
            state: r.try_get("state").map_err(sql)?,
            frames: serde_json::from_value(frames)
                .map_err(|e| OneError::internal(format!("program frames: {e}")))?,
            returned: returned_from_json(r.try_get("returned").map_err(sql)?),
            outcome: r.try_get("outcome").map_err(sql)?,
            status: get_status("status")?
                .ok_or_else(|| OneError::internal("a program without a status"))?,
            wait_reason: wait.as_deref().and_then(WaitReason::parse),
            ending: get_status("ending")?,
            parent_id: r
                .try_get::<Option<String>, _>("parent_id")
                .map_err(sql)?
                .map(ProgramId::from_db),
            parent_handles_failure: r.try_get("parent_handles_failure").map_err(sql)?,
            attempts: r.try_get("attempts").map_err(sql)?,
            step_seq: r.try_get("step_seq").map_err(sql)?,
            signal_seq: r.try_get("signal_seq").map_err(sql)?,
            last_error: r.try_get("last_error").map_err(sql)?,
            lease_owner: r.try_get("lease_owner").map_err(sql)?,
            lease_until: r.try_get("lease_until").map_err(sql)?,
            next_run_at: r.try_get("next_run_at").map_err(sql)?,
            label_started_at: r.try_get("label_started_at").map_err(sql)?,
            waiting_since: r.try_get("waiting_since").map_err(sql)?,
            wait_until: r.try_get("wait_until").map_err(sql)?,
            wait_window: r.try_get("wait_window").map_err(sql)?,
            window_end: r.try_get("window_end").map_err(sql)?,
            deadline_at: r.try_get("deadline_at").map_err(sql)?,
            hard_deadline_at: r.try_get("hard_deadline_at").map_err(sql)?,
            overdue_sent: r.try_get("overdue_sent").map_err(sql)?,
            overdue_label: r.try_get("overdue_label").map_err(sql)?,
            created_by: r.try_get("created_by").map_err(sql)?,
            created_at: r.try_get("created_at").map_err(sql)?,
            updated_at: r.try_get("updated_at").map_err(sql)?,
            ended_at: r.try_get("ended_at").map_err(sql)?,
        })
    }

    fn frames_json(&self) -> Value {
        serde_json::to_value(&self.frames).unwrap_or_else(|_| json!([]))
    }
}

/// Inserts a new program.
pub(crate) async fn insert(conn: &mut PgConnection, row: &Row) -> Result<bool, OneError> {
    let inserted = sqlx::query(
        "INSERT INTO one_program (id, kind, owner_plugin, subject, workspace_id, exclusive_group,
             queued_group, active_kind, label, state, frames, status, wait_reason, parent_id,
             parent_handles_failure, next_run_at, label_started_at, waiting_since, deadline_at,
             hard_deadline_at, created_by, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18,
             $19, $20, $21, $22, $22)
         ON CONFLICT (subject, exclusive_group)
             WHERE status IN ('running', 'waiting') AND exclusive_group IS NOT NULL
         DO NOTHING",
    )
    .bind(row.id.as_str())
    .bind(&row.kind)
    .bind(&row.owner_plugin)
    .bind(&row.subject)
    .bind(&row.workspace_id)
    .bind(&row.exclusive_group)
    .bind(&row.queued_group)
    .bind(&row.active_kind)
    .bind(&row.label)
    .bind(&row.state)
    .bind(row.frames_json())
    .bind(row.status.as_str())
    .bind(row.wait_reason.map(WaitReason::as_str))
    .bind(row.parent_id.as_ref().map(ProgramId::as_str))
    .bind(row.parent_handles_failure)
    .bind(row.next_run_at)
    .bind(row.label_started_at)
    .bind(row.waiting_since)
    .bind(row.deadline_at)
    .bind(row.hard_deadline_at)
    .bind(&row.created_by)
    .bind(row.created_at)
    .execute(&mut *conn)
    .await
    .map_err(sql)?;
    Ok(inserted.rows_affected() == 1)
}

/// Writes back everything a step may change (never `signal_seq`, which signallers own).
pub(crate) async fn save(conn: &mut PgConnection, row: &Row) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE one_program SET exclusive_group = $2, queued_group = $3, active_kind = $4,
             label = $5, state = $6, frames = $7, returned = $8, outcome = $9, status = $10,
             wait_reason = $11, ending = $12, attempts = $13, step_seq = $14, last_error = $15,
             lease_owner = $16, lease_until = $17, next_run_at = $18, label_started_at = $19,
             waiting_since = $20, wait_window = $21, window_end = $22, deadline_at = $23,
             hard_deadline_at = $24, overdue_sent = $25, overdue_label = $26, updated_at = $27,
             ended_at = $28, wait_until = $29
         WHERE id = $1",
    )
    .bind(row.id.as_str())
    .bind(&row.exclusive_group)
    .bind(&row.queued_group)
    .bind(&row.active_kind)
    .bind(&row.label)
    .bind(&row.state)
    .bind(row.frames_json())
    .bind(returned_to_json(row.returned.as_ref()))
    .bind(&row.outcome)
    .bind(row.status.as_str())
    .bind(row.wait_reason.map(WaitReason::as_str))
    .bind(row.ending.map(Status::as_str))
    .bind(row.attempts)
    .bind(row.step_seq)
    .bind(&row.last_error)
    .bind(&row.lease_owner)
    .bind(row.lease_until)
    .bind(row.next_run_at)
    .bind(row.label_started_at)
    .bind(row.waiting_since)
    .bind(&row.wait_window)
    .bind(row.window_end)
    .bind(row.deadline_at)
    .bind(row.hard_deadline_at)
    .bind(row.overdue_sent)
    .bind(&row.overdue_label)
    .bind(row.updated_at)
    .bind(row.ended_at)
    .bind(row.wait_until)
    .execute(&mut *conn)
    .await
    .map_err(sql)?;
    Ok(())
}

/// The program started for request key `key` by `by` in `workspace`, if any.
pub(crate) async fn by_request(
    conn: &mut PgConnection,
    workspace: &str,
    by: &str,
    key: &str,
) -> Result<Option<Row>, OneError> {
    sqlx::query(
        "SELECT * FROM one_program
          WHERE workspace_id = $1 AND request_by = $2 AND request_key = $3",
    )
    .bind(workspace)
    .bind(by)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(sql)?
    .map(|r| Row::from_pg(&r))
    .transpose()
}

/// Records the request key a program was started for, in the start's transaction.
pub(crate) async fn set_request(
    conn: &mut PgConnection,
    id: &ProgramId,
    by: &str,
    key: &str,
) -> Result<(), OneError> {
    sqlx::query("UPDATE one_program SET request_key = $3, request_by = $2 WHERE id = $1")
        .bind(id.as_str())
        .bind(by)
        .bind(key)
        .execute(&mut *conn)
        .await
        .map_err(sql)?;
    Ok(())
}

/// Whose request key program `id` was started under (`run:wfr_…`, `account:acc_…`, `system`):
/// `None` for a program started without one, or none by that id.
pub(crate) async fn requester_of(
    conn: &mut PgConnection,
    id: &ProgramId,
) -> Result<Option<String>, OneError> {
    let by: Option<Option<String>> =
        sqlx::query_scalar("SELECT request_by FROM one_program WHERE id = $1")
            .bind(id.as_str())
            .fetch_optional(&mut *conn)
            .await
            .map_err(sql)?;
    Ok(by.flatten())
}

/// The newest program of `kind` acting on `subject` in `workspace` that has not ended (running,
/// or waiting: queued behind its group, parked, retrying), if any.
pub(crate) async fn active_of(
    conn: &mut PgConnection,
    workspace: &str,
    kind: &str,
    subject: &str,
) -> Result<Option<Row>, OneError> {
    sqlx::query(
        "SELECT * FROM one_program
          WHERE subject = $3 AND workspace_id = $1 AND kind = $2
            AND status IN ('running', 'waiting')
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(workspace)
    .bind(kind)
    .bind(subject)
    .fetch_optional(&mut *conn)
    .await
    .map_err(sql)?
    .map(|r| Row::from_pg(&r))
    .transpose()
}

/// One row by id.
pub(crate) async fn load(conn: &mut PgConnection, id: &ProgramId) -> Result<Option<Row>, OneError> {
    sqlx::query("SELECT * FROM one_program WHERE id = $1")
        .bind(id.as_str())
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql)?
        .map(|r| Row::from_pg(&r))
        .transpose()
}

/// The rows of `ids` in `workspace`, in one query, in no particular order; an id with no row
/// there is left out.
pub(crate) async fn load_many(
    conn: &mut PgConnection,
    workspace: &str,
    ids: &[ProgramId],
) -> Result<Vec<Row>, OneError> {
    let ids: Vec<&str> = ids.iter().map(ProgramId::as_str).collect();
    sqlx::query("SELECT * FROM one_program WHERE id = ANY($1) AND workspace_id = $2")
        .bind(ids.as_slice())
        .bind(workspace)
        .fetch_all(&mut *conn)
        .await
        .map_err(sql)?
        .iter()
        .map(Row::from_pg)
        .collect()
}

/// One row by id, locked until the caller's transaction ends (a change that writes the whole
/// row back must not race a worker's commit or a promotion).
pub(crate) async fn load_locked(
    conn: &mut PgConnection,
    id: &ProgramId,
) -> Result<Option<Row>, OneError> {
    sqlx::query("SELECT * FROM one_program WHERE id = $1 FOR UPDATE")
        .bind(id.as_str())
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql)?
        .map(|r| Row::from_pg(&r))
        .transpose()
}

/// Wakes a parent parked in `WaitChildren` once none of its children is left, under the parent's
/// row lock (so two children ending together cannot both see the other as still running).
/// `true` when it was woken.
pub(crate) async fn wake_parent(
    conn: &mut PgConnection,
    parent: &ProgramId,
    now: OffsetDateTime,
) -> Result<bool, OneError> {
    let waiting = sqlx::query("SELECT wait_reason FROM one_program WHERE id = $1 FOR UPDATE")
        .bind(parent.as_str())
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql)?;
    let waits_for_children = waiting.is_some_and(|r| {
        r.try_get::<Option<String>, _>("wait_reason")
            .ok()
            .flatten()
            .as_deref()
            == Some("children")
    });
    if !waits_for_children || active_children(conn, parent).await? > 0 {
        return Ok(false);
    }
    sqlx::query("UPDATE one_program SET next_run_at = $2, updated_at = $2 WHERE id = $1")
        .bind(parent.as_str())
        .bind(now)
        .execute(&mut *conn)
        .await
        .map_err(sql)?;
    Ok(true)
}

/// The row under its lock, for a commit: what a signaller or a child may have changed meanwhile.
pub(crate) struct Locked {
    pub(crate) lease_owner: Option<String>,
    pub(crate) lease_until: Option<OffsetDateTime>,
    pub(crate) signal_seq: i64,
    pub(crate) status: Status,
}

pub(crate) async fn lock(
    conn: &mut PgConnection,
    id: &ProgramId,
) -> Result<Option<Locked>, OneError> {
    let Some(r) = sqlx::query(
        "SELECT lease_owner, lease_until, signal_seq, status FROM one_program WHERE id = $1 FOR UPDATE",
    )
    .bind(id.as_str())
    .fetch_optional(&mut *conn)
    .await
    .map_err(sql)?
    else {
        return Ok(None);
    };
    let status: String = r.try_get("status").map_err(sql)?;
    Ok(Some(Locked {
        lease_owner: r.try_get("lease_owner").map_err(sql)?,
        lease_until: r.try_get("lease_until").map_err(sql)?,
        signal_seq: r.try_get("signal_seq").map_err(sql)?,
        status: Status::parse(&status).unwrap_or(Status::Running),
    }))
}

/// The semaphore counts and `signal_seq`, read in one statement (the step-start snapshot).
pub(crate) async fn snapshot(
    conn: &mut PgConnection,
    id: &ProgramId,
) -> Result<(i64, BTreeMap<String, i32>), OneError> {
    let rows = sqlx::query(
        "SELECT p.signal_seq, s.name, s.count FROM one_program p
           LEFT JOIN one_program_semaphore s ON s.program_id = p.id AND s.count > 0
          WHERE p.id = $1",
    )
    .bind(id.as_str())
    .fetch_all(&mut *conn)
    .await
    .map_err(sql)?;
    let mut seq = 0;
    let mut counts = BTreeMap::new();
    for r in &rows {
        seq = r.try_get("signal_seq").map_err(sql)?;
        let name: Option<String> = r.try_get("name").map_err(sql)?;
        let count: Option<i32> = r.try_get("count").map_err(sql)?;
        if let (Some(name), Some(count)) = (name, count) {
            counts.insert(name, count);
        }
    }
    Ok((seq, counts))
}

/// Decrements the semaphores a step consumed: by what it took (snapshot semantics, decision 5),
/// or, under the control fault, to zero.
pub(crate) async fn consume(
    conn: &mut PgConnection,
    id: &ProgramId,
    taken: &BTreeMap<String, i32>,
    live: bool,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    for (name, n) in taken.iter().filter(|(_, n)| **n > 0) {
        let statement = if live {
            "UPDATE one_program_semaphore SET count = 0, updated_at = $4 WHERE program_id = $1 AND name = $2 AND $3 > 0"
        } else {
            "UPDATE one_program_semaphore SET count = GREATEST(count - $3, 0), updated_at = $4
              WHERE program_id = $1 AND name = $2"
        };
        sqlx::query(statement)
            .bind(id.as_str())
            .bind(name)
            .bind(n)
            .bind(now)
            .execute(&mut *conn)
            .await
            .map_err(sql)?;
    }
    Ok(())
}

/// Increments a semaphore and pulls the program forward, in one statement (decision 5). `false`
/// when no active program has that id.
pub(crate) async fn bump(
    conn: &mut PgConnection,
    id: &ProgramId,
    name: &str,
    now: OffsetDateTime,
) -> Result<bool, OneError> {
    let r = sqlx::query(
        "WITH s AS (
             INSERT INTO one_program_semaphore (program_id, name, count, updated_at)
             SELECT id, $2, 1, $3 FROM one_program WHERE id = $1 AND status IN ('running', 'waiting')
             ON CONFLICT (program_id, name)
             DO UPDATE SET count = one_program_semaphore.count + 1, updated_at = EXCLUDED.updated_at
             RETURNING program_id
         )
         UPDATE one_program SET signal_seq = signal_seq + 1,
                next_run_at = CASE WHEN wait_reason = 'queued' THEN next_run_at
                                   ELSE LEAST(next_run_at, $3) END,
                updated_at = $3
          WHERE id = (SELECT program_id FROM s) AND status IN ('running', 'waiting')",
    )
    .bind(id.as_str())
    .bind(name)
    .bind(now)
    .execute(&mut *conn)
    .await
    .map_err(sql)?;
    Ok(r.rows_affected() == 1)
}

/// How many of a program's children have not ended.
pub(crate) async fn active_children(
    conn: &mut PgConnection,
    id: &ProgramId,
) -> Result<i64, OneError> {
    sqlx::query(
        "SELECT count(*) AS n FROM one_program WHERE parent_id = $1 AND status IN ('running', 'waiting')",
    )
    .bind(id.as_str())
    .fetch_one(&mut *conn)
    .await
    .map_err(sql)?
    .try_get("n")
    .map_err(sql)
}

/// A program's children, oldest first.
pub(crate) async fn children(
    conn: &mut PgConnection,
    id: &ProgramId,
) -> Result<Vec<Child>, OneError> {
    let rows = sqlx::query(
        "SELECT id, kind, subject, status, outcome, last_error, parent_handles_failure
           FROM one_program WHERE parent_id = $1 ORDER BY created_at, id",
    )
    .bind(id.as_str())
    .fetch_all(&mut *conn)
    .await
    .map_err(sql)?;
    rows.iter()
        .map(|r| {
            let status: String = r.try_get("status").map_err(sql)?;
            Ok(Child {
                id: ProgramId::from_db(r.try_get("id").map_err(sql)?),
                kind: r.try_get("kind").map_err(sql)?,
                subject: r.try_get("subject").map_err(sql)?,
                status: Status::parse(&status)
                    .ok_or_else(|| OneError::internal("a child without a status"))?,
                outcome: r.try_get("outcome").map_err(sql)?,
                last_error: r.try_get("last_error").map_err(sql)?,
            })
        })
        .collect()
}

/// The first failed child whose failure fails its parent, if any.
pub(crate) async fn failed_child(
    conn: &mut PgConnection,
    id: &ProgramId,
) -> Result<Option<(String, Option<String>)>, OneError> {
    sqlx::query(
        "SELECT id, last_error FROM one_program
          WHERE parent_id = $1 AND status = 'failed' AND NOT parent_handles_failure
          ORDER BY ended_at, id LIMIT 1",
    )
    .bind(id.as_str())
    .fetch_optional(&mut *conn)
    .await
    .map_err(sql)?
    .map(|r| {
        Ok((
            r.try_get("id").map_err(sql)?,
            r.try_get("last_error").map_err(sql)?,
        ))
    })
    .transpose()
}

/// One timeline row.
pub(crate) struct EventRow {
    pub(crate) seq: i64,
    pub(crate) label: String,
    pub(crate) kind: &'static str,
    pub(crate) status: Status,
    pub(crate) attempt: i32,
    pub(crate) message: Option<String>,
    pub(crate) started_at: Option<OffsetDateTime>,
}

/// Writes timeline rows.
pub(crate) async fn record(
    conn: &mut PgConnection,
    id: &ProgramId,
    rows: &[EventRow],
    at: OffsetDateTime,
) -> Result<(), OneError> {
    for e in rows {
        sqlx::query(
            "INSERT INTO one_program_event (program_id, seq, label, kind, status, attempt, message, started_at, at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(id.as_str())
        .bind(e.seq)
        .bind(&e.label)
        .bind(e.kind)
        .bind(e.status.as_str())
        .bind(e.attempt)
        .bind(e.message.as_deref().map(|m| m.chars().take(2000).collect::<String>()))
        .bind(e.started_at)
        .bind(at)
        .execute(&mut *conn)
        .await
        .map_err(sql)?;
    }
    Ok(())
}

/// The allow-listed facts of a transition (decision 13). The state is never published.
#[must_use]
pub fn transition_data(
    id: &ProgramId,
    kind: &str,
    subject: Option<&str>,
    label: &str,
    status: Status,
    attempt: i32,
) -> Value {
    json!({
        "id": id.as_str(),
        "kind": kind,
        "subject": subject,
        "label": label,
        "status": status.as_str(),
        "attempt": attempt,
    })
}

/// Appends outbox events in the caller's transaction.
pub(crate) async fn publish(
    conn: &mut PgConnection,
    events: &[PendingEvent],
) -> Result<(), OneError> {
    for event in events {
        OutboxWriter::append(&mut *conn, event)
            .await
            .map_err(OneError::from)?;
    }
    Ok(())
}

/// `NOTIFY one_program_wake` for each id, delivered when the transaction commits.
pub(crate) async fn notify(conn: &mut PgConnection, ids: &[ProgramId]) -> Result<(), OneError> {
    for id in ids {
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(WAKE_CHANNEL)
            .bind(id.as_str())
            .execute(&mut *conn)
            .await
            .map_err(sql)?;
    }
    Ok(())
}
