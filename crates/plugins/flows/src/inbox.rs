//! The trigger inbox (spec 082 / H61).
//!
//! One durable consumer, `flows.triggers`, reads every workspace's events in order. It does not
//! fire each event's triggers itself (15 to 25 statements a firing under the workspace's start
//! lock, so a burst in one workspace would hold back every other workspace's triggers): the
//! consumer only records each event in the inbox of each workspace whose active workflows listen to
//! it ([`record`]: no lock), and the workspace's `flows.inbox` program takes its events in order
//! ([`InboxProgram`]): a burst delays its own workspace only, the programs engine running many such
//! programs at once.
//!
//! - **One program a workspace, always one.** `p_flows.inbox_drains` names the workspace's
//!   program. The consumer records an event and, in the same transaction, bumps the row's
//!   `generation` or, when the workspace has no program that still runs (none yet, or one that
//!   ended), starts one and names it: an event is never recorded without a program to take it,
//!   and a failed start records nothing, so the consumer's next try records it again. The program
//!   reads the generation before it looks at the inbox, and ends only when the inbox is empty and
//!   the generation is still the one it read: an event recorded while it ends is never left
//!   without a program. A program that fails for good hands the inbox to a new one when events
//!   still wait ([`HANDOVER`]).
//! - **In order, a batch at a time, then the others.** The program takes up to [`BATCH`] events a
//!   step, oldest first, each through [`crate::triggers::take`], and forgets each once taken (each
//!   firing is remembered with its delivery, so an event taken again changes nothing). After each
//!   batch it parks until now, so the engine, which claims the program due first, serves every
//!   program due before it (another workspace's inbox, the runs it started) before its next batch.
//! - **A failure that may clear** (a lock or statement timeout, a deadlock, a dropped connection)
//!   is never recorded: the event stays first in its inbox and is tried again after a wait that
//!   doubles from 1 second to 5 minutes ([`retry_after`]), holding back its own workspace only. A
//!   failure that would repeat is recorded `trigger_failed`, as before ([`crate::triggers`]). An
//!   inbox has no cap and no age limit: an event whose failure never clears waits, and holds back
//!   its workspace's later events, until it does.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_programs::{
    Flow, Program, ProgramId, Spec, StartOptions, StepCx, StepError, StepResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::Deps;
use crate::run::later;
use crate::store::pg;

/// The program that takes a workspace's inbox.
pub(crate) const KIND: &str = "flows.inbox";
/// How many events a step takes. The program parks after each step that leaves events, so a burst
/// holds a worker for one batch at a time.
const BATCH: usize = 50;
/// The label a program that fails for good runs before it ends: it hands the inbox to a new
/// program when events still wait.
const HANDOVER: &str = "handover";
/// The first wait after a failure that may clear; it doubles with each try.
const FIRST_WAIT: Duration = Duration::from_secs(1);
/// The longest wait after a failure that may clear.
const LONGEST_WAIT: Duration = Duration::from_mins(5);

