//! Runs (spec 082 / H61 plan §6): starting one by hand, cancelling, replaying, approving, and
//! the rows the run program reads and writes (`p_flows.runs`, `run_steps`, `run_logs`).

use std::collections::{BTreeMap, BTreeSet};

use ever_one_core::{AccountId, Authorizer as _, OneError, Principal, WorkspaceId};
use ever_one_flow_api::Target;
use ever_one_flow_api::doc::{self, Document, InputType};
use ever_one_plugin_api::ActionContext;
use ever_one_programs::{OnConflict, ProgramId, StartOptions, WAKE, WaitReason};
use ever_one_resources_api::ids::new_id;
use serde_json::{Map, Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::env::LogFilter;
use crate::reach::Chooser;
use crate::run::{RunProgram, RunState, replay_state};
use crate::store::{self, pg};
use crate::{Deps, errors, ids};

/// The largest outputs a step keeps.
pub(crate) const MAX_OUTPUTS: usize = 16 * 1024;
/// The most line text one log answer carries; past it the answer says `truncated`.
const MAX_LOG_ANSWER: usize = 1024 * 1024;
/// The most lines one log answer carries.
const MAX_LOG_LINES: i64 = 20_000;
/// The most runs started at the top a workflow keeps queued, waiting their turn (Q-H61-6): the
/// workspace's limit does not count them, so this bounds them. A child run is not held to it: its
/// parent waits for it, and runs nest at most 3 deep.
pub(crate) const MAX_QUEUED: i64 = 20;
/// Whether run `r` acts ([`over_limit`]): it is running, or it is queued and its workflow has no
/// run waiting on a person (`waiting`), so it is at the front or about to be. A running run acts
/// whatever else its workflow holds: a `waiting` row whose program ended unclosed never hides it.
/// The sub-query stays in the run's workspace.
const ACTS: &str = "(r.status = 'running' OR (r.status = 'queued' AND NOT EXISTS (
    SELECT 1 FROM p_flows.runs w WHERE w.workspace_id = r.workspace_id
       AND w.workflow_id = r.workflow_id AND w.status = 'waiting')))";

/// One run.
#[derive(Debug, Clone)]
pub(crate) struct RunRow {
    pub(crate) id: String,
    pub(crate) workspace: WorkspaceId,
    pub(crate) workflow: String,
    pub(crate) version: i32,
    pub(crate) trigger: Value,
    pub(crate) inputs: Value,
    /// The inputs as people see them: a child run's
    /// filtered with its parent's run filter; any other run's as they were given. JSON `null` for
    /// a child run from before the column (never shown unfiltered).
    pub(crate) shown_inputs: Value,
    /// The trigger as people see it, filtered when the run was recorded; `None` on a row
    /// from before the column, or when the values could not be read then.
    pub(crate) shown_trigger: Option<Value>,
    /// Every step's target was filled when [`Self::shown_trigger`] was made, so it may be shown
    /// alone; `false` when a target only an earlier step's outputs fill was not.
    pub(crate) shown_trigger_whole: bool,
    pub(crate) status: String,
    pub(crate) handled: bool,
    pub(crate) reason: Option<String>,
    /// The run ended (or a step of it closed) while that step's work may still run, for good:
    /// nothing can tell when that work stops.
    pub(crate) work_may_run: bool,
    /// How many of the run's steps closed while their work was winding down and is watched until
    /// it stops.
    pub(crate) work_watched: i32,
    /// How many more firings a skipped or refused run counts: its repeats gathered into it
    /// (Q-H61-7).
    pub(crate) repeats: i32,
    pub(crate) program_id: Option<String>,
    pub(crate) parent_run: Option<String>,
    pub(crate) replay_of: Option<String>,
    pub(crate) replay_from: Option<String>,
    /// When the oldest run above this one began (its parent, theirs, a replay's original),
    /// as it was when this run was recorded; `None` for a run with none above it.
    pub(crate) origin_at: Option<OffsetDateTime>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) started_at: Option<OffsetDateTime>,
    pub(crate) finished_at: Option<OffsetDateTime>,
}

impl RunRow {
    /// Whether the run keeps a copy of its trigger filtered as it was recorded with every step's
    /// target filled, which may stand for its fields once its version no longer reads.
    pub(crate) fn whole_copy(&self) -> bool {
        self.shown_trigger.is_some() && self.shown_trigger_whole
    }

    /// Whether a step's work may still run: a step closed while its work may still run, and
    /// either nothing can tell when it stops or it is still winding down.
    pub(crate) fn work_may_still_run(&self) -> bool {
        self.work_may_run || self.work_watched > 0
    }

    /// When the run counts from for what its steps may hold: the start of the oldest run
    /// above it, else its own (its creation while it waits its turn).
    pub(crate) fn began(&self) -> OffsetDateTime {
        let own = self.started_at.unwrap_or(self.created_at);
        self.origin_at.map_or(own, |above| above.min(own))
    }

    /// Whether the run has ended.
    pub(crate) fn is_final(&self) -> bool {
        matches!(
            self.status.as_str(),
            "succeeded" | "failed" | "canceled" | "skipped" | "refused"
        )
    }

    /// The run as surfaces show it: its inputs as people see them ([`Self::shown_inputs`]), never
    /// a child run's as its parent's outputs filled them.
    pub(crate) fn view(&self) -> Value {
        json!({
            "id": self.id, "workflow": self.workflow, "version": self.version,
            "status": self.status, "handled": self.handled, "reason": self.reason,
            "repeats": self.repeats, "work_may_still_run": self.work_may_still_run(), "trigger": self.trigger, "inputs": self.shown_inputs, "program": self.program_id,
            "parent_run": self.parent_run, "replay_of": self.replay_of, "replay_from": self.replay_from,
            "created_at": store::ts(Some(self.created_at)), "started_at": store::ts(self.started_at),
            "finished_at": store::ts(self.finished_at),
        })
    }
}

const RUN_COLUMNS: &str = "id, workspace_id, workflow_id, version, trigger, inputs, \
     COALESCE(shown_inputs, CASE WHEN parent_run IS NULL AND replay_of IS NULL THEN inputs \
     ELSE 'null'::jsonb END) AS shown_inputs, shown_trigger, shown_trigger_whole, status, \
     handled, reason, work_may_run, work_watched, repeats, program_id, parent_run, replay_of, replay_from, origin_at, created_at, started_at, finished_at";

fn run_of(row: &sqlx::postgres::PgRow) -> Result<RunRow, OneError> {
    let workspace: String = row.try_get("workspace_id").map_err(pg)?;
    Ok(RunRow {
        id: row.try_get("id").map_err(pg)?,
        workspace: workspace
            .parse()
            .map_err(|_| OneError::Internal("a run's workspace id".into()))?,
        workflow: row.try_get("workflow_id").map_err(pg)?,
        version: row.try_get("version").map_err(pg)?,
        trigger: row.try_get("trigger").map_err(pg)?,
        inputs: row.try_get("inputs").map_err(pg)?,
        shown_inputs: row.try_get("shown_inputs").map_err(pg)?,
        shown_trigger: row.try_get("shown_trigger").map_err(pg)?,
        shown_trigger_whole: row.try_get("shown_trigger_whole").map_err(pg)?,
        status: row.try_get("status").map_err(pg)?,
        handled: row.try_get("handled").map_err(pg)?,
        reason: row.try_get("reason").map_err(pg)?,
        work_may_run: row.try_get("work_may_run").map_err(pg)?,
        work_watched: row.try_get("work_watched").map_err(pg)?,
        repeats: row.try_get("repeats").map_err(pg)?,
        program_id: row.try_get("program_id").map_err(pg)?,
        parent_run: row.try_get("parent_run").map_err(pg)?,
        replay_of: row.try_get("replay_of").map_err(pg)?,
        replay_from: row.try_get("replay_from").map_err(pg)?,
        origin_at: row.try_get("origin_at").map_err(pg)?,
        created_at: row.try_get("created_at").map_err(pg)?,
        started_at: row.try_get("started_at").map_err(pg)?,
        finished_at: row.try_get("finished_at").map_err(pg)?,
    })
}

/// A run by id (the program's own read: no workspace filter).
pub(crate) async fn run_row<'e>(
    pool: impl sqlx::PgExecutor<'e>,
    id: &str,
) -> Result<Option<RunRow>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM p_flows.runs WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    row.as_ref().map(run_of).transpose()
}

/// A run of `workspace`, or not found.
pub(crate) async fn run_in(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    id: &str,
) -> Result<RunRow, OneError> {
    if !ids::valid(id, ids::RUN) {
        return Err(OneError::not_found(format!("run `{id}`")));
    }
    match run_row(pool, id).await? {
        Some(run) if run.workspace == workspace => Ok(run),
        _ => Err(OneError::not_found(format!("run `{id}`"))),
    }
}

/// A version as a run reads it: the document and what the run is held to.
#[derive(Debug, Clone)]
pub(crate) struct VersionRow {
    pub(crate) document: Document,
    pub(crate) saved_by: AccountId,
    pub(crate) granted: Vec<String>,
    pub(crate) sign_in_method: Option<String>,
    pub(crate) team_sso: bool,
    /// The API key the version was saved with, when a key saved it.
    pub(crate) saved_with_key: Option<String>,
}

/// The run a trigger's delivery `dedupe` of `workflow` already started, recorded or gathered into
/// (a gathered repeat keeps its delivery too), or the run keyed `by_place`
/// ([`Fire::dedupe_by_place`]), read through `conn`.
///
/// # Errors
/// Storage failures.
pub(crate) async fn delivered<'e>(
    conn: impl sqlx::PgExecutor<'e>,
    workflow: &str,
    dedupe: &str,
    by_place: Option<&str>,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar(
        "SELECT id FROM p_flows.runs WHERE workflow_id = $1 AND dedupe_key IN ($2, $3)
         UNION ALL
         SELECT run_id FROM p_flows.gathered_deliveries WHERE workflow_id = $1 AND dedupe_key = $2
         LIMIT 1",
    )
    .bind(workflow)
    .bind(dedupe)
    .bind(by_place)
    .fetch_optional(conn)
    .await
    .map_err(pg)
}

/// Version `version` of `workflow`, read through `conn` (the pool, or the caller's transaction:
/// a read inside a start's transaction never takes a second connection).
pub(crate) async fn version_row<'e>(
    conn: impl sqlx::PgExecutor<'e>,
    workflow: &str,
    version: i32,
) -> Result<Option<VersionRow>, OneError> {
    let row = sqlx::query(
        "SELECT document, saved_by, granted, sign_in_method, team_sso, saved_with_key
           FROM p_flows.versions WHERE workflow_id = $1 AND version = $2",
    )
    .bind(workflow)
    .bind(version)
    .fetch_optional(conn)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored: Value = row.try_get("document").map_err(pg)?;
    let saved_by: String = row.try_get("saved_by").map_err(pg)?;
    Ok(Some(VersionRow {
        document: doc::from_value(&stored).map_err(|_| {
            OneError::Internal(format!("version {version} of {workflow} does not read"))
        })?,
        saved_by: saved_by
            .parse()
            .map_err(|_| OneError::Internal("a version's saver".into()))?,
        granted: row.try_get("granted").map_err(pg)?,
        sign_in_method: row.try_get("sign_in_method").map_err(pg)?,
        team_sso: row.try_get("team_sso").map_err(pg)?,
        saved_with_key: row.try_get("saved_with_key").map_err(pg)?,
    }))
}

/// The principal a run acts as: the version's saver, held to what was saved with it.
pub(crate) fn principal(run: &RunRow, version: &VersionRow, step: Option<String>) -> Principal {
    Principal::Workflow {
        on_behalf_of: version.saved_by,
        workspace: run.workspace,
        workflow: run.workflow.clone(),
        run: run.id.clone(),
        step,
        team_sso: version.team_sso,
        sign_in_method: version.sign_in_method.clone(),
        permissions: version.granted.clone(),
    }
}

