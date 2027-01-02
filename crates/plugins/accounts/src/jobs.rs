//! The plugin's recurring jobs.
//!
//! - **`accounts.verify_all`** (nightly): every connection that is `ok`, `degraded` or `revoked` is
//!   verified again as the platform; a refused credential turns it `revoked` (the person who
//!   connected it is told once), one that works again comes back. A run never overlaps itself:
//!   it works for at most four minutes (under the job queue's five-minute claim, so the queue
//!   never hands the same run to a second worker while this one still works), oldest
//!   verification first, so the next run continues where it stopped; it **claims** each
//!   connection before calling the provider (`verify_claimed_at`, one row at a time with
//!   `FOR UPDATE SKIP LOCKED`), so two runs, on one server or on several, never verify the same
//!   connection at once; and it takes each verification's calls from the connection's hourly
//!   budget first (half the provider's rate, as scans do), skipping a connection whose budget is
//!   spent.
//! - **`accounts.prune`** (daily, plan §3): `pending` connections older than an hour are deleted
//!   with their credential's addresses (a connect that crashed); the credential of a disconnected
//!   connection whose erase failed is erased again; budgets older than 48 hours go; `planned`
//!   imports older than 7 days are `discarded` (each with its `accounts.import_discarded` event
//!   and audit row, 500 to a transaction). A pass tries each connection at most once, the
//!   never tried first, then those tried longest ago (`erase_tried_at`, stamped when an erase
//!   fails), 500 at a time until none is left or the run's time is spent, so connections whose
//!   erase keeps failing never hide the rest. Failures are counted (`erase_failures`): at the
//!   third the connection shows `credential.erase_failing`, is listed even when pending, and one
//!   `accounts.erase_failing` event and audit row go out.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_core::{JobSpec, OneError, Principal};
use ever_one_plugin_api::{JobHandler, JobOutcome, Schedule};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::Deps;
use crate::connect::{self, Calls, Outcome};
use crate::store::{self, Connection, pg};

/// The nightly verification's job kind.
pub(crate) const VERIFY_ALL: &str = "accounts.verify_all";
/// The daily prune's job kind.
pub(crate) const PRUNE: &str = "accounts.prune";

/// How old a `pending` connection is before it is pruned.
pub(crate) const PENDING_FOR_MINUTES: i32 = 60;
/// Hours a budget row is kept.
const KEEP_BUDGET_HOURS: i32 = 48;
/// Days a `planned` import is kept before it is discarded.
const KEEP_PLANNED_DAYS: i32 = 7;
/// How long one `accounts.verify_all` run works before it stops (the next run takes the rest):
/// under the job queue's five-minute claim, with room for the verification under way (15 s to
/// verify, 20 s of probes).
pub(crate) const VERIFY_RUN: Duration = Duration::from_mins(4);
/// How long a connection stays claimed by the run that claimed it. Longer than a run, so a run
/// never verifies a connection twice; a run that stopped or crashed lets go after it.
pub(crate) const VERIFY_CLAIM_MINUTES: i32 = 10;
/// How long a pass may take over its runs before what is left waits for the next pass (the
/// nightly schedule starts one every 24 hours).
const PASS: time::Duration = time::Duration::hours(12);

/// The recurring jobs.
pub(crate) fn schedules() -> Vec<Schedule> {
    vec![
        Schedule {
            kind: VERIFY_ALL,
            every: Duration::from_hours(24),
            payload: json!({}),
        },
        Schedule {
            kind: PRUNE,
            every: Duration::from_hours(24),
            payload: json!({}),
        },
    ]
}

/// `accounts.verify_all`. A payload `{"workspace": "<id>"}` verifies one workspace only, and
/// `{"stop_after_ms": n}` shortens the run (never past [`VERIFY_RUN`]).
pub(crate) struct VerifyAll(pub(crate) Deps);

