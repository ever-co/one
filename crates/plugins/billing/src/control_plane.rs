//! The BYO control-plane charge (spec 013 §3.7; spec 001 D18; rule R123): $3 per node
//! per month, metered per hour each node is under management (a 730-hour month), with a $10
//! minimum per cluster per billing period.
//!
//! Compute reports node time (`compute.byo_node_minutes`, per connected-cloud server) and cluster
//! presence (`compute.cluster_managed`, hourly while a cloud is connected). Each observation is
//! kept once by its id, then **settled**: per cluster and provider period, billing accrues the
//! difference between the fee on the period's node time so far and what it already charged, as
//! `control_plane_cents` usage. The deltas always sum to the fee of the period total, the minimum is
//! charged at the cluster's first presence in a period, and nothing is charged at close, so nothing
//! races the provider's invoice.
//!
//! Node time is dated by the span it covers. An observation never opens a cluster's period (and
//! its minimum) for time from before that period began, and nothing settles while the plan is not
//! a live paid one with BYO clouds: such observations expire unbilled, so a lapse, a cancel or a
//! straggler from a closed period never charges a minimum nobody owes.

use async_trait::async_trait;
use ever_one_billing_api::{Meter, UsageEvent};
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_plugin_api::{EventConsumer, JobHandler, JobOutcome};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::Row;
use time::OffsetDateTime;

use crate::{Deps, notice, pg, plans, store};

/// The settle job.
pub(crate) const SETTLE_JOB: &str = "billing.settle_control_plane";
/// Observations settled per team per pass (a flush repeats until none is left).
pub(crate) const SETTLE_LIMIT: usize = 1_000;

/// The control plane's prices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct ControlPlanePrices {
    /// Per node per month, in cents ($3, the same as a BYO server).
    pub(crate) node_month_minor: i64,
    /// Hours in a billing month (730 = 8,760 / 12).
    pub(crate) hours_per_month: i64,
    /// The minimum per cluster per billing period, in cents ($10).
    pub(crate) cluster_minimum_minor: i64,
}

impl Default for ControlPlanePrices {
    fn default() -> Self {
        Self {
            node_month_minor: 300,
            hours_per_month: 730,
            cluster_minimum_minor: 1_000,
        }
    }
}

/// The fee on node-minutes: `max(round_half_up(m × 300 / 43,800), 1,000)`,
/// that is `max(round(node-hours × 300 / 730), 1000)` with node-hours = node-minutes / 60. Exact
/// integer arithmetic; the minimum applies at zero node time (a connected cluster still uses the
/// control plane).
pub(crate) fn fee_cents(node_minutes: i64, p: &ControlPlanePrices) -> i64 {
    let per = i128::from(p.hours_per_month.max(1)) * 60;
    let fee =
        (i128::from(node_minutes.max(0)) * i128::from(p.node_month_minor.max(0)) + per / 2) / per;
    i64::try_from(fee)
        .unwrap_or(i64::MAX)
        .max(p.cluster_minimum_minor)
}

/// One observation settled onto a cluster's period: the new node-minute total, the fee the period
/// has reached, and the cents to record now (never negative: an accrued fee never falls).
pub(crate) fn accrue(
    node_minutes: i64,
    accrued_cents: i64,
    minutes: i64,
    p: &ControlPlanePrices,
) -> (i64, i64, i64) {
    let total = node_minutes.saturating_add(minutes.max(0));
    let target = fee_cents(total, p).max(accrued_cents);
    (total, target, target.saturating_sub(accrued_cents))
}