/// Sets a run's status (and reason, and end).
pub(crate) async fn set_run(
    conn: &mut sqlx::PgConnection,
    id: &str,
    status: &str,
    reason: Option<&str>,
    finished: Option<OffsetDateTime>,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_flows.runs SET status = $2, reason = $3, finished_at = $4 WHERE id = $1")
        .bind(id)
        .bind(status)
        .bind(reason)
        .bind(finished)
        .execute(&mut *conn)
        .await
        .map(|_| ())
        .map_err(pg)
}

/// Marks a run running.
pub(crate) async fn set_running(
    conn: &mut sqlx::PgConnection,
    id: &str,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_flows.runs SET status = 'running', started_at = COALESCE(started_at, $2) WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(&mut *conn)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// Sets a running run's status (`running`, `waiting`).
pub(crate) async fn set_status(
    conn: &mut sqlx::PgConnection,
    id: &str,
    status: &str,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_flows.runs SET status = $2 WHERE id = $1 AND finished_at IS NULL")
        .bind(id)
        .bind(status)
        .execute(&mut *conn)
        .await
        .map(|_| ())
        .map_err(pg)
}

/// Ends a run that has not ended: its status, whether every failure had an edge, and why.
/// Answers whether this call ended it, so its event goes out once.
pub(crate) async fn end_run(
    conn: &mut sqlx::PgConnection,
    id: &str,
    status: &str,
    handled: bool,
    reason: Option<&str>,
    now: OffsetDateTime,
) -> Result<Option<bool>, OneError> {
    sqlx::query_scalar(
        "UPDATE p_flows.runs SET status = $2, handled = $3, reason = COALESCE($4, reason),
                finished_at = $5
          WHERE id = $1 AND finished_at IS NULL
          RETURNING work_may_run OR work_watched > 0",
    )
    .bind(id)
    .bind(status)
    .bind(handled)
    .bind(reason)
    .bind(now)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)
}

/// Records that a step of the run closed while its work may still run: the run says so from now on,
/// on every surface and on its ended event.
///
/// # Errors
/// Storage failures.
pub(crate) async fn mark_work_may_run(
    conn: &mut sqlx::PgConnection,
    id: &str,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_flows.runs SET work_may_run = true WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map(|_| ())
        .map_err(pg)
}

/// Records that a step of the run closed while its work winds down and a watch asks after it:
/// the run says its work may still run until the watch ends.
///
/// # Errors
/// Storage failures.
pub(crate) async fn watch(conn: &mut sqlx::PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query("UPDATE p_flows.runs SET work_watched = work_watched + 1 WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map(|_| ())
        .map_err(pg)
}

/// Ends a watch on a step's work: the run no longer counts it, and says its work may still run
/// for good when `may_run` (the watch could not see that work stop).
///
/// # Errors
/// Storage failures.
pub(crate) async fn unwatch(
    conn: &mut sqlx::PgConnection,
    id: &str,
    may_run: bool,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_flows.runs SET work_watched = GREATEST(work_watched - 1, 0),
                work_may_run = work_may_run OR $2
          WHERE id = $1",
    )
    .bind(id)
    .bind(may_run)
    .execute(&mut *conn)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// Whether the run says a step's work may still run, as the caller's transaction sees it.
///
/// # Errors
/// Storage failures.
pub(crate) async fn work_may_run(
    conn: &mut sqlx::PgConnection,
    id: &str,
) -> Result<bool, OneError> {
    sqlx::query_scalar("SELECT work_may_run OR work_watched > 0 FROM p_flows.runs WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map(Option::unwrap_or_default)
        .map_err(pg)
}

/// The payload of a `flows.run.*` event that ends a run (the allowed fields only).
pub(crate) fn run_event(
    run: &RunRow,
    status: &str,
    at: OffsetDateTime,
    work_may_run: bool,
) -> Value {
    json!({ "id": run.id, "workflow": run.workflow, "status": status, "at": store::ts(Some(at)),
            "work_may_still_run": work_may_run })
}

/// A reason the engine kept for a run it ended without closing, as it may be stored: through
/// the run's filter as it stands ([`crate::run::stored_filter`]), read through `conn`.
async fn ended_reason(
    deps: &Deps,
    conn: &mut sqlx::PgConnection,
    run: &RunRow,
    text: &str,
) -> String {
    crate::run::stored_filter(deps, conn, run, crate::run::Stored::Reason)
        .await
        .reason(text)
}

/// Closes a run whose program ended without closing it (the engine failed it before its `fail`
/// label could, or a child still queued ended with its parent): the run takes the program's end,
/// once, with its event, in the caller's transaction. Answers the status it closed with.
///
/// # Errors
/// Storage failures.
pub(crate) async fn close_ended(
    deps: &Deps,
    conn: &mut sqlx::PgConnection,
    run: &RunRow,
    now: OffsetDateTime,
) -> Result<Option<&'static str>, OneError> {
    if run.is_final() {
        return Ok(None);
    }
    let Some(program) = run
        .program_id
        .as_deref()
        .and_then(|p| ProgramId::parse(p).ok())
    else {
        return Ok(None);
    };
    let Some(view) = deps.starter.get(conn, &program).await? else {
        return Ok(None);
    };
    if !view.status.is_final() {
        return Ok(None);
    }
    let status = if view.status == ever_one_programs::Status::Canceled {
        "canceled"
    } else {
        "failed"
    };
    let reason = view
        .outcome
        .as_ref()
        .and_then(|o| o.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(view.last_error)
        .filter(|r| r != "canceled");
    let reason = match reason {
        Some(text) => Some(ended_reason(deps, conn, run, &text).await),
        None => None,
    };
    let Some(marked) = end_run(conn, &run.id, status, false, reason.as_deref(), now).await? else {
        return Ok(None);
    };
    // An attempt still open had its work left as it was: it may still run.
    let left = sqlx::query(
        "UPDATE p_flows.run_steps SET status = 'canceled', finished_at = $2,
                error = COALESCE(error, 'could not be stopped: the run ended before this step''s work was')
          WHERE run_id = $1 AND finished_at IS NULL",
    )
    .bind(&run.id)
    .bind(now)
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected()
        > 0;
    if left {
        mark_work_may_run(conn, &run.id).await?;
    }
    store::announce(
        conn,
        run.workspace,
        &format!("flows.run.{status}"),
        run_event(run, status, now, marked || left),
    )
    .await?;
    Ok(Some(status))
}

/// Closes, as it is read, a run whose program ended without closing it (the engine gave up on
/// stopping its step's work), with its event; answers the run as it now stands.
///
/// # Errors
/// Storage failures.
async fn closed_if_ended(deps: &Deps, run: RunRow) -> Result<RunRow, OneError> {
    if run.is_final() || run.program_id.is_none() {
        return Ok(run);
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if close_ended(deps, &mut tx, &run, OffsetDateTime::now_utc())
        .await?
        .is_none()
    {
        return Ok(run);
    }
    tx.commit().await.map_err(pg)?;
    Ok(run_row(&deps.pool, &run.id).await?.unwrap_or(run))
}

/// Pauses an active workflow for a reason (a run found its saver lost access); `false` when it
/// was paused already.
pub(crate) async fn pause(
    conn: &mut sqlx::PgConnection,
    workflow: &str,
    reason: &str,
) -> Result<bool, OneError> {
    sqlx::query(
        "UPDATE p_flows.workflows SET state = 'paused', paused_reason = $2
          WHERE id = $1 AND state <> 'paused'",
    )
    .bind(workflow)
    .bind(reason)
    .execute(&mut *conn)
    .await
    .map(|done| done.rows_affected() > 0)
    .map_err(pg)
}

fn attempt_of(attempt: u32) -> i32 {
    i32::try_from(attempt).unwrap_or(i32::MAX)
}

/// Writes a settled step row in one go (a skipped step, a step a replay copies with its outputs
/// and the outputs as people saw them).
#[allow(clippy::too_many_arguments, reason = "one row's columns")]
pub(crate) async fn record_step(
    conn: &mut sqlx::PgConnection,
    run: &str,
    step: &str,
    attempt: u32,
    status: &str,
    outputs: Option<&Map<String, Value>>,
    shown: Option<&Value>,
    error: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_flows.run_steps (run_id, step, attempt, status, key, outputs, shown_outputs, error, finished_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now())
         ON CONFLICT (run_id, step, attempt) DO UPDATE
            SET status = EXCLUDED.status, outputs = EXCLUDED.outputs,
                shown_outputs = EXCLUDED.shown_outputs, error = EXCLUDED.error",
    )
    .bind(run)
    .bind(step)
    .bind(attempt_of(attempt))
    .bind(status)
    .bind(format!("{run}:{step}:{attempt}"))
    .bind(outputs.map(|o| Value::Object(o.clone())))
    .bind(shown)
    .bind(error)
    .execute(&mut *conn)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// Marks a step attempt `pending` just before its kind starts, outside the step's transaction: a
/// start whose transaction is lost leaves the row, so a cancel knows the kind may hold work under
/// the attempt's key. It records the attempt's filled-in target ([`target_of`]).
pub(crate) async fn mark_began(
    pool: &sqlx::PgPool,
    run: &str,
    step: &str,
    attempt: u32,
    key: &str,
    on: Option<&Target>,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_flows.run_steps (run_id, step, attempt, status, key, started_at, target)
         VALUES ($1, $2, $3, 'pending', $4, $5, $6)
         ON CONFLICT (run_id, step, attempt) DO NOTHING",
    )
    .bind(run)
    .bind(step)
    .bind(attempt_of(attempt))
    .bind(key)
    .bind(now)
    .bind(target_of(on)?)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// A step attempt's filled-in target as its row keeps it, so what
/// the run shows can still be filtered with it once the run's version no longer reads: the
/// target, or JSON `null` for none (a row with no value began before attempts kept theirs).
fn target_of(on: Option<&Target>) -> Result<Value, OneError> {
    serde_json::to_value(on)
        .map_err(|e| OneError::Internal(format!("a step's target does not serialize: {e}")))
}

/// The targets the started attempts of each of `runs` recorded, by run, in one query (what its
/// steps acted on, for its filter once its version no longer reads: for a page of runs at once). A
/// run none of whose attempts began has none; one with an attempt that began before attempts kept
/// their target fails, alone, so its filter is withheld rather than built without it.
pub(crate) async fn recorded_targets_of(
    conn: &mut sqlx::PgConnection,
    runs: &[&str],
) -> Result<BTreeMap<String, Result<BTreeSet<Target>, OneError>>, OneError> {
    let rows: Vec<(String, Option<Value>)> = sqlx::query_as(
        "SELECT run_id, target FROM p_flows.run_steps
          WHERE run_id = ANY($1) AND started_at IS NOT NULL",
    )
    .bind(runs)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let mut out: BTreeMap<String, Result<BTreeSet<Target>, OneError>> = BTreeMap::new();
    for (run, row) in rows {
        let read = recorded_target(&run, row);
        let entry = out.entry(run).or_insert_with(|| Ok(BTreeSet::new()));
        match read {
            Ok(on) => {
                if let Ok(targets) = entry {
                    targets.extend(on);
                }
            }
            Err(e) => {
                if entry.is_ok() {
                    *entry = Err(e);
                }
            }
        }
    }
    Ok(out)
}

/// The target one started attempt of `run` recorded ([`target_of`]): none for JSON `null`; an
/// error for a row from before attempts kept theirs, or one that does not read.
fn recorded_target(run: &str, row: Option<Value>) -> Result<Option<Target>, OneError> {
    let row = row.ok_or_else(|| {
        OneError::not_found(format!(
            "a step of the run {run} began before steps kept their target"
        ))
    })?;
    serde_json::from_value(row).map_err(|e| {
        OneError::Internal(format!(
            "a step target the run {run} kept does not read: {e}"
        ))
    })
}

/// Whether a step attempt has a row: its kind may have been started.
pub(crate) async fn began(
    pool: &sqlx::PgPool,
    run: &str,
    step: &str,
    attempt: u32,
) -> Result<bool, OneError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_flows.run_steps WHERE run_id = $1 AND step = $2 AND attempt = $3)",
    )
    .bind(run)
    .bind(step)
    .bind(attempt_of(attempt))
    .fetch_one(pool)
    .await
    .map_err(pg)
}