/// The workspaces `event` may reach, with the trigger kinds listening in each.
pub(crate) fn workspaces(deps: &Deps, event: &Event) -> Vec<(WorkspaceId, Vec<&'static str>)> {
    let mut out: Vec<(WorkspaceId, Vec<&'static str>)> = Vec::new();
    for kind in deps.triggers.listening(&event.event_type) {
        let Some(workspace) = kind.matcher.as_ref().and_then(|m| m.workspace(event)) else {
            continue;
        };
        match out.iter_mut().find(|(w, _)| *w == workspace) {
            Some((_, kinds)) => kinds.push(kind.spec.id),
            None => out.push((workspace, vec![kind.spec.id])),
        }
    }
    out
}

/// The consumer's whole work for one event (`flows.triggers`): records it in the inbox of each
/// workspace a listening kind names, when an active workflow of that workspace listens to its
/// type and existed when it was committed (no lock; `triggers::take` asks again, and records
/// `skipped` an event a trigger changed or resumed since then matches), and, in the same
/// transaction, starts the workspace's `flows.inbox` program when it has none that still runs.
/// An event recorded before is not recorded again. The workspaces it was recorded for.
///
/// # Errors
/// Storage failures: nothing of that workspace is recorded, and the consumer tries the event
/// again.
pub(crate) async fn record(deps: &Deps, event: &Event) -> Result<Vec<WorkspaceId>, OneError> {
    let mut recorded = Vec::new();
    for (workspace, kinds) in workspaces(deps, event) {
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        let row = sqlx::query(
            "WITH listens AS (
               SELECT 1 FROM p_flows.triggers t JOIN p_flows.workflows w ON w.id = t.workflow_id
                WHERE t.workspace_id = $1 AND t.kind = ANY($2) AND t.event_types @> ARRAY[$3]::text[]
                  AND w.state = 'active' AND w.deleted_at IS NULL
                  AND w.created_at <= $7
                LIMIT 1),
             taken AS (
               INSERT INTO p_flows.inbox (workspace_id, event_id, event_seq, event_topic, event_type,
                                          event_at, event_data)
               SELECT $1, $4, $5, $6, $3, $7, $8 WHERE EXISTS (SELECT 1 FROM listens)
               ON CONFLICT (workspace_id, event_id) DO NOTHING
               RETURNING 1),
             bumped AS (
               UPDATE p_flows.inbox_drains SET generation = generation + 1
                WHERE workspace_id = $1 AND EXISTS (SELECT 1 FROM taken)
               RETURNING program_id)
             SELECT EXISTS (SELECT 1 FROM bumped) AS draining,
                    (SELECT program_id FROM bumped) AS program
              WHERE EXISTS (SELECT 1 FROM taken)",
        )
        .bind(workspace.to_string())
        .bind(&kinds)
        .bind(event.event_type.as_str())
        .bind(event.id.to_string())
        .bind(i64::try_from(event.seq).unwrap_or(i64::MAX))
        .bind(event.topic.as_str())
        .bind(event.ts)
        .bind(&event.data)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        let Some(row) = row else {
            continue;
        };
        let draining: bool = row.try_get("draining").map_err(pg)?;
        let program: Option<String> = row.try_get("program").map_err(pg)?;
        if !draining || !takes(deps, &mut tx, program.as_deref()).await? {
            start_in(deps, &mut tx, workspace).await?;
        }
        tx.commit().await.map_err(pg)?;
        recorded.push(workspace);
    }
    Ok(recorded)
}

/// Whether `program`, named by a workspace's drain, still runs: one that
/// ended, or is gone, takes nothing.
async fn takes(
    deps: &Deps,
    conn: &mut sqlx::PgConnection,
    program: Option<&str>,
) -> Result<bool, OneError> {
    let Some(id) = program.and_then(|p| ProgramId::parse(p).ok()) else {
        return Ok(false);
    };
    Ok(deps
        .starter
        .get(conn, &id)
        .await?
        .is_some_and(|p| !p.status.is_final()))
}

