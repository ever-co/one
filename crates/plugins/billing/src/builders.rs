//! Builder time (spec 013 §3.6; spec 001 D18; rule R30): builders pay $0.10 per active
//! hour on Pro and Enterprise, metered per minute, with no cap. Viewers are free.
//!
//! - **Activity.** The app posts a heartbeat once a minute while a builder's tab is visible and
//!   they interacted in the last five minutes (`POST /v1/billing/activity`). Only browser sessions
//!   count. Each heartbeat keeps at most one row per team, account and database-clock minute, so
//!   tabs, devices, retries and replicas collapse into it.
//! - **Roll-up.** A job turns closed minutes into one `builder_seconds` usage row per team per
//!   five-minute window (60 × builder-minutes), dated by its last minute. A window never crosses
//!   the period's end: later minutes wait for the renewal. Nothing is billed on a plan whose
//!   builder rate is 0 (Hobby), while the team is paused (R34), or for a deleted team.
//! - The minutes keep who was active (for billing only) and are pruned 90 days after roll-up.

use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ever_one_billing_api::{Meter, Standing, UsageEvent};
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_tenancy::roles::is_builder;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use time::{Duration, OffsetDateTime};

use crate::{Deps, notice, pg, plans, store, view};

/// The roll-up job.
pub(crate) const ROLL_JOB: &str = "billing.builder_time";
/// A builder window, in seconds.
const WINDOW_SECS: i64 = 300;
/// Buckets rolled per team per pass (a flush repeats until none is left).
const ROLL_LIMIT: i64 = 10_000;

#[derive(Debug, Deserialize)]
pub(crate) struct Activity {
    /// The team the tab shows; a heartbeat for any other team than the session's active one is
    /// stale and records nothing.
    workspace_id: String,
}

/// One insert per session, team and minute per process (the primary key is the real dedupe).
static THROTTLE: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(Mutex::default);

fn throttled(key: String, now: OffsetDateTime) -> bool {
    let minute = now.unix_timestamp().div_euclid(60);
    let mut seen = THROTTLE.lock().unwrap_or_else(PoisonError::into_inner);
    if seen.len() > 50_000 {
        seen.retain(|_, m| *m >= minute - 2);
    }
    seen.insert(key, minute) == Some(minute)
}

fn answer(recorded: bool, reason: Option<&str>) -> Response {
    Json(match reason {
        Some(reason) => json!({ "recorded": recorded, "reason": reason }),
        None => json!({ "recorded": recorded }),
    })
    .into_response()
}

/// `POST /v1/billing/activity`: one active minute of a builder in the session's active team.
/// API keys (the CLI, MCP, CI), the assistant and the platform never count. Membership is the only
/// requirement: no permission a custom role could leave out (`billing:read`) can switch builder
/// billing off. Storage failures are logged and answered `recorded: false`: the heartbeat never
/// fails the app.
pub(crate) async fn activity(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Activity>,
) -> ApiResult<Response> {
    let Principal::Account {
        session,
        account: person,
    } = &p
    else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let workspace = ever_one_tenancy::active_workspace(&deps.pool, &p).await?;
    if body.workspace_id != workspace.to_string() {
        return Ok(answer(false, Some("stale_team")));
    }
    let Some(granted) = deps.tenancy.effective_permissions(&p, workspace).await? else {
        return Err(OneError::not_found("workspace").into());
    };
    // Spec 044 / H23 decision 11: a role binding beyond reads makes a builder too (a `guest`
    // with a `developer` binding).
    if !is_builder(&granted)
        && !deps
            .tenancy
            .builds_through_bindings(workspace, *person)
            .await?
    {
        return Ok(answer(false, Some("viewer")));
    }
    let a = Activated {
        account: *person,
        workspace,
    };
    let account = match deps.account(a.workspace).await {
        Ok(account) => account,
        Err(e) => {
            tracing::warn!(workspace = %a.workspace, error = %e, "billing: heartbeat not recorded");
            return Ok(answer(false, None));
        }
    };
    if plans::effective(deps.catalogue(), &account.plan, account.status).builder_hour_micro_usd <= 0
    {
        return Ok(answer(false, Some("free_plan")));
    }
    if throttled(
        format!("{session}:{}", a.workspace),
        OffsetDateTime::now_utc(),
    ) {
        return Ok(answer(true, None));
    }
    let stored = sqlx::query(
        "INSERT INTO p_billing.builder_minutes (workspace_id, account_id, minute)
         VALUES ($1, $2, date_trunc('minute', now())) ON CONFLICT DO NOTHING",
    )
    .bind(a.workspace.to_string())
    .bind(a.account.to_string())
    .execute(&deps.pool)
    .await;
    Ok(match stored {
        Ok(_) => answer(true, None),
        Err(e) => {
            tracing::warn!(workspace = %a.workspace, error = %e, "billing: heartbeat not recorded");
            answer(false, None)
        }
    })
}