/// Writes a started step attempt (`running` or `waiting`, with its handle and its filled-in
/// target, [`target_of`]).
#[allow(clippy::too_many_arguments, reason = "one row's columns")]
pub(crate) async fn start_step(
    conn: &mut sqlx::PgConnection,
    run: &str,
    step: &str,
    attempt: u32,
    key: &str,
    status: &str,
    handle: Option<&Value>,
    on: Option<&Target>,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_flows.run_steps (run_id, step, attempt, status, key, handle, started_at, target)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (run_id, step, attempt) DO UPDATE
            SET status = EXCLUDED.status, handle = EXCLUDED.handle,
                started_at = COALESCE(p_flows.run_steps.started_at, EXCLUDED.started_at),
                target = COALESCE(p_flows.run_steps.target, EXCLUDED.target)",
    )
    .bind(run)
    .bind(step)
    .bind(attempt_of(attempt))
    .bind(status)
    .bind(key)
    .bind(handle)
    .bind(now)
    .bind(target_of(on)?)
    .execute(&mut *conn)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// At most 16 KiB of outputs; larger ones are dropped with a note.
fn capped(value: Value) -> Value {
    if value.to_string().len() > MAX_OUTPUTS {
        json!({ "_dropped": "outputs over 16 KiB" })
    } else {
        value
    }
}

/// Stores a step attempt's outputs (at most 16 KiB; larger ones are dropped with a note): as the
/// step handed them on, which a later step reads, and through `filter` as the run view shows them
/// (the run's filter for what a kind gave, the plain one for
/// what the engine wrote).
pub(crate) async fn set_outputs(
    conn: &mut sqlx::PgConnection,
    run: &str,
    step: &str,
    attempt: u32,
    outputs: &Map<String, Value>,
    filter: &LogFilter,
) -> Result<(), OneError> {
    let value = capped(Value::Object(outputs.clone()));
    let shown = capped(filter.outputs(outputs));
    sqlx::query(
        "INSERT INTO p_flows.run_steps (run_id, step, attempt, status, key, outputs, shown_outputs)
         VALUES ($1, $2, $3, 'running', $4, $5, $6)
         ON CONFLICT (run_id, step, attempt) DO UPDATE
            SET outputs = EXCLUDED.outputs, shown_outputs = EXCLUDED.shown_outputs",
    )
    .bind(run)
    .bind(step)
    .bind(attempt_of(attempt))
    .bind(format!("{run}:{step}:{attempt}"))
    .bind(value)
    .bind(shown)
    .execute(&mut *conn)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// Ends a step attempt.
#[allow(clippy::too_many_arguments, reason = "one row's columns")]
pub(crate) async fn finish_step(
    conn: &mut sqlx::PgConnection,
    run: &str,
    step: &str,
    attempt: u32,
    status: &str,
    error: Option<&str>,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    // `true`/`false` (an `if`) settle the step as succeeded; the branch is in `outputs`.
    let (row_status, branch) = match status {
        "true" | "false" => ("succeeded", Some(status == "true")),
        other => (other, None),
    };
    sqlx::query(
        "INSERT INTO p_flows.run_steps
                (run_id, step, attempt, status, key, error, finished_at, outputs, shown_outputs)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)
         ON CONFLICT (run_id, step, attempt) DO UPDATE
            SET status = EXCLUDED.status, error = EXCLUDED.error, finished_at = EXCLUDED.finished_at,
                outputs = COALESCE(EXCLUDED.outputs, p_flows.run_steps.outputs),
                shown_outputs = COALESCE(EXCLUDED.shown_outputs, p_flows.run_steps.shown_outputs)",
    )
    .bind(run)
    .bind(step)
    .bind(attempt_of(attempt))
    .bind(row_status)
    .bind(format!("{run}:{step}:{attempt}"))
    .bind(error)
    .bind(now)
    .bind(branch.map(|b| json!({ "result": b })))
    .execute(&mut *conn)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// Each succeeded step's outputs (its latest succeeded attempt).
pub(crate) async fn outputs<'e>(
    pool: impl sqlx::PgExecutor<'e>,
    run: &str,
) -> Result<BTreeMap<String, Map<String, Value>>, OneError> {
    let rows = sqlx::query(
        "SELECT DISTINCT ON (step) step, outputs FROM p_flows.run_steps
          WHERE run_id = $1 AND status = 'succeeded' ORDER BY step, attempt DESC",
    )
    .bind(run)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let mut out = BTreeMap::new();
    for row in rows {
        let step: String = row.try_get("step").map_err(pg)?;
        let outputs: Option<Value> = row.try_get("outputs").map_err(pg)?;
        out.insert(step, crate::run::object(outputs));
    }
    Ok(out)
}

/// The outputs of the succeeded steps `wanted` names, (run, step), by run and step ([`outputs`]
/// for a page of runs, in one query), and of no other.
pub(crate) async fn outputs_of(
    conn: &mut sqlx::PgConnection,
    wanted: &[(&str, String)],
) -> Result<BTreeMap<String, BTreeMap<String, Map<String, Value>>>, OneError> {
    let (runs, steps): (Vec<&str>, Vec<&str>) = wanted
        .iter()
        .map(|(run, step)| (*run, step.as_str()))
        .unzip();
    let rows = sqlx::query(
        "SELECT DISTINCT ON (run_id, step) run_id, step, outputs FROM p_flows.run_steps
          WHERE (run_id, step) IN (SELECT * FROM unnest($1::text[], $2::text[]))
            AND status = 'succeeded'
          ORDER BY run_id, step, attempt DESC",
    )
    .bind(&runs)
    .bind(&steps)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let mut out: BTreeMap<String, BTreeMap<String, Map<String, Value>>> = BTreeMap::new();
    for row in rows {
        let run: String = row.try_get("run_id").map_err(pg)?;
        let step: String = row.try_get("step").map_err(pg)?;
        let outputs: Option<Value> = row.try_get("outputs").map_err(pg)?;
        out.entry(run)
            .or_default()
            .insert(step, crate::run::object(outputs));
    }
    Ok(out)
}

/// The documents of `versions` (workflow, version), in one query: `None` for one whose
/// document does not read; a version with no row is left out.
pub(crate) async fn documents<'a>(
    conn: &mut sqlx::PgConnection,
    versions: impl Iterator<Item = (&'a str, i32)>,
) -> Result<BTreeMap<(String, i32), Option<Document>>, OneError> {
    let (workflows, numbers): (Vec<&str>, Vec<i32>) =
        versions.collect::<BTreeSet<_>>().into_iter().unzip();
    let rows = sqlx::query(
        "SELECT workflow_id, version, document FROM p_flows.versions
          WHERE (workflow_id, version) IN (SELECT * FROM unnest($1::text[], $2::int4[]))",
    )
    .bind(&workflows)
    .bind(&numbers)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let mut out = BTreeMap::new();
    for row in rows {
        let stored: Value = row.try_get("document").map_err(pg)?;
        out.insert(
            (
                row.try_get("workflow_id").map_err(pg)?,
                row.try_get("version").map_err(pg)?,
            ),
            doc::from_value(&stored).ok(),
        );
    }
    Ok(out)
}

/// The rows of the runs `ids`, by id, in one query; one that is gone is left out.
pub(crate) async fn run_rows(
    conn: &mut sqlx::PgConnection,
    ids: &[String],
) -> Result<BTreeMap<String, RunRow>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM p_flows.runs WHERE id = ANY($1)"
    )))
    .bind(ids)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|row| run_of(row).map(|run| (run.id.clone(), run)))
        .collect()
}

/// The names of `workspaces`, by id, in one query; one with no row is left out.
pub(crate) async fn workspace_names(
    conn: &mut sqlx::PgConnection,
    workspaces: &[String],
) -> Result<BTreeMap<String, String>, OneError> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT id, name FROM one_workspaces WHERE id = ANY($1)")
            .bind(workspaces)
            .fetch_all(&mut *conn)
            .await
            .map_err(pg)?;
    Ok(rows.into_iter().collect())
}

/// The workspace's name, for `{{workspace.name}}`.
pub(crate) async fn workspace_name<'e>(
    pool: impl sqlx::PgExecutor<'e>,
    workspace: WorkspaceId,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar("SELECT name FROM one_workspaces WHERE id = $1")
        .bind(workspace.to_string())
        .fetch_optional(pool)
        .await
        .map_err(pg)
}

/// An approval's decision, once someone made it: `(approved, outputs)`.
pub(crate) async fn decision(
    pool: &sqlx::PgPool,
    run: &str,
    step: &str,
    attempt: u32,
) -> Result<Option<(bool, Map<String, Value>)>, OneError> {
    let outputs: Option<Value> = sqlx::query_scalar(
        "SELECT outputs FROM p_flows.run_steps WHERE run_id = $1 AND step = $2 AND attempt = $3",
    )
    .bind(run)
    .bind(step)
    .bind(attempt_of(attempt))
    .fetch_optional(pool)
    .await
    .map_err(pg)?
    .flatten();
    let outputs = crate::run::object(outputs);
    Ok(match outputs.get("decision").and_then(Value::as_str) {
        Some("approved") => Some((true, outputs)),
        Some("rejected") => Some((false, outputs)),
        _ => None,
    })
}

/// A run about to be created.
#[derive(Debug, Clone)]
pub(crate) struct NewRun {
    pub(crate) id: String,
    pub(crate) workspace: WorkspaceId,
    pub(crate) workflow: String,
    pub(crate) version: i32,
    pub(crate) trigger: Value,
    pub(crate) inputs: Value,
    /// The inputs as people see them; `None` is as they were given (a child run's are filtered with
    /// its parent's run filter, a replay's are the original's shown copy).
    pub(crate) shown_inputs: Option<Value>,
    /// The trigger as people see it: its fields filtered as the run is recorded
    /// ([`crate::run::recorded_trigger`]), a replay's the original's; `None` when the values could
    /// not be read (the trigger is then filtered as it is shown).
    pub(crate) shown_trigger: Option<Value>,
    /// Every step's target was filled when `shown_trigger` was made ([`RunRow::shown_trigger_whole`]).
    pub(crate) shown_trigger_whole: bool,
    pub(crate) started_by: Option<String>,
    pub(crate) parent_run: Option<String>,
    pub(crate) replay_of: Option<String>,
    pub(crate) replay_from: Option<String>,
    /// One run per key per workflow (a trigger's start: `evt:…`, `bkt:…`); `None` otherwise.
    pub(crate) dedupe_key: Option<String>,
}

/// How long after the oldest run above it began a replay or a child run may start: what
/// it was handed may hold values retired since, which the secrets plugin keeps for
/// [`ever_one_secrets_api::config::RETIRED_KEPT`], and it runs for at most
/// [`crate::run::HARD_DEADLINE`] after it starts.
pub(crate) const REPLAY_WITHIN: time::Duration = time::Duration::days(7);

/// Why a replay or a child run is refused past [`REPLAY_WITHIN`] (409).
pub(crate) const REPLAY_TOO_OLD: &str = "replay_too_old: the oldest run above it began more than \
     seven days ago, so values its steps were handed may no longer be known";