#[async_trait]
impl JobHandler for VerifyAll {
    fn kind(&self) -> &'static str {
        VERIFY_ALL
    }

    fn max_attempts(&self) -> i32 {
        // Tomorrow's run does the same work.
        1
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let since = payload["since"]
            .as_str()
            .and_then(|at| OffsetDateTime::parse(at, &Rfc3339).ok());
        let only = payload["workspace"].as_str();
        match verify_all(&self.0, only, run_for(&payload), since).await {
            Ok(done) => {
                tracing::info!(
                    ok = done.ok,
                    degraded = done.degraded,
                    revoked = done.revoked,
                    unavailable = done.unavailable,
                    over_budget = done.over_budget,
                    stopped = done.stopped,
                    "accounts: nightly verification"
                );
                if done.stopped
                    && let Err(e) = continue_pass(&self.0, &payload, done.since).await
                {
                    // Tomorrow's pass starts with what this one left: oldest attempt first.
                    tracing::warn!(error = %e,
                        "accounts: the rest of the nightly verification could not be queued");
                }
                JobOutcome::Done
            }
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// Queues the rest of a pass that stopped on its time, to run at once: the same payload with
/// the pass's start, so the next run goes on with the connections this pass has not tried yet
/// and ends when there are none. A pass older than [`PASS`] is not continued.
async fn continue_pass(
    deps: &Deps,
    payload: &Value,
    since: Option<OffsetDateTime>,
) -> Result<(), OneError> {
    let Some(since) = since.filter(|since| OffsetDateTime::now_utc() - *since < PASS) else {
        return Ok(());
    };
    let since = since
        .format(&Rfc3339)
        .map_err(|e| OneError::Internal(format!("accounts: a pass's start: {e}")))?;
    let mut next = match payload {
        Value::Object(fields) => fields.clone(),
        _ => serde_json::Map::new(),
    };
    next.insert("since".to_owned(), Value::String(since));
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    ever_one_db::enqueue_job(&mut conn, &JobSpec::now(VERIFY_ALL, Value::Object(next)))
        .await
        .map_err(OneError::from)?;
    Ok(())
}

/// How long a run may work: [`VERIFY_RUN`], or less when the payload asks.
fn run_for(payload: &Value) -> Duration {
    payload["stop_after_ms"]
        .as_u64()
        .map_or(VERIFY_RUN, |ms| Duration::from_millis(ms).min(VERIFY_RUN))
}

/// What one verification run did: connections `ok`, `degraded`, `revoked`, unavailable, left for
/// the next run because their hourly budget was spent; and whether it stopped on its time.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Verified {
    pub(crate) ok: usize,
    pub(crate) degraded: usize,
    pub(crate) revoked: usize,
    pub(crate) unavailable: usize,
    pub(crate) over_budget: usize,
    pub(crate) stopped: bool,
    /// When the pass this run belongs to began.
    pub(crate) since: Option<OffsetDateTime>,
}

/// One verification run (of one workspace, or of all), for at most `run_for`: each connection
/// the pass has not tried yet is claimed, the one tried longest ago first, its calls taken from
/// its hourly budget, then verified (see the module). `since` is the start of the pass a run
/// continues; a run without one starts a pass.
///
/// # Errors
/// Storage failures; a provider's refusal is recorded and the run goes on.
pub(crate) async fn verify_all(
    deps: &Deps,
    only: Option<&str>,
    run_for: Duration,
    since: Option<OffsetDateTime>,
) -> Result<Verified, OneError> {
    let started = Instant::now();
    // The database's clock, as `verified_at` and `verify_claimed_at` are: what this pass, or
    // another one at the same time, tried after it began is not tried again.
    let began: OffsetDateTime = match since {
        Some(since) => since,
        None => sqlx::query_scalar("SELECT now()")
            .fetch_one(&deps.pool)
            .await
            .map_err(pg)?,
    };
    let mut out = Verified {
        since: Some(began),
        ..Verified::default()
    };
    loop {
        if started.elapsed() >= run_for {
            out.stopped = true;
            break;
        }
        let Some(connection) = claim_next(deps, only, began).await? else {
            break;
        };
        if !budget_allows(deps, &connection).await? {
            tracing::info!(connection = %connection.id,
                "accounts: a nightly verification waits: the connection's hourly budget is spent");
            out.over_budget += 1;
            continue;
        }
        match connect::reverify(deps, &Principal::System, &connection, Calls::Reserved).await {
            Ok((Outcome::Ok, _)) => out.ok += 1,
            Ok((Outcome::Degraded, _)) => out.degraded += 1,
            Ok((Outcome::Revoked, _)) => out.revoked += 1,
            Ok((Outcome::Unavailable(_), _)) | Err(_) => {
                tracing::info!(connection = %connection.id,
                    "accounts: a nightly verification could not reach the provider");
                out.unavailable += 1;
            }
        }
    }
    Ok(out)
}

/// Claims the next connection to verify: not tried (verified, or claimed) since the pass
/// `began`, not claimed by a run in the last [`VERIFY_CLAIM_MINUTES`], the one tried longest ago
/// first. One row, locked while it is claimed and skipped by a run claiming at the same moment,
/// so no two runs claim the same connection.
///
/// The order is by the last attempt, not the last success: a connection that stays revoked or
/// unreachable never moves its `verified_at`, and ordered by that it would be first every night
/// and keep the healthy ones from ever being verified again.
async fn claim_next(
    deps: &Deps,
    only: Option<&str>,
    began: OffsetDateTime,
) -> Result<Option<Connection>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_accounts.connections SET verify_claimed_at = now()
          WHERE id = (SELECT id FROM p_accounts.connections
                       WHERE state IN ('ok', 'degraded', 'revoked')
                         AND ($1::text IS NULL OR workspace_id = $1)
                         AND (verified_at IS NULL OR verified_at < $2)
                         AND (verify_claimed_at IS NULL
                              OR verify_claimed_at
                                 < LEAST($2, now() - make_interval(mins => $3)))
                       ORDER BY GREATEST(verified_at, verify_claimed_at) NULLS FIRST, id
                       LIMIT 1
                       FOR UPDATE SKIP LOCKED)
         RETURNING {}",
        store::COLUMNS
    )))
    .bind(only)
    .bind(began)
    .bind(VERIFY_CLAIM_MINUTES)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    row.as_ref()
        .map(Connection::from_row)
        .transpose()
        .map_err(pg)
}