/// The builder and team a heartbeat is for, once checked.
struct Activated {
    account: ever_one_core::AccountId,
    workspace: WorkspaceId,
}

/// A builder minute waiting to roll: the builder and the minute.
pub(crate) type Bucket = (String, OffsetDateTime);

/// One window's minutes in a roll: the window's start, its last minute (the usage row's date) and
/// the buckets it bills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Batch {
    pub(crate) start: OffsetDateTime,
    pub(crate) last: OffsetDateTime,
    pub(crate) buckets: Vec<Bucket>,
}

/// The five-minute window `minute` falls in (aligned like `date_bin('5 minutes', …, 2000-01-01)`).
fn window_of(minute: OffsetDateTime) -> OffsetDateTime {
    let t = minute.unix_timestamp();
    OffsetDateTime::from_unix_timestamp(t - t.rem_euclid(WINDOW_SECS)).unwrap_or(minute)
}

/// Groups buckets into windows. Minutes at or after `period_end` are left out: they roll after
/// the renewal, so a window never crosses a period's end.
pub(crate) fn batches(buckets: &[Bucket], period_end: OffsetDateTime) -> Vec<Batch> {
    let mut windows: BTreeMap<OffsetDateTime, Batch> = BTreeMap::new();
    for (account, minute) in buckets {
        if *minute >= period_end {
            continue;
        }
        let start = window_of(*minute);
        let batch = windows.entry(start).or_insert_with(|| Batch {
            start,
            last: *minute,
            buckets: Vec::new(),
        });
        batch.last = batch.last.max(*minute);
        batch.buckets.push((account.clone(), *minute));
    }
    windows.into_values().collect()
}

/// A window's usage id: `builder:<ws>:<window>`, or `…:<k>` for its k-th later batch (a flush
/// before a close can bill part of a window early).
pub(crate) fn window_id(workspace: WorkspaceId, start: OffsetDateTime, earlier: i64) -> String {
    let base = format!("builder:{workspace}:{}", start.unix_timestamp());
    if earlier > 0 {
        format!("{base}:{earlier}")
    } else {
        base
    }
}

/// Why a team's minutes are not billed (`None`: bill them).
fn skip_reason(v: &crate::View, deleted: bool, flush: bool) -> Option<&'static str> {
    if deleted && !flush {
        Some("deleted")
    } else if v.plan.builder_hour_micro_usd <= 0 {
        Some("free_plan")
    } else if matches!(
        v.position.standing,
        Standing::PausedByCap | Standing::TrialPaused
    ) {
        Some("paused")
    } else {
        None
    }
}