/// Inserts a run (`queued`), with when the oldest run above it began: its parent's or
/// original's start, or the one that run counts from.
pub(crate) async fn insert_run(
    conn: &mut sqlx::PgConnection,
    run: &NewRun,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_flows.runs (id, workspace_id, workflow_id, version, trigger, inputs, status,
                                   started_by, parent_run, replay_of, replay_from, shown_inputs,
                                   dedupe_key, shown_trigger, shown_trigger_whole, origin_at)
         VALUES ($1, $2, $3, $4, $5, $6, 'queued', $7, $8, $9, $10, $11, $12, $13, $14,
                 (SELECT least(origin_at, coalesce(started_at, created_at)) FROM p_flows.runs
                   WHERE id = coalesce($8, $9)))",
    )
    .bind(&run.id)
    .bind(run.workspace.to_string())
    .bind(&run.workflow)
    .bind(run.version)
    .bind(&run.trigger)
    .bind(&run.inputs)
    .bind(&run.started_by)
    .bind(&run.parent_run)
    .bind(&run.replay_of)
    .bind(&run.replay_from)
    .bind(run.shown_inputs.as_ref().unwrap_or(&run.inputs))
    .bind(&run.dedupe_key)
    .bind(&run.shown_trigger)
    .bind(run.shown_trigger_whole)
    .execute(&mut *conn)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// Records a run's program.
pub(crate) async fn set_program(
    conn: &mut sqlx::PgConnection,
    run: &str,
    program: &str,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_flows.runs SET program_id = $2 WHERE id = $1")
        .bind(run)
        .bind(program)
        .execute(&mut *conn)
        .await
        .map(|_| ())
        .map_err(pg)
}

/// A run's inputs: the given values checked against the document's inputs, defaults filled in.
///
/// # Errors
/// A sentence naming the first input that is missing, unknown or of the wrong type.
pub(crate) fn check_inputs(document: &Document, given: &Value) -> Result<Value, String> {
    let given = given.as_object().cloned().unwrap_or_default();
    for name in given.keys() {
        if !document.inputs.contains_key(name) {
            return Err(format!("the workflow has no input `{name}`"));
        }
    }
    let mut out = Map::new();
    for (name, input) in &document.inputs {
        let Some(value) = given.get(name).cloned().or_else(|| input.default.clone()) else {
            if input.required {
                return Err(format!("input `{name}` is required"));
            }
            continue;
        };
        let fits = match input.kind {
            InputType::Number => value.is_i64() || value.is_u64(),
            InputType::Boolean => value.is_boolean(),
            InputType::Enum => value
                .as_str()
                .is_some_and(|v| input.values.iter().any(|x| x == v)),
            _ => value.is_string(),
        };
        if !fits {
            return Err(format!(
                "input `{name}` is not a {} value",
                input.kind.as_str()
            ));
        }
        if value
            .as_str()
            .is_some_and(|v| v.contains("${{") || v.contains("{{"))
        {
            return Err(format!(
                "input `{name}` may not hold placeholders or variable syntax"
            ));
        }
        out.insert(name.clone(), value);
    }
    Ok(Value::Object(out))
}

/// A child run of `parent` for the workflow `child` (same workspace, its current version),
/// whether that workflow skips a run while one runs, and the document it will run.
///
/// # Errors
/// Not found, paused, a kind not installed, inputs that do not fit.
pub(crate) async fn prepare_child(
    pool: &sqlx::PgPool,
    parent: &RunRow,
    child: &str,
    inputs: &Value,
) -> Result<(NewRun, bool, Document), OneError> {
    let mut conn = pool.acquire().await.map_err(pg)?;
    let workflow = store::live_workflow(&mut conn, parent.workspace, child).await?;
    if workflow.state == "paused" {
        return Err(OneError::conflict(format!(
            "workflow_paused: `{child}` is paused; resume it first"
        )));
    }
    let version = version_row(pool, child, workflow.current_version)
        .await?
        .ok_or_else(|| OneError::not_found(format!("workflow `{child}`")))?;
    let inputs = check_inputs(&version.document, inputs).map_err(|why| errors::invalid(&why))?;
    // Its one field is its parent's id: shown as it is.
    let trigger = json!({ "kind": "run_workflow", "fields": { "parent_run": parent.id } });
    Ok((
        NewRun {
            id: new_id(ids::RUN),
            workspace: parent.workspace,
            workflow: child.to_owned(),
            version: workflow.current_version,
            trigger: trigger.clone(),
            inputs,
            // Filled by the parent's step with its run filter before the row is written.
            shown_inputs: Some(Value::Null),
            shown_trigger: Some(trigger),
            shown_trigger_whole: true,
            started_by: Some(format!("run:{}", parent.id)),
            parent_run: Some(parent.id.clone()),
            replay_of: None,
            replay_from: None,
            dedupe_key: None,
        },
        skips_while_running(&version.document),
        version.document,
    ))
}

/// Whether a workflow's document skips a run while one runs.
fn skips_while_running(document: &Document) -> bool {
    matches!(
        document.settings.concurrency,
        Some(ever_one_flow_api::Concurrency::SkipWhileRunning)
    )
}

/// Takes the workflow's start lock (held until `tx` ends): one start of a workflow at a time
/// decides "is one running". When the workflow skips a run while one runs, an open run refuses
/// the start (`already_running`); an open run whose program ended is closed first.
///
/// # Errors
/// `already_running` (409); storage failures.
pub(crate) async fn start_lock(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    workflow: &str,
    skip_while_running: bool,
) -> Result<(), OneError> {
    lock_workflow(tx, workflow).await?;
    if skip_while_running && busy(deps, tx, workflow).await? {
        return Err(OneError::conflict(
            "already_running: the workflow skips a run while one is running",
        ));
    }
    Ok(())
}

/// The workflow's start lock alone (held until `tx` ends).
async fn lock_workflow(tx: &mut sqlx::PgConnection, workflow: &str) -> Result<(), OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("flows:start:{workflow}"))
        .execute(&mut *tx)
        .await
        .map(|_| ())
        .map_err(pg)
}

/// Whether a run of the workflow is going (under its start lock); an open run whose program
/// ended is closed first.
async fn busy(deps: &Deps, tx: &mut sqlx::PgConnection, workflow: &str) -> Result<bool, OneError> {
    // A run whose program ended without closing it no longer counts as running.
    let open = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM p_flows.runs WHERE workflow_id = $1
           AND status IN ('queued', 'running', 'waiting') ORDER BY created_at LIMIT 50"
    )))
    .bind(workflow)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    for row in &open {
        close_ended(deps, &mut *tx, &run_of(row)?, OffsetDateTime::now_utc()).await?;
    }
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_flows.runs WHERE workflow_id = $1
                           AND status IN ('queued', 'running', 'waiting'))",
    )
    .bind(workflow)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(active)
}

/// Takes the workspace's start lock (held until `tx` ends) and counts its runs that act, against
/// its limit (`max_concurrent_runs`, plan §7.3, D5): one start at a time decides it. A
/// workflow's runs act one at a time, so a run acts when it is at the front of its workflow's,
/// running or about to, a run waiting on its child included. A run queued behind its own
/// workflow's front one does not act, nor does a front run waiting on a person (`waiting`: an
/// `approve` step); [`MAX_QUEUED`] and the approval's timeout bound those (Q-H61-6). At the limit,
/// the front row of each workflow counted (its oldest open run, `waiting` included), at most the
/// limit's worth, is closed when its program ended without closing it, at the engine's time, and
/// the runs are counted again. Answers the count when the workspace is at its limit. A start whose
/// workflow already has a run acting only queues behind it ([`acts`]): its caller lets it in under
/// the workflow's lock.
async fn over_limit(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
) -> Result<Option<i64>, OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("flows:workspace:{workspace}"))
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    let mut acting = count_acting(tx, workspace).await?;
    if acting >= deps.max_runs {
        let fronts = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {RUN_COLUMNS} FROM (
               SELECT DISTINCT ON (f.workflow_id) f.* FROM p_flows.runs f
                WHERE f.workspace_id = $1 AND f.status IN ('queued', 'running', 'waiting')
                  AND f.workflow_id IN (SELECT r.workflow_id FROM p_flows.runs r
                                         WHERE r.workspace_id = $1 AND {ACTS})
                ORDER BY f.workflow_id, f.created_at, f.id) fronts
              ORDER BY created_at LIMIT $2"
        )))
        .bind(workspace.to_string())
        .bind(deps.max_runs)
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?;
        let now = deps.starter.now();
        let mut closed = false;
        for row in &fronts {
            closed |= close_ended(deps, &mut *tx, &run_of(row)?, now)
                .await?
                .is_some();
        }
        if closed {
            acting = count_acting(tx, workspace).await?;
        }
    }
    Ok((acting >= deps.max_runs).then_some(acting))
}

/// The workspace's runs that act ([`over_limit`]): one per workflow with a run that acts
/// ([`ACTS`]).
async fn count_acting(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
) -> Result<i64, OneError> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(DISTINCT r.workflow_id) FROM p_flows.runs r
          WHERE r.workspace_id = $1 AND {ACTS}"
    )))
    .bind(workspace.to_string())
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)
}

/// Whether the workflow already has a run that acts ([`ACTS`]; under its start lock). A start of
/// it then only queues behind that run, which adds no run that acts, so the workspace's limit
/// lets it in: the workflow's queue bounds it.
async fn acts(tx: &mut sqlx::PgConnection, workflow: &str) -> Result<bool, OneError> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM p_flows.runs r WHERE r.workflow_id = $1 AND {ACTS})"
    )))
    .bind(workflow)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)
}

/// Whether the workflow already keeps [`MAX_QUEUED`] runs started at the top queued (under its
/// start lock).
async fn queue_full(tx: &mut sqlx::PgConnection, workflow: &str) -> Result<bool, OneError> {
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_flows.runs
          WHERE workflow_id = $1 AND status = 'queued' AND parent_run IS NULL",
    )
    .bind(workflow)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(queued >= MAX_QUEUED)
}

/// The 429 a start by hand or a replay answers when the workflow's queue is full.
fn queue_full_error() -> OneError {
    OneError::too_many(format!(
        "queue_full: the workflow already has {MAX_QUEUED} runs waiting their turn, the most it keeps; start this one when one has run"
    ))
}

/// `one_at_a_time` (plan §7.3): the workflow's runs started at the top (by hand, a replay, a
/// trigger) still waiting their turn behind the running one are cancelled (`canceled`,
/// `superseded`), so only the newest start waits. A child run is never superseded: it is its
/// parent's step, which waits for it, and queues as with `queue`. Superseding is a cancel, through
/// the same path as `flows.cancel`: the program is signalled `cancel`, which ends a program still
/// queued at once, before it runs a step (it started no work), and the run ends `canceled` with its
/// event and an audit row as the platform (`flows.cancel`, naming `by`, the run whose start
/// superseded it).
async fn supersede(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    workflow: &str,
    by: &str,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    let waiting = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM p_flows.runs WHERE workflow_id = $1 AND status = 'queued'
           AND parent_run IS NULL ORDER BY created_at LIMIT 200"
    )))
    .bind(workflow)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    for row in &waiting {
        let run = run_of(row)?;
        let Some(program) = run
            .program_id
            .as_deref()
            .and_then(|p| ProgramId::parse(p).ok())
        else {
            continue;
        };
        let Some(view) = deps.starter.get(tx, &program).await? else {
            continue;
        };
        // Only a run behind another: the one at the front is the running one.
        if view.wait_reason != Some(WaitReason::Queued) {
            continue;
        }
        deps.starter
            .signal(tx, &program, ever_one_programs::CANCEL)
            .await?;
        // A run still queued ends at once, without its program running a step.
        let ended = deps
            .starter
            .get(tx, &program)
            .await?
            .is_some_and(|v| v.status.as_str() == "canceled");
        if ended
            && let Some(marked) =
                end_run(tx, &run.id, "canceled", false, Some("superseded"), now).await?
        {
            store::announce(
                tx,
                run.workspace,
                "flows.run.canceled",
                run_event(&run, "canceled", now, marked),
            )
            .await?;
            store::audit(
                tx,
                &Principal::System,
                run.workspace,
                "flows.cancel",
                &run.id,
                json!({ "reason": "superseded", "by": by }),
            )
            .await?;
        }
    }
    Ok(())
}