/// Takes a verification's calls (one verify, one probe per kind) from the connection's hourly
/// budget, half the provider's rate as for scans; `false` when they do not fit. A provider that is
/// not installed costs nothing here: the verification answers it is unavailable without a call.
async fn budget_allows(deps: &Deps, connection: &Connection) -> Result<bool, OneError> {
    let Some(provider) = deps.providers.get(&connection.provider) else {
        return Ok(true);
    };
    let calls = provider
        .capabilities()
        .into_iter()
        .fold(store::read_cost(provider.as_ref()), |sum, kind| {
            sum.saturating_add(store::inventory_read_cost(provider.as_ref(), kind, None))
        });
    store::spend(
        &deps.pool,
        &connection.id,
        calls,
        store::hourly_limit(provider.as_ref()),
    )
    .await
}

/// `accounts.prune`.
pub(crate) struct Prune(pub(crate) Deps);

#[async_trait]
impl JobHandler for Prune {
    fn kind(&self) -> &'static str {
        PRUNE
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match prune(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// What one prune pass removed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Pruned {
    pub(crate) pending: u64,
    pub(crate) erased: u64,
    pub(crate) budgets: u64,
    pub(crate) imports: u64,
}

/// Rows one query of a prune pass reads.
const PRUNE_BATCH: i64 = 500;
/// How long each of a prune run's two erase parts (pending rows, disconnected rows) works: the
/// two together stay under the job queue's five-minute claim, as `accounts.verify_all` does.
const PRUNE_PART: Duration = Duration::from_mins(2);

/// Which connections a prune part erases.
#[derive(Debug, Clone, Copy)]
enum Left {
    /// A connect that crashed between its pending row and `ok`.
    Pending,
    /// A disconnect whose erase failed.
    Disconnected,
}

/// The next connections of a prune pass that `left` selects: those not yet tried in this pass
/// (`pass`), the never tried first, then the tried longest ago, then the oldest (spec 081: rows
/// whose erase keeps failing never hide the rest).
async fn due(deps: &Deps, left: Left, pass: OffsetDateTime) -> Result<Vec<Connection>, OneError> {
    let filter = match left {
        Left::Pending => "state = 'pending' AND created_at < now() - make_interval(mins => $2)",
        Left::Disconnected => "state = 'disconnected' AND credential_erased_at IS NULL",
    };
    let query = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM p_accounts.connections
          WHERE {filter} AND (erase_tried_at IS NULL OR erase_tried_at < $1)
          ORDER BY erase_tried_at ASC NULLS FIRST, created_at, id
          LIMIT {PRUNE_BATCH}",
        store::COLUMNS
    )))
    .bind(pass);
    let query = match left {
        Left::Pending => query.bind(PENDING_FOR_MINUTES),
        Left::Disconnected => query,
    };
    let rows = query.fetch_all(&deps.pool).await.map_err(pg)?;
    rows.iter()
        .map(|row| Connection::from_row(row).map_err(pg))
        .collect()
}

