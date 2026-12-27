//! Billing's rows: the account per workspace, usage, the prepaid credit in the ledger, the
//! control plane's accruals, and closing a period.

use std::collections::BTreeMap;

use ever_one_billing_api::{Meter, UsageEvent};
use ever_one_core::{Currency, Money, OneError, WorkspaceId};
use ever_one_db::{DbError, PgPool};
use ever_one_ledger::{NewEntry, PlatformEntity, Posting};
use ever_one_payments_api::SubscriptionStatus;
use serde::Serialize;
use serde_json::json;
use sqlx::{PgConnection, Row};
use time::{Date, Duration, Month, OffsetDateTime, UtcOffset};

use crate::control_plane::ControlPlanePrices;
use crate::plans::{Plan, Rates, effective, spend};

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// The first instant of `t`'s month (UTC).
pub(crate) fn month_start(t: OffsetDateTime) -> OffsetDateTime {
    let d = t.to_offset(UtcOffset::UTC).date();
    d.replace_day(1).unwrap_or(d).midnight().assume_utc()
}

/// The first instant of the month after `t`'s (UTC).
pub(crate) fn next_month(t: OffsetDateTime) -> OffsetDateTime {
    let start = month_start(t);
    let d = start.date();
    let (year, month) = if d.month() == Month::December {
        (d.year() + 1, Month::January)
    } else {
        (d.year(), d.month().next())
    };
    Date::from_calendar_date(year, month, 1)
        .map_or(start + Duration::days(31), |d| d.midnight().assume_utc())
}

/// A workspace's billing account.
#[derive(Debug, Clone)]
pub(crate) struct Account {
    pub workspace: WorkspaceId,
    pub provider: Option<String>,
    pub customer: Option<String>,
    pub plan: String,
    pub status: SubscriptionStatus,
    pub period_start: OffsetDateTime,
    pub period_end: OffsetDateTime,
    pub cancel_at_period_end: bool,
    pub cap_minor: i64,
    pub synced_at: Option<OffsetDateTime>,
}

const COLUMNS: &str = "workspace_id, provider, customer_id, subscription_id, plan, status, \
    period_start, period_end, cancel_at_period_end, spend_cap_minor, provider_credit_minor, \
    synced_at";

fn account_of(r: &sqlx::postgres::PgRow) -> Result<Account, OneError> {
    let ws: String = r.try_get("workspace_id").map_err(pg)?;
    let status: String = r.try_get("status").map_err(pg)?;
    Ok(Account {
        workspace: ws
            .parse()
            .map_err(|_| OneError::internal("a billing account with a malformed workspace id"))?,
        provider: r.try_get("provider").map_err(pg)?,
        customer: r.try_get("customer_id").map_err(pg)?,
        plan: r.try_get("plan").map_err(pg)?,
        status: SubscriptionStatus::parse(&status).unwrap_or(SubscriptionStatus::None),
        period_start: r.try_get("period_start").map_err(pg)?,
        period_end: r.try_get("period_end").map_err(pg)?,
        cancel_at_period_end: r.try_get("cancel_at_period_end").map_err(pg)?,
        cap_minor: r.try_get("spend_cap_minor").map_err(pg)?,
        synced_at: r.try_get("synced_at").map_err(pg)?,
    })
}

/// The workspace's account, created on Hobby (R31: no card) on first use.
pub(crate) async fn account(
    pool: &PgPool,
    workspace: WorkspaceId,
    default_cap_minor: i64,
) -> Result<Account, OneError> {
    let now = OffsetDateTime::now_utc();
    sqlx::query(
        "INSERT INTO p_billing.accounts (workspace_id, period_start, period_end, spend_cap_minor)
         VALUES ($1, $2, $3, $4) ON CONFLICT (workspace_id) DO NOTHING",
    )
    .bind(workspace.to_string())
    .bind(month_start(now))
    .bind(next_month(now))
    .bind(default_cap_minor)
    .execute(pool)
    .await
    .map_err(pg)?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_billing.accounts WHERE workspace_id = $1"
    )))
    .bind(workspace.to_string())
    .fetch_one(pool)
    .await
    .map_err(pg)?;
    account_of(&row)
}

/// The workspace's account, locked for this transaction (rolls, settles and closes of one team
/// run one at a time). The account must exist ([`account`] creates it).
pub(crate) async fn account_locked(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<Account, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_billing.accounts WHERE workspace_id = $1 FOR UPDATE"
    )))
    .bind(workspace.to_string())
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    account_of(&row)
}

/// Whether the team was deleted.
pub(crate) async fn deleted(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<bool, OneError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM one_workspaces WHERE id = $1 AND deleted_at IS NOT NULL)",
    )
    .bind(workspace.to_string())
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// Whether a subscription status is live (R35: past due keeps access; R126: the rest is Hobby).
pub(crate) const fn live(status: SubscriptionStatus) -> bool {
    matches!(
        status,
        SubscriptionStatus::Active | SubscriptionStatus::Trialing | SubscriptionStatus::PastDue
    )
}