/// Refuses a start whose given inputs reach the target or another parameter of a step the starter
/// may not do, in this workflow or in a child run it hands them to: the step acts with its
/// saver's rights, so whoever chooses what it acts on must hold its permission too. A
/// default the saver wrote is not checked. Answers the starter as a chooser of the run's inputs,
/// for the child runs to check again over the versions they will run.
///
/// # Errors
/// Forbidden naming the step and the permission; storage failures.
async fn starter_may_target(
    deps: &Deps,
    conn: &mut sqlx::PgConnection,
    cx: &ActionContext,
    document: &Document,
    given: BTreeSet<String>,
    who: &str,
) -> Result<Option<Chooser>, OneError> {
    if given.is_empty() {
        return Ok(None);
    }
    let needs = crate::reach::needed(
        deps,
        conn,
        cx.workspace,
        document,
        &given,
        (0, crate::reach::By::Someone),
    )
    .await?;
    let held = crate::check::permissions_of(deps, &cx.principal, cx.workspace).await?;
    if let Some(need) = needs.iter().find(|n| !held.contains(n.permission)) {
        return Err(OneError::forbidden(format!(
            "input_target: step `{}` acts with its saver's rights on what you give it; giving it needs `{}`",
            need.step, need.permission
        )));
    }
    Ok(Some(Chooser {
        who: who.to_owned(),
        may: crate::reach::kind_permissions(deps, &held),
        inputs: given,
    }))
}

/// Refuses a start (by hand, a replay, a trigger) of a workflow that hands a value a trigger
/// fills to a child input a step of the child's current version acts on: nobody chose that
/// value, so no step acts on it with its saver's rights. Each child run checks again over the
/// version it will run. Read through `conn`: a trigger's start checks inside its transaction.
///
/// # Errors
/// Forbidden naming the step and the permission; storage failures.
async fn nobody_may_target(
    deps: &Deps,
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    document: &Document,
) -> Result<(), OneError> {
    match crate::reach::trigger_refusal(deps, conn, workspace, document).await? {
        Some(refused) => Err(OneError::forbidden(refused)),
        None => Ok(()),
    }
}

/// A start a trigger asks for (spec 082 / H61): what fired, keyed so a firing
/// delivered again finds its run.
#[derive(Debug, Clone)]
pub(crate) struct Fire {
    pub(crate) workspace: WorkspaceId,
    pub(crate) workflow: String,
    /// The trigger's index in the workflow's current version.
    pub(crate) trigger: i32,
    /// The trigger kind.
    pub(crate) kind: &'static str,
    /// What fired; only what the kind declares is kept ([`crate::triggers::declared`]).
    pub(crate) fields: Map<String, Value>,
    /// One run per key per workflow: `evt:<event>:<key>:<n>` (the trigger's identity,
    /// [`crate::triggers::identities`]), `bkt:<bucket>`, `cron:<trigger>:<time>`.
    pub(crate) dedupe: String,
    /// The key an event's run through this trigger had before triggers were remembered by their
    /// identity, `evt:<event>:<place>`: a run started before the deploy of `trigger_identity`, or
    /// by an older server during it, is still found by it, as by the trigger's place it was before.
    /// `None` for every other firing.
    pub(crate) dedupe_by_place: Option<String>,
    /// The debounce key it fired under (empty for a schedule or a webhook): a skipped or refused
    /// run's repeats under the same key gather into it ([`gathered`]).
    pub(crate) bucket: String,
    /// Recorded `skipped` for this reason, nothing starts: a hold drops it (`held`), its bucket's
    /// program gave up (`gave_up`), its trigger changed before its bucket fired
    /// (`trigger_changed`).
    pub(crate) skip: Option<&'static str>,
    /// Recorded `refused` for this reason, nothing starts: a field not as its kind declares
    /// (`invalid_field`), a debounce key too long (`bucket_key_too_long`), a firing that failed in
    /// a way that would repeat (`trigger_failed`).
    pub(crate) refuse: Option<String>,
    /// Now, by the engine's clock.
    pub(crate) now: OffsetDateTime,
}

/// What came of a start a trigger asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Launched {
    /// A run, queued (it may wait behind another run of its workflow).
    Run { run: String, program: String },
    /// A run recorded `skipped`: `workspace_limit`, `queue_full`, `running`, `held`, `gave_up`
    /// or `trigger_changed`.
    Skipped { run: String, reason: &'static str },
    /// A run recorded `refused`: a value nobody chose would reach what a step acts on, the
    /// workflow's inputs do not fill without someone choosing them, a field is not as its kind
    /// declares, or the firing failed.
    Refused { run: String, reason: String },
    /// The key's run exists already: nothing changed.
    Duplicate { run: String },
    /// No run: the workflow is gone or paused, needs a plugin, or no longer has the trigger.
    Ignored(String),
}

impl Launched {
    /// What came of it, in a word.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Run { .. } => "run",
            Self::Skipped { .. } => "skipped",
            Self::Refused { .. } => "refused",
            Self::Duplicate { .. } => "duplicate",
            Self::Ignored(_) => "ignored",
        }
    }
}

/// Starts the run a trigger asks for, in the caller's transaction (spec 082 / H61 plan §7.3): the
/// only way a trigger starts a run. The current version with its inputs' defaults, `trigger`
/// recording the kind and only the fields it declares (for a webhook, only the body's keys its
/// filter lists), nobody as the starter. In order, under the workspace's then the workflow's start
/// lock: a key already used finds its run; a firing refused or skipped before it came here (a field
/// not as declared, a failed firing; a hold that drops it, a bucket given up on or whose trigger
/// changed) is recorded so; past the workspace limit, `skipped` (`workspace_limit`), unless the
/// workflow already has a run acting, behind which it only queues; a value a trigger filled that
/// would reach what a step acts on, here or in a child's current version, records it `refused`
/// (`input_target`, nobody); then the workflow's concurrency: `skip_while_running` records it
/// `skipped` (`running`) while a run is going (at the limit too, when that run acts: the workflow's
/// own rule, not `workspace_limit`, as a start by hand answers 409 there),
/// `one_at_a_time` cancels the runs started at the top still queued behind the running one
/// (`superseded`), a workflow with [`MAX_QUEUED`] runs queued records it `skipped`
/// (`queue_full`), and the run is queued. The run row, its program, its audit row and its event
/// commit together with the caller's transaction; so do a skipped or refused run's row, event and
/// audit row.
///
/// # Errors
/// Storage failures only: a refusal is recorded, never an error, so a consumer does not try the
/// event again for it.
pub(crate) async fn start_triggered(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    fire: Fire,
) -> Result<Launched, OneError> {
    let (mut run, version, invalid) = match triggered_run(deps, tx, &fire).await? {
        Ok(found) => found,
        Err(ignored) => return Ok(ignored),
    };
    let document = &version.document;
    // Filtered now, before the locks, so a value set again once the run ended stays hidden.
    if let Some((shown, whole)) = crate::run::recorded_trigger(deps, tx, &run, document).await {
        run.shown_trigger = Some(shown);
        run.shown_trigger_whole = whole;
    }
    let over = over_limit(deps, tx, fire.workspace).await?;
    lock_workflow(tx, &fire.workflow).await?;
    if let Some(run) = delivered(
        &mut *tx,
        &fire.workflow,
        &fire.dedupe,
        fire.dedupe_by_place.as_deref(),
    )
    .await?
    {
        return Ok(Launched::Duplicate { run });
    }
    let at = Asked {
        index: fire.trigger,
        bucket: &fire.bucket,
        now: fire.now,
    };
    if let Some(reason) = fire.refuse.or(invalid) {
        return refused(tx, &run, reason, at).await;
    }
    if let Some(reason) = fire.skip {
        return skipped(tx, &run, reason, at).await;
    }
    if over.is_some() && !acts(tx, &fire.workflow).await? {
        return skipped(tx, &run, "workspace_limit", at).await;
    }
    match nobody_may_target(deps, &mut *tx, fire.workspace, document).await {
        Ok(()) => {}
        Err(OneError::Forbidden(reason)) => return refused(tx, &run, reason, at).await,
        Err(e) => return Err(e),
    }
    run.inputs = match check_inputs(document, &json!({})) {
        Ok(inputs) => inputs,
        Err(why) => return refused(tx, &run, format!("invalid_inputs: {why}"), at).await,
    };
    match document.settings.concurrency {
        Some(ever_one_flow_api::Concurrency::SkipWhileRunning)
            if busy(deps, tx, &fire.workflow).await? =>
        {
            return skipped(tx, &run, "running", at).await;
        }
        Some(ever_one_flow_api::Concurrency::OneAtATime) => {
            supersede(deps, tx, &fire.workflow, &run.id, fire.now).await?;
        }
        _ if queue_full(tx, &fire.workflow).await? => {
            return skipped(tx, &run, "queue_full", at).await;
        }
        _ => {}
    }
    queue_triggered(deps, tx, run, (fire.kind, fire.trigger), fire.now).await
}

/// The run a start a trigger asks for would be (`queued`, its inputs not filled yet), the version
/// it would run, and why its fields refuse it when they are not as its kind declares; `Err` with
/// what came of it when nothing can run: the workflow is gone or paused, needs a plugin, or no
/// longer has that trigger (unless the start is only recorded, skipped or refused: it keeps the
/// fields it was given, already only those its kind declared).
async fn triggered_run(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    fire: &Fire,
) -> Result<Result<(NewRun, VersionRow, Option<String>), Launched>, OneError> {
    let found = match store::live_workflow(&mut *tx, fire.workspace, &fire.workflow).await {
        Ok(found) => found,
        Err(OneError::NotFound(_)) => {
            return Ok(Err(Launched::Ignored("the workflow is gone".into())));
        }
        Err(e) => return Err(e),
    };
    if found.state == "paused" {
        return Ok(Err(Launched::Ignored("workflow_paused".into())));
    }
    let needs = crate::kinds::needs(deps, &found.kinds);
    if !needs.is_empty() {
        return Ok(Err(Launched::Ignored(format!(
            "needs_plugin: {}",
            serde_json::to_string(&needs).unwrap_or_default()
        ))));
    }
    let Some(version) = version_row(&mut *tx, &fire.workflow, found.current_version).await? else {
        return Ok(Err(Launched::Ignored("the workflow is gone".into())));
    };
    let trigger = usize::try_from(fire.trigger)
        .ok()
        .and_then(|i| version.document.triggers.get(i))
        .filter(|t| t.kind == fire.kind);
    let (fields, invalid) = match (trigger, deps.triggers.get(fire.kind)) {
        (Some(trigger), Some(kind)) => {
            match crate::triggers::declared(&kind.spec, &trigger.filter, &fire.fields) {
                Ok(fields) => (fields, None),
                Err(why) => (Map::new(), Some(why)),
            }
        }
        _ if fire.skip.is_some() || fire.refuse.is_some() => (fire.fields.clone(), None),
        _ => {
            return Ok(Err(Launched::Ignored(
                "the workflow no longer has that trigger".into(),
            )));
        }
    };
    let run = NewRun {
        id: new_id(ids::RUN),
        workspace: fire.workspace,
        workflow: fire.workflow.clone(),
        version: found.current_version,
        trigger: json!({ "kind": fire.kind, "fields": fields }),
        inputs: json!({}),
        shown_inputs: None,
        // Filled by `start_triggered` before the run is recorded.
        shown_trigger: None,
        shown_trigger_whole: false,
        started_by: None,
        parent_run: None,
        replay_of: None,
        replay_from: None,
        dedupe_key: Some(fire.dedupe.clone()),
    };
    Ok(Ok((run, version, invalid)))
}