/// Rolls builder minutes into usage: every team's closed windows (`only = None`, the job), or one
/// team's minutes up to now before a close, a cancel or a deletion (`Some`). Returns the buckets
/// rolled.
pub(crate) async fn roll(deps: &Deps, only: Option<WorkspaceId>) -> Result<usize, OneError> {
    // Only teams with a minute that can roll now (before its period's end): one whose period is
    // stuck in the past keeps its minutes waiting without crowding out every other team.
    let teams: Vec<WorkspaceId> = match only {
        Some(ws) => vec![ws],
        None => sqlx::query(
            "SELECT b.workspace_id FROM p_billing.builder_minutes b
               JOIN p_billing.accounts a ON a.workspace_id = b.workspace_id
              WHERE b.rolled_at IS NULL AND b.minute < a.period_end
                AND b.minute < date_bin('5 minutes', now() - interval '1 minute',
                                        TIMESTAMPTZ '2000-01-01')
              GROUP BY b.workspace_id ORDER BY min(b.minute) LIMIT 500",
        )
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?
        .iter()
        .filter_map(|r| r.try_get::<String, _>("workspace_id").ok())
        .filter_map(|w| w.parse().ok())
        .collect(),
    };
    let mut rolled = 0;
    for ws in teams {
        match roll_team(deps, ws, only.is_some()).await {
            Ok(n) => rolled += n,
            // A flush failure leaves the period open, so the close retries.
            Err(e) if only.is_some() => return Err(e),
            Err(e) => {
                tracing::warn!(workspace = %ws, error = %e, "billing: builder time not rolled yet");
            }
        }
    }
    if only.is_none() {
        sqlx::query(
            "DELETE FROM p_billing.builder_minutes WHERE rolled_at < now() - interval '90 days'",
        )
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    }
    Ok(rolled)
}

async fn roll_team(deps: &Deps, workspace: WorkspaceId, flush: bool) -> Result<usize, OneError> {
    let ws = workspace.to_string();
    // Read before the transaction: the view takes connections of its own.
    let v = view(deps, workspace).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // Serialises concurrent rolls and flushes of this team.
    let account = store::account_locked(&mut tx, workspace).await?;
    let deleted = store::deleted(&mut tx, workspace).await?;
    let rows = sqlx::query(
        "SELECT account_id, minute FROM p_billing.builder_minutes
          WHERE workspace_id = $1 AND rolled_at IS NULL
            AND CASE WHEN $2 THEN minute <= date_trunc('minute', now())
                     ELSE minute < date_bin('5 minutes', now() - interval '1 minute',
                                            TIMESTAMPTZ '2000-01-01') END
          ORDER BY minute, account_id LIMIT $3 FOR UPDATE SKIP LOCKED",
    )
    .bind(&ws)
    .bind(flush)
    .bind(ROLL_LIMIT)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    let mut buckets: Vec<Bucket> = Vec::with_capacity(rows.len());
    for r in &rows {
        buckets.push((
            r.try_get("account_id").map_err(pg)?,
            r.try_get("minute").map_err(pg)?,
        ));
    }
    if buckets.is_empty() {
        tx.commit().await.map_err(pg)?;
        return Ok(0);
    }
    if let Some(reason) = skip_reason(&v, deleted, flush) {
        mark(&mut tx, &ws, &buckets, None, Some(reason)).await?;
        tx.commit().await.map_err(pg)?;
        return Ok(buckets.len());
    }
    let mut rolled = 0;
    let mut recorded = false;
    for batch in batches(&buckets, account.period_end) {
        let earlier: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT usage_id) FROM p_billing.builder_minutes
              WHERE workspace_id = $1 AND minute >= $2 AND minute < $3 AND usage_id IS NOT NULL",
        )
        .bind(&ws)
        .bind(batch.start)
        .bind(batch.start + Duration::seconds(WINDOW_SECS))
        .fetch_one(&mut *tx)
        .await
        .map_err(pg)?;
        let id = window_id(workspace, batch.start, earlier);
        let minutes = i64::try_from(batch.buckets.len()).unwrap_or(i64::MAX);
        let event = UsageEvent {
            id: id.clone(),
            workspace,
            meter: Meter::BuilderSeconds,
            quantity: minutes.saturating_mul(60),
            at: batch.last,
            source: "builder".into(),
            // Per-person attribution stays in the minutes: every member reads usage.
            detail: None,
        };
        recorded |= store::record_tx(&mut tx, &account, deps.catalogue(), &event, flush).await?;
        mark(&mut tx, &ws, &batch.buckets, Some(&id), None).await?;
        rolled += batch.buckets.len();
    }
    tx.commit().await.map_err(pg)?;
    if recorded {
        notice(deps, workspace).await?;
    }
    Ok(rolled)
}