/// Records one usage row in `conn`'s transaction, once (a repeated id is a no-op; `Ok(true)` when
/// it is new). Billed by the provider only when recorded on a live paid plan within the open
/// period (R31, R126). A deleted team's late usage is not recorded (R37: its final invoice is
/// out), unless `flush`: a close, cancel or deletion is gathering its last time first.
pub(crate) async fn record_tx(
    conn: &mut PgConnection,
    account: &Account,
    catalogue: &[Plan],
    event: &UsageEvent,
    flush: bool,
) -> Result<bool, OneError> {
    if event.quantity <= 0 {
        return Ok(false);
    }
    if !flush && deleted(conn, event.workspace).await? {
        return Ok(false);
    }
    let billable = live(account.status)
        && event.at >= account.period_start
        && effective(catalogue, &account.plan, account.status).is_paid();
    Ok(sqlx::query(
        "INSERT INTO p_billing.usage
             (id, workspace_id, meter, quantity, at, source, detail, billable)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (id) DO NOTHING",
    )
    .bind(&event.id)
    .bind(event.workspace.to_string())
    .bind(event.meter.as_str())
    .bind(event.quantity)
    .bind(event.at)
    .bind(&event.source)
    .bind(&event.detail)
    .bind(billable)
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected()
        == 1)
}

/// Moves a period's control-plane accruals (and the observations settled into them) to the
/// period's new end, when the same period's end changes without a close.
pub(crate) async fn rekey_period(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> Result<(), OneError> {
    let ws = workspace.to_string();
    sqlx::query(
        "UPDATE p_billing.control_plane SET period_end = $3, updated_at = now()
          WHERE workspace_id = $1 AND period_end = $2",
    )
    .bind(&ws)
    .bind(from)
    .bind(to)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    sqlx::query(
        "UPDATE p_billing.node_minutes SET period_end = $3
          WHERE workspace_id = $1 AND period_end = $2",
    )
    .bind(&ws)
    .bind(from)
    .bind(to)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// One cluster's control-plane charge in a period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ClusterCharge {
    /// `cloud:<provider>` (later `k8s:<id>`).
    pub(crate) cluster: String,
    /// Node time under management this period.
    pub(crate) node_minutes: i64,
    /// What it has accrued: the fee, at least the $10 minimum (cents).
    pub(crate) fee_minor: i64,
}

/// The clusters charged in the period ending at `period_end`.
pub(crate) async fn clusters(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    period_end: OffsetDateTime,
) -> Result<Vec<ClusterCharge>, OneError> {
    let rows = sqlx::query(
        "SELECT cluster, node_minutes, accrued_cents FROM p_billing.control_plane
          WHERE workspace_id = $1 AND period_end = $2 ORDER BY cluster",
    )
    .bind(workspace.to_string())
    .bind(period_end)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(ClusterCharge {
                cluster: r.try_get("cluster").map_err(pg)?,
                node_minutes: r.try_get("node_minutes").map_err(pg)?,
                fee_minor: r.try_get("accrued_cents").map_err(pg)?,
            })
        })
        .collect()
}

/// The account a provider's customer belongs to.
pub(crate) async fn account_by_customer(
    pool: &PgPool,
    provider: &str,
    customer: &str,
) -> Result<Option<Account>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_billing.accounts WHERE provider = $1 AND customer_id = $2"
    )))
    .bind(provider)
    .bind(customer)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    row.as_ref().map(account_of).transpose()
}

/// How long after a period's end it is closed: usage dated before the boundary may still be on
/// its way (outbox lag, a retried consumer).
pub(crate) const CLOSE_GRACE: Duration = Duration::minutes(10);

/// Accounts whose period has ended, past the grace (the roll-over job's work list).
pub(crate) async fn ended(pool: &PgPool, limit: i64) -> Result<Vec<Account>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_billing.accounts WHERE period_end <= now() - interval '10 minutes'
          ORDER BY period_end LIMIT $1"
    )))
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter().map(account_of).collect()
}

/// Units used per meter since `from` (and before `to`, when given).
pub(crate) async fn used(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    from: OffsetDateTime,
    to: Option<OffsetDateTime>,
) -> Result<BTreeMap<Meter, i64>, OneError> {
    let rows = sqlx::query(
        "SELECT meter, COALESCE(SUM(quantity), 0)::bigint AS total FROM p_billing.usage
          WHERE workspace_id = $1 AND at >= $2 AND ($3::timestamptz IS NULL OR at < $3)
          GROUP BY meter",
    )
    .bind(workspace.to_string())
    .bind(from)
    .bind(to)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let mut out = BTreeMap::new();
    for r in rows {
        let meter: String = r.try_get("meter").map_err(pg)?;
        let total: i64 = r.try_get("total").map_err(pg)?;
        if let Some(m) = Meter::parse(&meter) {
            out.insert(m, total);
        }
    }
    Ok(out)
}