/// Queues a run a trigger started: its row, its program, its audit row and its event, in the
/// caller's transaction.
async fn queue_triggered(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    run: NewRun,
    (kind, index): (&str, i32),
    now: OffsetDateTime,
) -> Result<Launched, OneError> {
    insert_run(tx, &run).await?;
    // Nobody chose its inputs (the saver's defaults); what the trigger fills reaches a child only
    // as chosen by nobody (`reach::nobody`, at each child start).
    let state = RunState {
        run: run.id.clone(),
        workflow: run.workflow.clone(),
        version: run.version,
        ..RunState::default()
    };
    let started = deps
        .starter
        .start::<RunProgram>(
            tx,
            Some(&run.workflow),
            &state,
            StartOptions {
                workspace: Some(run.workspace),
                created_by: None,
                on_conflict: Some(OnConflict::Queue),
            },
        )
        .await?;
    set_program(tx, &run.id, started.id.as_str()).await?;
    store::audit(
        tx,
        &Principal::System,
        run.workspace,
        "flows.run",
        &run.workflow,
        json!({ "run": run.id, "version": run.version, "trigger": kind, "trigger_index": index }),
    )
    .await?;
    store::announce(
        tx,
        run.workspace,
        "flows.run.queued",
        json!({ "id": run.id, "workflow": run.workflow, "status": "queued", "at": store::ts(Some(now)) }),
    )
    .await?;
    Ok(Launched::Run {
        run: run.id,
        program: started.id.as_str().to_owned(),
    })
}

/// Where a run a trigger asked for comes from: its trigger's index, the debounce key it fired
/// under, and now by the engine's clock.
#[derive(Debug, Clone, Copy)]
struct Asked<'a> {
    index: i32,
    bucket: &'a str,
    now: OffsetDateTime,
}

/// Records a run a trigger asked for as `skipped` for `reason`, with its event and its audit row,
/// or counts it on the like run it gathers into ([`gathered`]); nothing starts.
async fn skipped(
    tx: &mut sqlx::PgConnection,
    run: &NewRun,
    reason: &'static str,
    at: Asked<'_>,
) -> Result<Launched, OneError> {
    let run = not_started(tx, run, "skipped", reason, at).await?;
    Ok(Launched::Skipped { run, reason })
}

/// Records a run a trigger asked for as `refused` for `reason`, with its event and its audit row,
/// or counts it on the like run it gathers into ([`gathered`]); nothing starts.
async fn refused(
    tx: &mut sqlx::PgConnection,
    run: &NewRun,
    reason: String,
    at: Asked<'_>,
) -> Result<Launched, OneError> {
    let run = not_started(tx, run, "refused", &reason, at).await?;
    Ok(Launched::Refused { run, reason })
}

/// The key a skipped or refused run's repeats share: its trigger (index and kind), its debounce
/// key, its status and its reason, as a SHA-256 (a key or a reason may be long).
fn repeat_key(run: &NewRun, status: &str, reason: &str, at: Asked<'_>) -> String {
    let kind = run.trigger["kind"].as_str().unwrap_or_default();
    let key = format!("{}\n{kind}\n{status}\n{reason}\n{}", at.index, at.bucket);
    ever_one_crypto::sigv4::sha256_hex(key.as_bytes())
}

/// Q-H61-7: a skipped or refused run whose like (the same trigger,
/// debounce key, status and reason, [`repeat_key`]) ended within the trigger's debounce window,
/// or within a minute when it has none, is counted on that run (`repeats`) instead of a row, an
/// event and an audit row of its own: a noisy trigger past the limit leaves one row a window.
/// Under the workflow's start lock. The run it gathered into, if any.
async fn gathered(
    tx: &mut sqlx::PgConnection,
    run: &NewRun,
    key: &str,
    at: Asked<'_>,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar(
        "UPDATE p_flows.runs r SET repeats = r.repeats + 1
          WHERE r.id = (
            SELECT g.id FROM p_flows.runs g
             WHERE g.workflow_id = $1 AND g.repeat_key = $2
               AND g.finished_at > $3 - make_interval(secs => (COALESCE(
                     (SELECT NULLIF(t.debounce_ms, 0) FROM p_flows.triggers t
                       WHERE t.workflow_id = $1 AND t.idx = $4), 60000) / 1000.0)::float8)
             ORDER BY g.finished_at DESC LIMIT 1)
          RETURNING r.id",
    )
    .bind(&run.workflow)
    .bind(key)
    .bind(at.now)
    .bind(at.index)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)
}

/// How a hook call's delivery key begins (`hook:<hook>:<delivery>`).
pub(crate) const HOOK_DEDUPE: &str = "hook:";

/// Forgets, a few at a time, the gathered deliveries kept longer ago, on the engine's clock, than
/// the window an event's delivery is remembered for: flows never deletes a
/// run, so these rows would otherwise only grow. A hook call sent again after that is gathered
/// again.
async fn forget_gathered(tx: &mut sqlx::PgConnection, now: OffsetDateTime) -> Result<(), OneError> {
    sqlx::query(
        "DELETE FROM p_flows.gathered_deliveries WHERE ctid IN
           (SELECT ctid FROM p_flows.gathered_deliveries WHERE at < $1 LIMIT 100)",
    )
    .bind(now - crate::triggers::REMEMBERED)
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// A run a trigger asked for that does not start: its row, ended `status` for `reason`, its event
/// and its audit row as the platform (`flows.run` naming the trigger, the status and the reason),
/// in the caller's transaction; or, when it repeats a like run within the window, one more on that
/// run's count ([`gathered`]). The run that records it.
async fn not_started(
    tx: &mut sqlx::PgConnection,
    run: &NewRun,
    status: &str,
    reason: &str,
    at: Asked<'_>,
) -> Result<String, OneError> {
    let key = repeat_key(run, status, reason, at);
    if let Some(like) = gathered(tx, run, &key, at).await? {
        // A hook call's delivery is kept with the run it gathered into: sent again, it answers
        // `duplicate` there. No other key needs it:
        // an event's firing is remembered before it starts (`p_flows.trigger_deliveries`), and
        // a bucket or a schedule fires in the transaction that settles the bucket or moves the
        // schedule on, so neither asks twice.
        if let Some(dedupe) = run
            .dedupe_key
            .as_deref()
            .filter(|key| key.starts_with(HOOK_DEDUPE))
        {
            sqlx::query(
                "INSERT INTO p_flows.gathered_deliveries (workflow_id, dedupe_key, run_id, at)
                 VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
            )
            .bind(&run.workflow)
            .bind(dedupe)
            .bind(&like)
            .bind(at.now)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
            forget_gathered(tx, at.now).await?;
        }
        return Ok(like);
    }
    let (index, now) = (at.index, at.now);
    insert_run(tx, run).await?;
    end_run(tx, &run.id, status, false, Some(reason), now).await?;
    sqlx::query("UPDATE p_flows.runs SET repeat_key = $2 WHERE id = $1")
        .bind(&run.id)
        .bind(&key)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    let event = if status == "skipped" {
        "flows.run.skipped"
    } else {
        "flows.run.failed"
    };
    store::announce(
        tx,
        run.workspace,
        event,
        json!({ "id": run.id, "workflow": run.workflow, "status": status, "at": store::ts(Some(now)),
                "work_may_still_run": false }),
    )
    .await?;
    store::audit(
        tx,
        &Principal::System,
        run.workspace,
        "flows.run",
        &run.workflow,
        json!({ "run": run.id, "version": run.version, "trigger": run.trigger["kind"],
                "trigger_index": index, "status": status, "reason": reason }),
    )
    .await?;
    Ok(run.id.clone())
}

/// The names of the inputs given.
fn given_names(given: &Value) -> BTreeSet<String> {
    given
        .as_object()
        .map(|g| g.keys().cloned().collect())
        .unwrap_or_default()
}

/// The inputs a replay chooses again: every one the original run had whose value is not the
/// replayed version's default (a default is the saver's choice, as when a start gives nothing).
fn replayed_names(document: &Document, inputs: &Value) -> BTreeSet<String> {
    inputs
        .as_object()
        .map(|given| {
            given
                .iter()
                .filter(|(name, value)| {
                    document
                        .inputs
                        .get(*name)
                        .and_then(|input| input.default.as_ref())
                        != Some(*value)
                })
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// `flows.run`: a run by hand, with inputs.
///
/// # Errors
/// Not found; `workflow_paused`, `needs_plugin`, `already_running` (409); invalid inputs.
pub(crate) async fn start(
    deps: &Deps,
    cx: &ActionContext,
    workflow: &str,
    inputs: &Value,
) -> Result<Value, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let found = store::live_workflow(&mut conn, cx.workspace, workflow).await?;
    if found.state == "paused" {
        return Err(OneError::conflict(format!(
            "workflow_paused: `{workflow}` is paused; resume it first"
        )));
    }
    let needs = crate::kinds::needs(deps, &found.kinds);
    if !needs.is_empty() {
        return Err(OneError::conflict(format!(
            "needs_plugin: {}",
            serde_json::to_string(&needs).unwrap_or_default()
        )));
    }
    let version = version_row(&mut *conn, workflow, found.current_version)
        .await?
        .ok_or_else(|| OneError::not_found(format!("workflow `{workflow}`")))?;
    nobody_may_target(deps, &mut conn, cx.workspace, &version.document).await?;
    let starter = starter_may_target(
        deps,
        &mut conn,
        cx,
        &version.document,
        given_names(inputs),
        "whoever started the run",
    )
    .await?;
    let inputs = check_inputs(&version.document, inputs).map_err(|why| errors::invalid(&why))?;
    drop(conn);
    let account = cx.principal.account().map(|a| a.to_string());
    // No fields: shown as it is.
    let trigger = json!({ "kind": "manual", "fields": {}, "by": account });
    let run = NewRun {
        id: new_id(ids::RUN),
        workspace: cx.workspace,
        workflow: workflow.to_owned(),
        version: found.current_version,
        trigger: trigger.clone(),
        inputs,
        // What the person gave, shown back as given (it is theirs).
        shown_inputs: None,
        shown_trigger: Some(trigger),
        shown_trigger_whole: true,
        started_by: account.clone(),
        parent_run: None,
        replay_of: None,
        replay_from: None,
        dedupe_key: None,
    };
    let state = RunState {
        run: run.id.clone(),
        workflow: run.workflow.clone(),
        version: run.version,
        choosers: starter.into_iter().collect(),
        ..RunState::default()
    };
    let data = json!({ "run": run.id, "version": run.version });
    launch(
        deps,
        &run,
        &state,
        &[],
        version.document.settings.concurrency,
        Audit {
            principal: &cx.principal,
            action: "flows.run",
            target: workflow,
            data,
        },
    )
    .await
}

/// A step a replay copies: its outputs as handed on, and as people saw them.
type Copied = (String, Option<Value>, Option<Value>);

/// The audit row a start writes with the run.
struct Audit<'a> {
    principal: &'a Principal,
    action: &'a str,
    target: &'a str,
    data: Value,
}

/// Inserts a run (with the steps a replay copies) and starts its program in one transaction,
/// under the workspace's then the workflow's start lock, with the start's audit row and the run's
/// `flows.run.queued` event. A start by hand or a replay past the workspace limit
/// answers 429 (`workspace_limit`, naming the limit, plan §7.3, D5), unless its workflow already
/// has a run acting, behind which it only queues (the
/// workflow's own rule is looked at first), and one past the workflow's
/// queue 429 (`queue_full`); the workflow's concurrency is followed as for a trigger's start,
/// except that `skip_while_running` refuses it (`already_running`, 409) instead of recording
/// it.
async fn launch(
    deps: &Deps,
    run: &NewRun,
    state: &RunState,
    copied: &[Copied],
    concurrency: Option<ever_one_flow_api::Concurrency>,
    audit: Audit<'_>,
) -> Result<Value, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let over = over_limit(deps, &mut tx, run.workspace).await?;
    let skip_while_running = concurrency == Some(ever_one_flow_api::Concurrency::SkipWhileRunning);
    start_lock(deps, &mut tx, &run.workflow, skip_while_running).await?;
    if let Some(acting) = over
        && !acts(&mut tx, &run.workflow).await?
    {
        return Err(OneError::too_many(format!(
            "workspace_limit: the workspace already has {acting} runs acting, its limit (`max_concurrent_runs`, {}); start this one when one ends",
            deps.max_runs
        )));
    }
    if concurrency == Some(ever_one_flow_api::Concurrency::OneAtATime) {
        supersede(
            deps,
            &mut tx,
            &run.workflow,
            &run.id,
            OffsetDateTime::now_utc(),
        )
        .await?;
    } else if queue_full(&mut tx, &run.workflow).await? {
        return Err(queue_full_error());
    }
    insert_run(&mut tx, run).await?;
    for (step, outputs, shown) in copied {
        record_step(
            &mut tx,
            &run.id,
            step,
            1,
            "succeeded",
            outputs.as_ref().and_then(Value::as_object),
            shown.as_ref(),
            Some("copied by replay"),
        )
        .await?;
    }
    let started = deps
        .starter
        .start::<RunProgram>(
            &mut tx,
            Some(&run.workflow),
            state,
            StartOptions {
                workspace: Some(run.workspace),
                created_by: run.started_by.clone(),
                on_conflict: Some(OnConflict::Queue),
            },
        )
        .await?;
    set_program(&mut tx, &run.id, started.id.as_str()).await?;
    store::audit(
        &mut tx,
        audit.principal,
        run.workspace,
        audit.action,
        audit.target,
        audit.data,
    )
    .await?;
    let now = OffsetDateTime::now_utc();
    store::announce(
        &mut tx,
        run.workspace,
        "flows.run.queued",
        json!({ "id": run.id, "workflow": run.workflow, "status": "queued", "at": store::ts(Some(now)) }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(
        json!({ "run": run.id, "program": started.id.as_str(), "queued": started.queued, "status": "queued" }),
    )
}

/// `flows.cancel`: cancels a run; its running step's work is cancelled too. A finished run is
/// left as it is; a run whose program already ended is closed with the program's end.
///
/// # Errors
/// Not found; storage failures.
pub(crate) async fn cancel(deps: &Deps, cx: &ActionContext, id: &str) -> Result<Value, OneError> {
    let run = run_in(&deps.pool, cx.workspace, id).await?;
    if run.is_final() {
        return Ok(json!({ "run": run.id, "status": run.status, "canceled": false }));
    }
    let Some(program) = run
        .program_id
        .as_deref()
        .and_then(|p| ProgramId::parse(p).ok())
    else {
        return Err(OneError::conflict("the run has no program to cancel"));
    };
    let now = OffsetDateTime::now_utc();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if let Some(status) = close_ended(deps, &mut tx, &run, now).await? {
        tx.commit().await.map_err(pg)?;
        return Ok(json!({ "run": run.id, "status": status, "canceled": false }));
    }
    if let Err(e) = deps
        .starter
        .signal(&mut tx, &program, ever_one_programs::CANCEL)
        .await
    {
        // Ended between the read and the signal: close the run with the program's end.
        if let Some(status) = close_ended(deps, &mut tx, &run, now).await? {
            tx.commit().await.map_err(pg)?;
            return Ok(json!({ "run": run.id, "status": status, "canceled": false }));
        }
        return Err(e);
    }
    // A run still queued behind another ends at once, without its program running a step.
    if let Some(view) = deps.starter.get(&mut tx, &program).await?
        && view.status.as_str() == "canceled"
        && let Some(marked) = end_run(&mut tx, &run.id, "canceled", false, None, now).await?
    {
        store::announce(
            &mut tx,
            run.workspace,
            "flows.run.canceled",
            run_event(&run, "canceled", now, marked),
        )
        .await?;
    }
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        "flows.cancel",
        &run.id,
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "run": run.id, "canceled": true }))
}