/// The cluster key a compute event names (`cloud:<provider>`, later `k8s:<id>`).
fn valid_cluster(cluster: &str) -> bool {
    let Some((kind, id)) = cluster.split_once(':') else {
        return false;
    };
    matches!(kind, "cloud" | "k8s")
        && !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Node time and cluster presence from compute, kept once each and settled (R123).
pub(crate) struct ControlPlane(pub(crate) Deps);

#[async_trait]
impl EventConsumer for ControlPlane {
    fn name(&self) -> &'static str {
        "billing.control_plane"
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(
            event_type,
            "compute.byo_node_minutes" | "compute.cluster_managed"
        )
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let d = &event.data;
        let text = |k: &str| d.get(k).and_then(Value::as_str).map(str::to_owned);
        let (Some(id), Some(workspace)) = (
            text("id"),
            text("workspace_id").and_then(|w| w.parse::<WorkspaceId>().ok()),
        ) else {
            return Ok(());
        };
        let cluster = text("cluster").unwrap_or_default();
        if !valid_cluster(&cluster) {
            return Err(OneError::invalid(format!(
                "`{}` names no cluster (spec 013)",
                event.event_type.as_str()
            )));
        }
        // A presence report carries no node time, and is dated when compute saw the cloud
        // connected. Node time is dated by the span it covers (`since`..`until`, unix seconds).
        let stamp = |k: &str| {
            d.get(k)
                .and_then(Value::as_i64)
                .and_then(|t| OffsetDateTime::from_unix_timestamp(t).ok())
        };
        let (minutes, at, since) = if event.event_type.as_str() == "compute.cluster_managed" {
            (0, event.ts, event.ts)
        } else {
            let at = stamp("until").unwrap_or(event.ts);
            (
                d.get("minutes").and_then(Value::as_i64).unwrap_or(0).max(0),
                at,
                stamp("since").unwrap_or(at).min(at),
            )
        };
        let fresh = sqlx::query(
            "INSERT INTO p_billing.node_minutes (id, workspace_id, cluster, server_id, minutes, at, since)
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (id) DO NOTHING",
        )
        .bind(&id)
        .bind(workspace.to_string())
        .bind(&cluster)
        .bind(text("server_id"))
        .bind(minutes)
        .bind(at)
        .bind(since)
        .execute(&self.0.pool)
        .await
        .map_err(pg)?
        .rows_affected()
            == 1;
        if fresh && let Err(e) = settle(&self.0, workspace, false).await {
            // Kept: the settle job picks it up.
            tracing::warn!(%workspace, error = %e, "billing: control-plane settle deferred");
        }
        Ok(())
    }
}

/// Settles a team's pending node time and presence onto its open period (one transaction, under
/// the account's lock). Observations stamped at or after the period's end wait for the renewal;
/// ones still pending after two days (a subscription that ended with no renewal) expire unbilled.
/// `flush` is a close, a cancel or a team deletion: a deleted team's last time still reaches its
/// final invoice. Returns how many observations settled.
pub(crate) async fn settle(
    deps: &Deps,
    workspace: WorkspaceId,
    flush: bool,
) -> Result<usize, OneError> {
    let ws = workspace.to_string();
    // Created on first use, outside the transaction.
    deps.account(workspace).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let account = store::account_locked(&mut tx, workspace).await?;
    if !flush && store::deleted(&mut tx, workspace).await? {
        sqlx::query(
            "UPDATE p_billing.node_minutes SET state = 'expired'
              WHERE workspace_id = $1 AND state = 'pending'",
        )
        .bind(&ws)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        tx.commit().await.map_err(pg)?;
        return Ok(0);
    }
    let pending = sqlx::query(
        "SELECT id, cluster, minutes, at, COALESCE(since, at) AS since FROM p_billing.node_minutes
          WHERE workspace_id = $1 AND state = 'pending' AND at < $2
          ORDER BY at, id LIMIT $3 FOR UPDATE",
    )
    .bind(&ws)
    .bind(account.period_end)
    .bind(i64::try_from(SETTLE_LIMIT).unwrap_or(i64::MAX))
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    let mut recorded = false;
    for row in &pending {
        let observation = Observation {
            id: row.try_get("id").map_err(pg)?,
            cluster: row.try_get("cluster").map_err(pg)?,
            minutes: row.try_get("minutes").map_err(pg)?,
            at: row.try_get("at").map_err(pg)?,
            since: row.try_get("since").map_err(pg)?,
        };
        recorded |= settle_one(deps, &mut tx, &account, &observation).await?;
    }
    sqlx::query(
        "UPDATE p_billing.node_minutes SET state = 'expired'
          WHERE workspace_id = $1 AND state = 'pending' AND at < now() - interval '2 days'",
    )
    .bind(&ws)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    if recorded {
        notice(deps, workspace).await?;
    }
    Ok(pending.len())
}