/// Names the workspace's `flows.inbox` program and starts it in the caller's transaction, unless
/// it has one that still runs.
async fn start_in(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
) -> Result<(), OneError> {
    let (fresh, program): (bool, Option<String>) = sqlx::query_as(
        "INSERT INTO p_flows.inbox_drains (workspace_id) VALUES ($1)
         ON CONFLICT (workspace_id) DO UPDATE SET generation = p_flows.inbox_drains.generation + 1
         RETURNING (xmax = 0), program_id",
    )
    .bind(workspace.to_string())
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    if !fresh && takes(deps, tx, program.as_deref()).await? {
        return Ok(());
    }
    let started = deps
        .starter
        .start::<InboxProgram>(
            &mut *tx,
            None,
            &InboxState {
                workspace: workspace.to_string(),
            },
            StartOptions {
                workspace: Some(workspace),
                created_by: None,
                on_conflict: None,
            },
        )
        .await?;
    sqlx::query("UPDATE p_flows.inbox_drains SET program_id = $2 WHERE workspace_id = $1")
        .bind(workspace.to_string())
        .bind(started.id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    Ok(())
}

/// The wait before the next try of an event whose firing failed `tries` times before this one.
fn retry_after(tries: i32) -> Duration {
    let doubled = 2u32.saturating_pow(u32::try_from(tries).unwrap_or(0).min(16));
    FIRST_WAIT.saturating_mul(doubled).min(LONGEST_WAIT)
}

/// An event waiting in an inbox.
struct Entry {
    id: i64,
    event: Event,
    tries: i32,
    next_at: Option<OffsetDateTime>,
}

/// The oldest event in `workspace`'s inbox.
async fn first(deps: &Deps, workspace: WorkspaceId) -> Result<Option<Entry>, OneError> {
    let row = sqlx::query(
        "SELECT id, event_id, event_seq, event_topic, event_type, event_at, event_data, tries,
                next_at
           FROM p_flows.inbox WHERE workspace_id = $1 ORDER BY id LIMIT 1",
    )
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id: String = row.try_get("event_id").map_err(pg)?;
    let seq: i64 = row.try_get("event_seq").map_err(pg)?;
    let topic: String = row.try_get("event_topic").map_err(pg)?;
    let event_type: String = row.try_get("event_type").map_err(pg)?;
    let at: OffsetDateTime = row.try_get("event_at").map_err(pg)?;
    let data: Value = row.try_get("event_data").map_err(pg)?;
    let id = id
        .parse()
        .map_err(|_| OneError::Internal("an inbox event's id".into()))?;
    Ok(Some(Entry {
        id: row.try_get("id").map_err(pg)?,
        event: Event::new(id, seq.unsigned_abs(), topic, event_type, at, data),
        tries: row.try_get("tries").map_err(pg)?,
        next_at: row.try_get("next_at").map_err(pg)?,
    }))
}

/// What a pass over an inbox left.
pub(crate) enum Drained {
    /// The inbox is empty.
    Empty,
    /// It took a batch; more may wait.
    More,
    /// Its first event waits until then, after a failure that may clear.
    Waiting(OffsetDateTime),
    /// Its first event's firing failed in a way that may clear; it is tried again at `until`.
    Failed {
        #[cfg_attr(
            not(feature = "harness"),
            expect(
                dead_code,
                reason = "the harness's take answers it; the program logs it"
            )
        )]
        error: OneError,
        until: OffsetDateTime,
    },
}

/// Takes up to [`BATCH`] of `workspace`'s events, oldest first. `force` takes the first even
/// before its wait ends (the harness, as a consumer's next pass once tried an event again).
///
/// # Errors
/// Storage failures of the inbox itself.
pub(crate) async fn drain(
    deps: &Deps,
    workspace: WorkspaceId,
    now: OffsetDateTime,
    force: bool,
) -> Result<Drained, OneError> {
    for _ in 0..BATCH {
        let Some(entry) = first(deps, workspace).await? else {
            return Ok(Drained::Empty);
        };
        if !force
            && let Some(at) = entry.next_at
            && at > now
        {
            return Ok(Drained::Waiting(at));
        }
        match crate::triggers::take(deps, workspace, &entry.event).await {
            Ok(()) => {
                sqlx::query("DELETE FROM p_flows.inbox WHERE id = $1")
                    .bind(entry.id)
                    .execute(&deps.pool)
                    .await
                    .map_err(pg)?;
            }
            Err(error) => {
                let until = later(now, retry_after(entry.tries));
                sqlx::query(
                    "UPDATE p_flows.inbox SET tries = tries + 1, next_at = $2 WHERE id = $1",
                )
                .bind(entry.id)
                .bind(until)
                .execute(&deps.pool)
                .await
                .map_err(pg)?;
                tracing::warn!(
                    %workspace,
                    event = %entry.event.id,
                    %error,
                    tries = entry.tries + 1,
                    "flows: a trigger's firing failed in a way that may clear; its event waits in its workspace's inbox"
                );
                return Ok(Drained::Failed { error, until });
            }
        }
    }
    Ok(Drained::More)
}