/// Every step reachable from `from` (and `from`).
fn downstream(document: &Document, from: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::from([from.to_owned()]);
    let mut queue = vec![from.to_owned()];
    while let Some(here) = queue.pop() {
        for edge in document.edges.iter().filter(|e| e.from == here) {
            if seen.insert(edge.to.clone()) {
                queue.push(edge.to.clone());
            }
        }
    }
    seen
}

/// `flows.replay`: a new run with the same trigger and inputs, the steps before `from` (default:
/// the first failed step) copied as succeeded with their outputs; on the pinned version, or on
/// the latest when every copied step is unchanged there.
///
/// # Errors
/// Not found; `replay_version_mismatch` (409); `replay_too_old` (409) when the oldest run above it
/// began more than seven days ago; nothing to replay from.
#[allow(
    clippy::too_many_lines,
    reason = "one check after another, then the copy, in one transaction"
)]
pub(crate) async fn replay(
    deps: &Deps,
    cx: &ActionContext,
    id: &str,
    from: Option<&str>,
    latest: bool,
) -> Result<Value, OneError> {
    let original = run_in(&deps.pool, cx.workspace, id).await?;
    if !original.is_final() {
        return Err(OneError::conflict(
            "the run has not ended; cancel it or wait",
        ));
    }
    // A replay holds what its original's steps were handed: it counts from the start of the
    // oldest run above it, and starts within seven days of it.
    if deps.starter.now() - original.began() > REPLAY_WITHIN {
        return Err(OneError::conflict(REPLAY_TOO_OLD));
    }
    let pinned = version_row(&deps.pool, &original.workflow, original.version)
        .await?
        .ok_or_else(|| OneError::not_found("the run's version"))?;
    let rows = sqlx::query(
        "SELECT DISTINCT ON (step) step, status, outputs, shown_outputs, key FROM p_flows.run_steps
          WHERE run_id = $1 ORDER BY step, attempt DESC",
    )
    .bind(&original.id)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut statuses: BTreeMap<String, (String, Option<Value>, String)> = BTreeMap::new();
    let mut shown: BTreeMap<String, Option<Value>> = BTreeMap::new();
    for row in rows {
        let step: String = row.try_get("step").map_err(pg)?;
        shown.insert(step.clone(), row.try_get("shown_outputs").map_err(pg)?);
        statuses.insert(
            step,
            (
                row.try_get("status").map_err(pg)?,
                row.try_get("outputs").map_err(pg)?,
                row.try_get("key").map_err(pg)?,
            ),
        );
    }
    let order = crate::run::order(&pinned.document);
    let from = match from {
        Some(step) if pinned.document.steps.contains_key(step) => step.to_owned(),
        Some(step) => {
            return Err(errors::invalid(&format!(
                "the workflow has no step `{step}`"
            )));
        }
        None => order
            .iter()
            .find(|s| statuses.get(*s).is_some_and(|(st, _, _)| st == "failed"))
            .cloned()
            .ok_or_else(|| errors::invalid("no step failed: name the step to replay from"))?,
    };
    let rerun = downstream(&pinned.document, &from);
    // An approval is never copied: it is asked again, and nothing it gates is copied either.
    let gated: BTreeSet<String> = pinned
        .document
        .steps
        .iter()
        .filter(|(_, step)| step.kind == "approve")
        .flat_map(|(id, _)| downstream(&pinned.document, id))
        .collect();
    let copied: Vec<String> = order
        .iter()
        .filter(|s| !rerun.contains(*s) && !gated.contains(*s))
        .filter(|s| statuses.get(*s).is_some_and(|(st, _, _)| st == "succeeded"))
        .cloned()
        .collect();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let workflow = store::live_workflow(&mut conn, cx.workspace, &original.workflow).await?;
    drop(conn);
    if workflow.state == "paused" {
        return Err(OneError::conflict(format!(
            "workflow_paused: `{}` is paused; resume it first",
            original.workflow
        )));
    }
    let (version, doc) = if latest {
        let current = version_row(&deps.pool, &original.workflow, workflow.current_version)
            .await?
            .ok_or_else(|| OneError::not_found("the latest version"))?;
        for step in &copied {
            let before = pinned
                .document
                .steps
                .get(step)
                .map(|s| serde_json::to_value(s).unwrap_or_default());
            let after = current
                .document
                .steps
                .get(step)
                .map(|s| serde_json::to_value(s).unwrap_or_default());
            if before.is_none() || before != after {
                return Err(OneError::conflict(format!(
                    "replay_version_mismatch: step `{step}` changed since the run; replay on its pinned version"
                )));
            }
        }
        (workflow.current_version, current.document)
    } else {
        (original.version, pinned.document)
    };
    // Whoever replays chooses the original inputs again, against the version the replay runs:
    // checked as a start is, and kept as a chooser for the child runs.
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    nobody_may_target(deps, &mut conn, cx.workspace, &doc).await?;
    let replayer = starter_may_target(
        deps,
        &mut conn,
        cx,
        &doc,
        replayed_names(&doc, &original.inputs),
        "whoever replayed the run",
    )
    .await?;
    drop(conn);
    let run = NewRun {
        id: new_id(ids::RUN),
        workspace: cx.workspace,
        workflow: original.workflow.clone(),
        version,
        trigger: original.trigger.clone(),
        inputs: original.inputs.clone(),
        // A replayed child run's inputs came from its parent's outputs: its shown copy only.
        shown_inputs: Some(original.shown_inputs.clone()),
        // The fields as the original was recorded: the values they held then stay hidden.
        shown_trigger: original.shown_trigger.clone(),
        shown_trigger_whole: original.shown_trigger_whole,
        started_by: cx.principal.account().map(|a| a.to_string()),
        parent_run: None,
        replay_of: Some(original.id.clone()),
        replay_from: Some(from.clone()),
        dedupe_key: None,
    };
    let base = RunState {
        run: run.id.clone(),
        workflow: run.workflow.clone(),
        version,
        choosers: replayer.into_iter().collect(),
        ..RunState::default()
    };
    let state = replay_state(&doc, base, &copied);
    let outputs: Vec<Copied> = copied
        .iter()
        .map(|step| {
            (
                step.clone(),
                statuses.get(step).and_then(|(_, o, _)| o.clone()),
                shown.get(step).cloned().flatten(),
            )
        })
        .collect();
    let data = json!({ "run": run.id, "from": from, "latest": latest });
    let mut out = launch(
        deps,
        &run,
        &state,
        &outputs,
        doc.settings.concurrency,
        Audit {
            principal: &cx.principal,
            action: "flows.replay",
            target: &original.id,
            data,
        },
    )
    .await?;
    out["from"] = json!(from);
    out["copied"] = json!(copied);
    out["version"] = json!(version);
    Ok(out)
}

/// `flows.runs.approve`: answers a waiting `approve` step.
///
/// # Errors
/// Not found; not waiting (409); the approver lacks the step's permission, or is the saver when
/// the step says `not_saver` (403).
pub(crate) async fn approve(
    deps: &Deps,
    cx: &ActionContext,
    id: &str,
    step: &str,
    approved: bool,
) -> Result<Value, OneError> {
    let run = run_in(&deps.pool, cx.workspace, id).await?;
    let version = version_row(&deps.pool, &run.workflow, run.version)
        .await?
        .ok_or_else(|| OneError::not_found("the run's version"))?;
    let Some(doc_step) = version
        .document
        .steps
        .get(step)
        .filter(|s| s.kind == "approve")
    else {
        return Err(OneError::not_found(format!("approval step `{step}`")));
    };
    let attempt: Option<i32> = sqlx::query_scalar(
        "SELECT attempt FROM p_flows.run_steps WHERE run_id = $1 AND step = $2 AND status = 'waiting'
          ORDER BY attempt DESC LIMIT 1",
    )
    .bind(&run.id)
    .bind(step)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    let Some(attempt) = attempt else {
        return Err(OneError::conflict(format!(
            "step `{step}` is not waiting for an approval"
        )));
    };
    let permission = doc_step
        .with
        .get("permission")
        .and_then(Value::as_str)
        .unwrap_or("flows:approve");
    deps.tenancy
        .authorize(&cx.principal, cx.workspace, permission)
        .await?;
    let by = cx
        .principal
        .account()
        .ok_or_else(|| OneError::forbidden("sign in required"))?;
    if doc_step.with.get("not_saver").and_then(Value::as_bool) == Some(true)
        && by == version.saved_by
    {
        return Err(OneError::forbidden(
            "this step needs someone other than the workflow's saver to approve",
        ));
    }
    let program = run
        .program_id
        .as_deref()
        .and_then(|p| ProgramId::parse(p).ok())
        .ok_or_else(|| OneError::conflict("the run has no program"))?;
    let decision = if approved { "approved" } else { "rejected" };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query(
        "UPDATE p_flows.run_steps SET outputs = $4, shown_outputs = $4
          WHERE run_id = $1 AND step = $2 AND attempt = $3",
    )
    .bind(&run.id)
    .bind(step)
    .bind(attempt)
    .bind(json!({ "decision": decision, "by": by.to_string() }))
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    deps.starter.signal(&mut tx, &program, WAKE).await?;
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        "flows.runs.approve",
        &run.id,
        json!({ "step": step, "decision": decision }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "run": run.id, "step": step, "decision": decision }))
}