/// Notes that a connection's erase was tried in this pass and failed, and counts it. At the
/// [`store::ERASE_FAILING_AFTER`]th failure the connection shows `credential.erase_failing` (and
/// is listed, pending or not), and one `accounts.erase_failing` event and its audit row go out in
/// the same transaction; the count only grows, so they go out once.
async fn tried(deps: &Deps, id: &str) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_accounts.connections
            SET erase_tried_at = clock_timestamp(), erase_failures = erase_failures + 1
          WHERE id = $1
         RETURNING {}",
        store::COLUMNS
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    if let Some(row) = row {
        let updated = Connection::from_row(&row).map_err(pg)?;
        if updated.erase_failures == store::ERASE_FAILING_AFTER
            && let Ok(workspace) = updated.workspace()
        {
            store::announce(&mut tx, workspace, "accounts.erase_failing", &updated).await?;
            store::audit(
                &mut tx,
                &Principal::System,
                workspace,
                "accounts.erase_failing",
                &updated.id,
                json!({ "provider": updated.provider, "state": updated.state,
                        "backend": updated.credential_backend,
                        "failures": updated.erase_failures }),
            )
            .await?;
            tracing::warn!(connection = %updated.id, backend = %updated.credential_backend,
                failures = updated.erase_failures,
                "accounts: a credential could not be erased in several prune passes; an admin \
                 must look at its backend");
        }
    }
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// One prune pass (see the module).
///
/// # Errors
/// Storage failures.
pub(crate) async fn prune(deps: &Deps) -> Result<Pruned, OneError> {
    let mut out = Pruned::default();
    // Rows tried before this instant are due in this pass; a row tried in it is not taken again.
    let pass: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&deps.pool)
        .await
        .map_err(pg)?;
    for left in [Left::Pending, Left::Disconnected] {
        let started = Instant::now();
        'part: loop {
            let batch = due(deps, left, pass).await?;
            if batch.is_empty() {
                break;
            }
            for connection in batch {
                if started.elapsed() >= PRUNE_PART {
                    break 'part;
                }
                let erased = match left {
                    // A connect that crashed between its pending row and `ok`: its addresses,
                    // then the row.
                    Left::Pending => {
                        let erased = connect::erase(deps, &connection).await;
                        if erased {
                            out.pending += sqlx::query(
                                "DELETE FROM p_accounts.connections
                                  WHERE id = $1 AND state = 'pending'",
                            )
                            .bind(&connection.id)
                            .execute(&deps.pool)
                            .await
                            .map_err(pg)?
                            .rows_affected();
                        }
                        erased
                    }
                    // A disconnect whose erase failed.
                    Left::Disconnected => {
                        let erased = connect::mark_erased(deps, &connection).await?;
                        out.erased += u64::from(erased);
                        erased
                    }
                };
                if !erased {
                    tried(deps, &connection.id).await?;
                }
            }
        }
    }
    out.budgets = sqlx::query(
        "DELETE FROM p_accounts.budgets WHERE hour < now() - make_interval(hours => $1)",
    )
    .bind(KEEP_BUDGET_HOURS)
    .execute(&deps.pool)
    .await
    .map_err(pg)?
    .rows_affected();
    out.imports = discard_planned(deps).await?;
    Ok(out)
}