/// The ledger account holding a workspace's prepaid credit (a liability: we owe it).
pub(crate) fn wallet_key(workspace: WorkspaceId) -> String {
    format!("wallet:{workspace}")
}

/// Prepaid credit left, in cents, as the platform's ledger records it.
pub(crate) async fn ledger_credit(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<i64, OneError> {
    let balance = ever_one_ledger::balance(conn, &wallet_key(workspace)).await?;
    Ok(balance.saturating_neg().max(0))
}

/// Records a top-up in the ledger, once per checkout session (R125: at face value).
pub(crate) async fn post_top_up(
    conn: &mut PgConnection,
    entity: &PlatformEntity,
    rail: &str,
    workspace: WorkspaceId,
    amount: Money,
    session: &str,
) -> Result<(), OneError> {
    let code = Currency::Usd.code();
    let wallet = wallet_key(workspace);
    ever_one_ledger::ensure_account(conn, &wallet, "liability", code).await?;
    ever_one_ledger::ensure_account(conn, "rail:funds", "asset", code).await?;
    let entry = NewEntry::new(
        "credit.topped_up",
        entity.clone(),
        vec![
            Posting::debit("rail:funds", amount),
            Posting::credit(wallet, amount)?,
        ],
    )
    .with_reference(session)
    .via_rail(ever_one_ledger::Rail::new(rail)?);
    ever_one_ledger::post(conn, &entry).await?;
    Ok(())
}

/// What priced a period: the rates, the plan's builder rate and the control plane's prices, kept
/// with the closed period so every credit draw can be explained later (spec 013).
pub(crate) fn rates_snapshot(
    plan: &Plan,
    rates: &Rates,
    prices: &ControlPlanePrices,
) -> serde_json::Value {
    json!({
        "rates": rates,
        "builder_hour_micro_usd": plan.builder_hour_micro_usd,
        "control_plane": prices,
    })
}

/// Closes `[account.period_start, end)`: records what was spent (with its lines and the rates
/// that priced them) and draws prepaid credit for it. Idempotent per period. Returns the draw
/// (cents) and its reference the first time, so a paid plan's draw can become invoice credit at
/// the provider.
pub(crate) async fn close_period(
    conn: &mut PgConnection,
    entity: &PlatformEntity,
    catalogue: &[Plan],
    rates: &Rates,
    prices: &ControlPlanePrices,
    account: &Account,
    end: OffsetDateTime,
) -> Result<Option<(i64, String)>, OneError> {
    if end <= account.period_start {
        return Ok(None);
    }
    let used = used(conn, account.workspace, account.period_start, Some(end)).await?;
    let plan = effective(catalogue, &account.plan, account.status);
    let (lines, spent) = spend(plan, rates, &used);
    let credit = ledger_credit(conn, account.workspace).await?;
    let draw = spent.min(credit).max(0);
    let paid = plan.is_paid() && live(account.status);
    let lines = serde_json::to_value(&lines).map_err(|e| OneError::internal(e.to_string()))?;
    let inserted = sqlx::query(
        "INSERT INTO p_billing.periods
             (workspace_id, period_start, period_end, plan, spent_minor, credit_drawn_minor, paid,
              lines, rates)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT DO NOTHING",
    )
    .bind(account.workspace.to_string())
    .bind(account.period_start)
    .bind(end)
    .bind(&plan.key)
    .bind(spent)
    .bind(draw)
    .bind(paid)
    .bind(lines)
    .bind(rates_snapshot(plan, rates, prices))
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected()
        == 1;
    let reference = format!(
        "{}:{}",
        account.workspace,
        account.period_start.unix_timestamp()
    );
    if inserted && draw > 0 {
        let code = Currency::Usd.code();
        let wallet = wallet_key(account.workspace);
        let amount = Money::from_minor(draw, Currency::Usd);
        ever_one_ledger::ensure_account(conn, "revenue:usage", "revenue", code).await?;
        let entry = NewEntry::new(
            "credit.drawn",
            entity.clone(),
            vec![
                Posting::debit(wallet, amount),
                Posting::credit("revenue:usage", amount)?,
            ],
        )
        .with_reference(reference.clone());
        ever_one_ledger::post(conn, &entry).await?;
    }
    Ok(inserted.then_some((draw, reference)))
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    #[test]
    fn months_roll_over_years() {
        let t = datetime!(2026-12-15 13:00 UTC);
        assert_eq!(super::month_start(t), datetime!(2026-12-01 0:00 UTC));
        assert_eq!(super::next_month(t), datetime!(2027-01-01 0:00 UTC));
        assert_eq!(
            super::next_month(datetime!(2026-01-31 23:59 UTC)),
            datetime!(2026-02-01 0:00 UTC)
        );
    }
}