/// Takes every event in `workspace`'s inbox now, as the harness's delivery does; the first failure
/// that may clear, which leaves its event first in the inbox.
///
/// # Errors
/// That failure, or a storage failure of the inbox.
#[cfg(feature = "harness")]
pub(crate) async fn take_now(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    loop {
        match drain(deps, workspace, deps.starter.now(), true).await? {
            Drained::Empty => return Ok(()),
            Drained::More | Drained::Waiting(_) => {}
            Drained::Failed { error, .. } => return Err(error),
        }
    }
}

/// The workspace's drain as it stands: its generation and its program.
async fn drain_row(
    deps: &Deps,
    workspace: WorkspaceId,
) -> Result<Option<(i64, Option<String>)>, OneError> {
    sqlx::query_as(
        "SELECT generation, program_id FROM p_flows.inbox_drains WHERE workspace_id = $1",
    )
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)
}

/// What `flows.inbox` remembers: its workspace.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct InboxState {
    pub(crate) workspace: String,
}

/// The program that takes a workspace's inbox.
#[derive(Clone)]
pub(crate) struct InboxProgram(pub(crate) Deps);

#[async_trait]
impl Program for InboxProgram {
    const KIND: &'static str = KIND;
    type State = InboxState;

    fn spec(&self) -> Spec {
        Spec {
            // A storage failure of the inbox itself is tried again for as long as it lasts: the
            // workspace's events wait for it, and nothing else would take them.
            max_attempts: 100_000,
            on_fail: Some(HANDOVER),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut InboxState) -> StepResult {
        let deps = &self.0;
        let workspace: WorkspaceId = state
            .workspace
            .parse()
            .map_err(|_| StepError::permanent("an inbox's workspace id"))?;
        let me = cx.id().as_str().to_owned();
        if cx.label() == HANDOVER {
            return handover(deps, cx, workspace, &me).await;
        }
        let Some((seen, program)) = drain_row(deps, workspace)
            .await
            .map_err(StepError::transient)?
        else {
            return Flow::done(&json!({ "drained": false }));
        };
        if program.as_deref() != Some(me.as_str()) {
            // Another program takes this inbox.
            return Flow::done(&json!({ "drained": false }));
        }
        match drain(deps, workspace, cx.now(), false)
            .await
            .map_err(StepError::transient)?
        {
            // The others' turn first: parked until now, it is claimed again after every
            // program due before it.
            Drained::More => Ok(Flow::until(cx.now())),
            Drained::Waiting(until) | Drained::Failed { until, .. } => Ok(Flow::until(until)),
            Drained::Empty => {
                let ended = sqlx::query(
                    "DELETE FROM p_flows.inbox_drains
                      WHERE workspace_id = $1 AND generation = $2 AND program_id = $3",
                )
                .bind(workspace.to_string())
                .bind(seen)
                .bind(&me)
                .execute(&deps.pool)
                .await
                .map_err(|e| StepError::transient(pg(e)))?
                .rows_affected()
                    > 0;
                if ended {
                    Flow::done(&json!({ "drained": true }))
                } else {
                    // An event came after it looked: look again.
                    Ok(Flow::next("start"))
                }
            }
        }
    }
}

/// [`HANDOVER`]: the program fails for good, so it no longer takes the inbox; when events still
/// wait, a new program takes them now, rather than at the workspace's next event.
async fn handover(
    deps: &Deps,
    cx: &mut StepCx<'_>,
    workspace: WorkspaceId,
    me: &str,
) -> StepResult {
    let tx = cx.tx().await?;
    let mine: Option<i64> = sqlx::query_scalar(
        "UPDATE p_flows.inbox_drains SET program_id = NULL
          WHERE workspace_id = $1 AND program_id = $2 RETURNING generation",
    )
    .bind(workspace.to_string())
    .bind(me)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| StepError::transient(pg(e)))?;
    let waiting = mine.is_some()
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM p_flows.inbox WHERE workspace_id = $1)",
        )
        .bind(workspace.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| StepError::transient(pg(e)))?;
    if waiting {
        start_in(deps, tx, workspace)
            .await
            .map_err(StepError::transient)?;
    }
    Flow::done(&json!({ "drained": false, "handed_over": waiting }))
}