/// Discards the `planned` imports older than [`KEEP_PLANNED_DAYS`], each with its event and audit
/// row in the transaction of its change, [`PRUNE_BATCH`] to a transaction; how many.
async fn discard_planned(deps: &Deps) -> Result<u64, OneError> {
    let mut discarded = 0;
    loop {
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        let rows: Vec<(String, String)> = sqlx::query_as(
            "UPDATE p_accounts.imports SET state = 'discarded', updated_at = now()
              WHERE id IN (SELECT id FROM p_accounts.imports
                            WHERE state = 'planned'
                              AND created_at < now() - make_interval(days => $1)
                            ORDER BY created_at LIMIT $2
                              FOR UPDATE SKIP LOCKED)
             RETURNING id, workspace_id",
        )
        .bind(KEEP_PLANNED_DAYS)
        .bind(PRUNE_BATCH)
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?;
        for (id, workspace) in &rows {
            let Ok(workspace) = workspace.parse::<ever_one_core::WorkspaceId>() else {
                continue;
            };
            crate::imports::announce(&mut tx, workspace, "accounts.import_discarded", id).await?;
            store::audit(
                &mut tx,
                &Principal::System,
                workspace,
                "accounts.imports.discarded",
                id,
                json!({ "after_days": KEEP_PLANNED_DAYS }),
            )
            .await?;
        }
        tx.commit().await.map_err(pg)?;
        discarded += u64::try_from(rows.len()).unwrap_or(u64::MAX);
        if rows.len() < usize::try_from(PRUNE_BATCH).unwrap_or(usize::MAX) {
            return Ok(discarded);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    /// A pending connection is pruned once it is an hour old. The
    /// prune's e2e ages its rows well clear of the cut-off (61 and 30 minutes), so this pins it.
    #[test]
    fn a_pending_connection_is_pruned_after_an_hour() {
        assert_eq!(super::PENDING_FOR_MINUTES, 60);
    }

    #[test]
    fn a_run_works_four_minutes_at_most() {
        assert_eq!(super::run_for(&json!({})), super::VERIFY_RUN);
        assert_eq!(
            super::run_for(&json!({ "stop_after_ms": 1500 })),
            Duration::from_millis(1500),
            "a payload shortens the run"
        );
        assert_eq!(
            super::run_for(&json!({ "stop_after_ms": 86_400_000 })),
            super::VERIFY_RUN,
            "and never lengthens it"
        );
        // Under the job queue's five-minute claim, with a whole verification (15 s + 20 s) to
        // spare; a claim outlives a run.
        let queue_claim = Duration::from_mins(5);
        let verification = Duration::from_secs(35);
        let claim = Duration::from_mins(u64::try_from(super::VERIFY_CLAIM_MINUTES).unwrap());
        assert!(super::run_for(&json!({})) + verification < queue_claim);
        assert!(claim > super::run_for(&json!({})));
    }
}