/// One pending observation.
struct Observation {
    id: String,
    cluster: String,
    minutes: i64,
    /// The end of the node time it covers (presence: when it was seen).
    at: OffsetDateTime,
    /// The start of that node time.
    since: OffsetDateTime,
}

/// Whether the account's period charges for BYO clouds at all: a live subscription on a paid plan
/// that has `byo_clouds`. Anything else (a lapse to Hobby, a cancel, a plan without clouds) never
/// accrues a control-plane charge, so no non-billable charge can reach the spend or a credit draw.
fn charges_clouds(deps: &Deps, account: &store::Account) -> bool {
    let plan = plans::effective(deps.catalogue(), &account.plan, account.status);
    store::live(account.status) && plan.is_paid() && plan.has("byo_clouds")
}

/// Marks an observation expired: it is never billed.
async fn expire(tx: &mut sqlx::PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query("UPDATE p_billing.node_minutes SET state = 'expired' WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Settles one observation onto its cluster's accrual for the account's open period: records the
/// fee's growth (if any) and marks it settled. An observation the period does not charge for
/// expires instead: the plan does not bill clouds, or it covers time from before the period began
/// and the cluster has no accrual in this period yet (a closed period's straggler never opens a new
/// minimum; one from before an in-period plan split lands in the accrual that split kept).
/// `Ok(true)` when a usage row was recorded.
async fn settle_one(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    account: &store::Account,
    o: &Observation,
) -> Result<bool, OneError> {
    let ws = account.workspace.to_string();
    let period_end = account.period_end;
    if !charges_clouds(deps, account) {
        expire(tx, &o.id).await?;
        return Ok(false);
    }
    let opened = o.since >= account.period_start;
    if opened {
        sqlx::query(
            "INSERT INTO p_billing.control_plane (workspace_id, cluster, period_end)
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(&ws)
        .bind(&o.cluster)
        .bind(period_end)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    }
    let Some(guard) = sqlx::query(
        "SELECT node_minutes, accrued_cents FROM p_billing.control_plane
          WHERE workspace_id = $1 AND cluster = $2 AND period_end = $3 FOR UPDATE",
    )
    .bind(&ws)
    .bind(&o.cluster)
    .bind(period_end)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    else {
        expire(tx, &o.id).await?;
        return Ok(false);
    };
    let so_far: i64 = guard.try_get("node_minutes").map_err(pg)?;
    let accrued: i64 = guard.try_get("accrued_cents").map_err(pg)?;
    let (total, target, delta) = accrue(so_far, accrued, o.minutes, &deps.settings.control_plane);
    let mut recorded = false;
    if delta > 0 {
        let event = UsageEvent {
            // The period's end to the microsecond: two periods never share an accrual's ids,
            // even when their ends fall in the same second.
            id: format!(
                "control-plane:{ws}:{}:{}:{target}",
                o.cluster,
                period_end.unix_timestamp_nanos() / 1_000
            ),
            workspace: account.workspace,
            meter: Meter::ControlPlaneCents,
            quantity: delta,
            // A row from before a plan split still lands in the open split.
            at: o.at.max(account.period_start),
            source: "compute".into(),
            detail: Some(o.cluster.clone()),
        };
        recorded = store::record_tx(&mut *tx, account, deps.catalogue(), &event, true).await?;
    }
    sqlx::query(
        "UPDATE p_billing.control_plane
            SET node_minutes = $4, accrued_cents = $5, updated_at = now()
          WHERE workspace_id = $1 AND cluster = $2 AND period_end = $3",
    )
    .bind(&ws)
    .bind(&o.cluster)
    .bind(period_end)
    .bind(total)
    .bind(target)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    sqlx::query(
        "UPDATE p_billing.node_minutes SET state = 'settled', period_end = $2 WHERE id = $1",
    )
    .bind(&o.id)
    .bind(period_end)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(recorded)
}

/// Settles a team's pending observations to the last one (a close, a cancel, a deletion).
pub(crate) async fn settle_fully(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    while settle(deps, workspace, true).await? >= SETTLE_LIMIT {}
    Ok(())
}

/// Settles every team with pending observations (one team's failure never holds up another's).
pub(crate) async fn settle_all(deps: &Deps) -> Result<usize, OneError> {
    let teams: Vec<String> = sqlx::query(
        "SELECT DISTINCT workspace_id FROM p_billing.node_minutes WHERE state = 'pending' LIMIT 200",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?
    .iter()
    .filter_map(|r| r.try_get("workspace_id").ok())
    .collect();
    let mut settled = 0;
    for ws in teams {
        let Ok(workspace) = ws.parse::<WorkspaceId>() else {
            continue;
        };
        match settle(deps, workspace, false).await {
            Ok(n) => settled += n,
            Err(e) => {
                tracing::warn!(%workspace, error = %e, "billing: control plane not settled yet");
            }
        }
    }
    Ok(settled)
}

/// The job that settles what arrived while a team's settle was deferred, or after a renewal.
pub(crate) struct Settle(pub(crate) Deps);

#[async_trait]
impl JobHandler for Settle {
    fn kind(&self) -> &'static str {
        SETTLE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match settle_all(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ControlPlanePrices, accrue, fee_cents, valid_cluster};

    #[test]
    fn the_control_plane_fee_matches_labs() {
        let p = ControlPlanePrices::default();
        for (node_minutes, cents) in [
            (438_000, 3_000),
            (131_400, 1_000),
            (0, 1_000),
            (219_000, 1_500),
            (300_000, 2_055),
            (730_020, 5_000),
            (6_000, 1_000),
        ] {
            assert_eq!(
                fee_cents(node_minutes, &p),
                cents,
                "{node_minutes} node-minutes"
            );
        }
        assert_eq!(fee_cents(-5, &p), 1_000, "never below the minimum");
    }

    #[test]
    fn the_minimum_applies_once_per_cluster_and_the_fee_never_falls() {
        let p = ControlPlanePrices::default();
        assert_eq!(fee_cents(146_072, &p), 1_000);
        assert_eq!(fee_cents(146_073, &p), 1_001);
        let mut last = 0;
        for m in (0..1_000_000).step_by(997) {
            let fee = fee_cents(m, &p);
            assert!(fee >= last, "monotonic at {m}");
            assert!(fee >= 1_000);
            last = fee;
        }
        // Three nodes all month: one cluster, one minimum — never one per node.
        assert_eq!(fee_cents(3 * 43_800, &p), 1_000);
        // Ten nodes all month: $30.
        assert_eq!(fee_cents(10 * 43_800, &p), 3_000);
        assert!(valid_cluster("cloud:digitalocean") && valid_cluster("k8s:clu_1"));
        assert!(
            !valid_cluster("digitalocean") && !valid_cluster("cloud:") && !valid_cluster("x:y")
        );
    }

    #[test]
    fn deltas_sum_to_the_period_fee_in_any_order() {
        let p = ControlPlanePrices::default();
        // A deterministic sweep: observations of varied sizes (presence is 0), in many orders.
        let mut seed: u64 = 0x5eed;
        for _ in 0..500 {
            let mut observations = Vec::new();
            for _ in 0..=(seed % 12) {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let size = i64::try_from((seed >> 33) % 120_000).unwrap();
                observations.push(if seed.is_multiple_of(5) { 0 } else { size });
            }
            let total: i64 = observations.iter().sum();
            for rotation in 0..observations.len() {
                observations.rotate_left(rotation);
                let (mut so_far, mut accrued, mut recorded) = (0, 0, 0);
                for m in &observations {
                    let (t, target, delta) = accrue(so_far, accrued, *m, &p);
                    assert!(delta >= 0);
                    (so_far, accrued, recorded) = (t, target, recorded + delta);
                }
                assert_eq!(so_far, total);
                assert_eq!(recorded, fee_cents(total, &p), "{observations:?}");
            }
        }
    }
}