/// Rolls a team's builder minutes to the last one (a close, a cancel, a deletion).
pub(crate) async fn roll_fully(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    while roll_team(deps, workspace, true).await? >= usize::try_from(ROLL_LIMIT).unwrap_or(0) {}
    Ok(())
}

/// Marks exactly these buckets rolled: billed by `usage_id`, or skipped for `reason`.
async fn mark(
    tx: &mut sqlx::PgConnection,
    ws: &str,
    buckets: &[Bucket],
    usage_id: Option<&str>,
    reason: Option<&str>,
) -> Result<(), OneError> {
    let accounts: Vec<String> = buckets.iter().map(|(a, _)| a.clone()).collect();
    let minutes: Vec<OffsetDateTime> = buckets.iter().map(|(_, m)| *m).collect();
    sqlx::query(
        "UPDATE p_billing.builder_minutes b
            SET rolled_at = now(), usage_id = $4, skipped = $5
           FROM unnest($2::text[], $3::timestamptz[]) AS k(account_id, minute)
          WHERE b.workspace_id = $1 AND b.account_id = k.account_id AND b.minute = k.minute",
    )
    .bind(ws)
    .bind(&accounts)
    .bind(&minutes)
    .bind(usage_id)
    .bind(reason)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The roll-up job: closed windows of every team, then the 90-day prune.
pub(crate) struct Roll(pub(crate) Deps);

#[async_trait]
impl JobHandler for Roll {
    fn kind(&self) -> &'static str {
        ROLL_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match roll(&self.0, None).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use time::macros::datetime;

    use super::{batches, throttled, window_id};

    #[test]
    fn windows_never_cross_a_period_end() {
        let end = datetime!(2026-11-01 12:02 UTC);
        let buckets = vec![
            ("a".to_owned(), datetime!(2026-11-01 11:58 UTC)),
            ("a".to_owned(), datetime!(2026-11-01 12:00 UTC)),
            ("b".to_owned(), datetime!(2026-11-01 12:01 UTC)),
            // At and after the end: they wait for the renewal.
            ("a".to_owned(), datetime!(2026-11-01 12:02 UTC)),
            ("b".to_owned(), datetime!(2026-11-01 12:04 UTC)),
        ];
        let out = batches(&buckets, end);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].start, datetime!(2026-11-01 11:55 UTC));
        assert_eq!(out[0].buckets.len(), 1);
        assert_eq!(out[1].start, datetime!(2026-11-01 12:00 UTC));
        assert_eq!(out[1].buckets.len(), 2);
        assert_eq!(
            out[1].last,
            datetime!(2026-11-01 12:01 UTC),
            "dated by its last minute, before the end"
        );
        assert!(out.iter().all(|b| b.last < end));
    }

    #[test]
    fn a_second_batch_in_a_window_gets_its_own_id() {
        let ws = WorkspaceId::new();
        let start = datetime!(2026-11-01 12:00 UTC);
        let first = window_id(ws, start, 0);
        assert_eq!(first, format!("builder:{ws}:{}", start.unix_timestamp()));
        let second = window_id(ws, start, 1);
        assert_eq!(second, format!("{first}:1"));
        assert_ne!(window_id(ws, start, 2), second);
        // One insert per session, team and minute in a process.
        let now = datetime!(2026-11-01 12:00:10 UTC);
        let key = format!("s-{ws}");
        assert!(!throttled(key.clone(), now));
        assert!(throttled(key.clone(), now + time::Duration::seconds(30)));
        assert!(!throttled(key, now + time::Duration::seconds(60)));
    }
}