/// `flows.runs.list`.
///
/// # Errors
/// Storage failures.
pub(crate) async fn list(
    deps: &Deps,
    workspace: WorkspaceId,
    workflow: Option<&str>,
    status: Option<&str>,
    limit: i64,
) -> Result<Value, OneError> {
    // The open runs this answer could show are closed first when their program ended.
    let open = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM p_flows.runs
          WHERE workspace_id = $1 AND ($2::text IS NULL OR workflow_id = $2)
            AND status IN ('queued', 'running', 'waiting')
          ORDER BY created_at DESC, id DESC LIMIT $3"
    )))
    .bind(workspace.to_string())
    .bind(workflow)
    .bind(limit)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    close_ended_of(
        deps,
        workspace,
        open.iter().map(run_of).collect::<Result<_, _>>()?,
    )
    .await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM p_flows.runs
          WHERE workspace_id = $1 AND ($2::text IS NULL OR workflow_id = $2)
            AND ($3::text IS NULL OR status = $3)
          ORDER BY created_at DESC, id DESC LIMIT $4"
    )))
    .bind(workspace.to_string())
    .bind(workflow)
    .bind(status)
    .bind(limit)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let page = rows.iter().map(run_of).collect::<Result<Vec<_>, _>>()?;
    let triggers = shown_triggers(deps, &page).await?;
    let runs: Vec<Value> = page
        .iter()
        .zip(triggers)
        .map(|(run, trigger)| {
            let mut view = run.view();
            view["trigger"] = trigger;
            view
        })
        .collect();
    Ok(json!({ "runs": runs }))
}

/// Closes the open runs of a list in `workspace` whose program ended, each as
/// [`closed_if_ended`] closes it: their programs read at once, in that workspace
/// ([`ever_one_programs::Starter::get_many`]), and only the runs whose program ended
/// closed, not each open run in a transaction of its own.
///
/// # Errors
/// Storage failures.
async fn close_ended_of(
    deps: &Deps,
    workspace: WorkspaceId,
    open: Vec<RunRow>,
) -> Result<(), OneError> {
    let programs: Vec<ProgramId> = open
        .iter()
        .filter(|run| !run.is_final())
        .filter_map(|run| run.program_id.as_deref())
        .filter_map(|p| ProgramId::parse(p).ok())
        .collect();
    if programs.is_empty() {
        return Ok(());
    }
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let ended: BTreeSet<String> = deps
        .starter
        .get_many(&mut conn, workspace, &programs)
        .await?
        .into_iter()
        .filter(|view| view.status.is_final())
        .map(|view| view.id.to_string())
        .collect();
    drop(conn);
    for run in open {
        if run.program_id.as_ref().is_some_and(|p| ended.contains(p)) {
            closed_if_ended(deps, run).await?;
        }
    }
    Ok(())
}

/// A run's trigger as people see it: the fields of the event or call that started it
/// through the run's filter, so a field holding a secret value is never shown (withheld when the
/// values cannot be read now). The stored fields stay as they are: the run's steps read them.
/// It also goes through the copy filtered when the run was recorded ([`RunRow::shown_trigger`]),
/// which keeps hidden a value set again since, and through the run's filter as it stands too when
/// that reads (a target filled since, a value set since). Once the version no longer reads, a
/// copy made with every step's target filled goes through the workspace's values and the targets
/// the run's attempts recorded (a value made a secret since is hidden);
/// without one the fields are withheld, since a resource only an earlier step's outputs name was
/// unknown. The copy is shown alone only when the values cannot be read now. For each of a page of
/// runs, in their order, the page's filters found at once: the list and the run view take
/// this one path.
async fn shown_triggers(deps: &Deps, page: &[RunRow]) -> Result<Vec<Value>, OneError> {
    let filtered: Vec<&RunRow> = page
        .iter()
        .filter(|run| text_fields(run).is_some())
        .collect();
    let mut filters = BTreeMap::new();
    if !filtered.is_empty() {
        // Read on a connection given back before the filters are built, which read values of
        // their own: the workspace's on flows' pool, the resources' through the secrets plugin.
        let targets = {
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            crate::run::stored_targets(deps, &mut conn, &filtered, crate::run::Stored::Fields).await
        };
        let found = crate::run::filters_of(deps, &filtered, targets).await;
        filters.extend(filtered.iter().map(|run| run.id.as_str()).zip(found));
    }
    Ok(page
        .iter()
        .map(|run| trigger_through(run, filters.get(run.id.as_str()).map(|f| &**f)))
        .collect())
}

/// The fields of a run's trigger as it is shown, when one of them holds a text: only those go
/// through its filter.
fn text_fields(run: &RunRow) -> Option<&Map<String, Value>> {
    run.shown_trigger
        .as_ref()
        .unwrap_or(&run.trigger)
        .get("fields")
        .and_then(Value::as_object)
        .filter(|fields| fields.values().any(holds_text))
}

/// [`shown_triggers`] for one run, through `filter`, its filter, found when a field holds a text
/// ([`text_fields`]); with none for such a field, the fields are withheld.
fn trigger_through(run: &RunRow, filter: Option<&LogFilter>) -> Value {
    let mut trigger = run
        .shown_trigger
        .clone()
        .unwrap_or_else(|| run.trigger.clone());
    let Some(fields) = text_fields(run).cloned() else {
        return trigger;
    };
    let withheld;
    let filter = if let Some(filter) = filter {
        filter
    } else {
        withheld = LogFilter::withheld();
        &withheld
    };
    // A filter that was not built (past its budget or its deadline) withholds the fields rather
    // than show the copy, which does not hide a value made a secret since (a budget reached it at
    // will).
    if filter.is_withheld() && !filter.is_unbuilt() && run.whole_copy() {
        return trigger;
    }
    trigger["fields"] = filter.outputs(&fields);
    trigger
}

/// Whether `value` holds a text anywhere (only a text can hold a secret value).
pub(crate) fn holds_text(value: &Value) -> bool {
    match value {
        Value::String(_) => true,
        Value::Array(items) => items.iter().any(holds_text),
        Value::Object(fields) => fields.values().any(holds_text),
        _ => false,
    }
}

/// `flows.runs.get`: the run with every step attempt.
///
/// # Errors
/// Not found; storage failures.
pub(crate) async fn get(deps: &Deps, workspace: WorkspaceId, id: &str) -> Result<Value, OneError> {
    let run = closed_if_ended(deps, run_in(&deps.pool, workspace, id).await?).await?;
    let rows = sqlx::query(
        "SELECT step, attempt, status, key, shown_outputs, error, log_bytes, started_at, finished_at
           FROM p_flows.run_steps WHERE run_id = $1 ORDER BY started_at NULLS LAST, step, attempt",
    )
    .bind(&run.id)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut steps = Vec::new();
    for row in rows {
        let started: Option<OffsetDateTime> = row.try_get("started_at").map_err(pg)?;
        let finished: Option<OffsetDateTime> = row.try_get("finished_at").map_err(pg)?;
        steps.push(json!({
            "step": row.try_get::<String, _>("step").map_err(pg)?,
            "attempt": row.try_get::<i32, _>("attempt").map_err(pg)?,
            "status": row.try_get::<String, _>("status").map_err(pg)?,
            "key": row.try_get::<String, _>("key").map_err(pg)?,
            // As people see them: through the run's filter when they were written.
            "outputs": row.try_get::<Option<Value>, _>("shown_outputs").map_err(pg)?,
            "error": row.try_get::<Option<String>, _>("error").map_err(pg)?,
            "log_bytes": row.try_get::<i32, _>("log_bytes").map_err(pg)?,
            "started_at": store::ts(started),
            "finished_at": store::ts(finished),
        }));
    }
    let mut out = run.view();
    out["steps"] = Value::Array(steps);
    out["trigger"] = shown_triggers(deps, std::slice::from_ref(&run))
        .await?
        .pop()
        .unwrap_or_else(|| trigger_through(&run, None));
    Ok(out)
}

/// `flows.runs.logs`: a run's log lines, in order (one step's when named).
///
/// # Errors
/// Not found; storage failures.
pub(crate) async fn logs(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
    step: Option<&str>,
) -> Result<Value, OneError> {
    let run = run_in(&deps.pool, workspace, id).await?;
    let rows = sqlx::query(
        "SELECT step, attempt, seq, at, line FROM p_flows.run_logs
          WHERE run_id = $1 AND ($2::text IS NULL OR step = $2)
          ORDER BY at, step, attempt, seq LIMIT $3",
    )
    .bind(&run.id)
    .bind(step)
    .bind(MAX_LOG_LINES + 1)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut truncated = i64::try_from(rows.len()).unwrap_or(i64::MAX) > MAX_LOG_LINES;
    let mut lines = Vec::new();
    let mut bytes = 0_usize;
    for row in rows
        .iter()
        .take(usize::try_from(MAX_LOG_LINES).unwrap_or(usize::MAX))
    {
        let line: String = row.try_get("line").map_err(pg)?;
        bytes = bytes.saturating_add(line.len());
        if bytes > MAX_LOG_ANSWER {
            truncated = true;
            break;
        }
        let at: OffsetDateTime = row.try_get("at").map_err(pg)?;
        lines.push(json!({
            "step": row.try_get::<String, _>("step").map_err(pg)?,
            "attempt": row.try_get::<i32, _>("attempt").map_err(pg)?,
            "at": store::ts(Some(at)),
            "line": line,
        }));
    }
    Ok(json!({ "run": run.id, "lines": lines, "truncated": truncated }))
}

#[cfg(test)]
mod tests {
    use super::check_inputs;
    use ever_one_flow_api::doc;
    use serde_json::json;

    #[test]
    fn inputs_are_checked_and_defaults_filled() {
        let d = doc::from_value(&json!({
            "schema": "ever-flow/v1", "name": "n",
            "inputs": { "app": { "type": "resource", "required": true },
                        "n": { "type": "number", "default": 3 },
                        "mode": { "type": "enum", "values": ["a", "b"] } },
            "steps": { "s": { "kind": "x" } }
        }))
        .unwrap();
        assert_eq!(
            check_inputs(&d, &json!({ "app": "res_1" })).unwrap(),
            json!({ "app": "res_1", "n": 3 })
        );
        assert!(check_inputs(&d, &json!({})).is_err(), "required");
        assert!(
            check_inputs(&d, &json!({ "app": "res_1", "n": "3" })).is_err(),
            "type"
        );
        assert!(
            check_inputs(&d, &json!({ "app": "res_1", "mode": "c" })).is_err(),
            "enum"
        );
        assert!(
            check_inputs(&d, &json!({ "app": "res_1", "x": 1 })).is_err(),
            "unknown"
        );
        assert!(
            check_inputs(&d, &json!({ "app": "${{ secrets.K }}" })).is_err(),
            "variable syntax in an input"
        );
    }
}
