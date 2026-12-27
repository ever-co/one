//! Budgets per working hour and spend caps (IG §4.3–§4.5; spec 017 decisions 13–18).

use rust_decimal::Decimal;
use serde_json::json;
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

use crate::store::{self, Context};
use crate::usage::Tokens;

/// `X-Ever-Budget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    /// Below `warn_ratio`.
    Ok,
    /// At or above `warn_ratio`.
    Soft,
    /// At or above the limit.
    Exhausted,
}

impl Level {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Soft => "soft",
            Self::Exhausted => "exhausted",
        }
    }
}

/// What the budget allows for the next call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Allowance {
    /// Any model; the level for the header.
    Open(Level),
    /// Past the limit under `downgrade_class`: `cheap` models only.
    CheapOnly,
    /// Refused: `429 budget_exhausted`.
    Stop,
}

/// The bucket of a call (decision 13): the caller's `hour_bucket` of a fresh `working` transition,
/// else the UTC clock hour.
pub(crate) fn bucket(
    now: OffsetDateTime,
    activity: Option<&(String, OffsetDateTime, String)>,
) -> String {
    match activity {
        Some((state, at, bucket))
            if state == "working" && now - *at < time::Duration::hours(1) && !bucket.is_empty() =>
        {
            bucket.clone()
        }
        _ => clock_hour(now),
    }
}

/// `YYYY-MM-DDTHH` (UTC).
pub(crate) fn clock_hour(now: OffsetDateTime) -> String {
    let t = now.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour()
    )
}

/// Seconds to the next clock hour (`Retry-After`).
pub(crate) fn to_next_hour(now: OffsetDateTime) -> u64 {
    let into = u64::from(now.minute()) * 60 + u64::from(now.second());
    3600 - into.min(3599)
}

/// The decision for a bucket that has spent `used` of `limit` (decision 15).
pub(crate) fn assess(
    used: Decimal,
    limit: Decimal,
    warn_ratio: Decimal,
    on_exhausted: &str,
) -> Allowance {
    if limit <= Decimal::ZERO {
        return Allowance::Stop;
    }
    if used < limit {
        return Allowance::Open(if used >= limit * warn_ratio {
            Level::Soft
        } else {
            Level::Ok
        });
    }
    let backstop = limit * Decimal::TWO;
    match on_exhausted {
        "downgrade_class" if used < backstop => Allowance::CheapOnly,
        "continue" if used < backstop => Allowance::Open(Level::Exhausted),
        _ => Allowance::Stop,
    }
}

/// One cap counter and its limit (decision 17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cap {
    /// `""` for the global cap.
    pub(crate) caller: String,
    /// The counter's scope.
    pub(crate) scope: &'static str,
    /// What the 429 names: `global`, `tenant`, `client`, `group`, `instance`.
    pub(crate) name: &'static str,
    pub(crate) scope_id: String,
    pub(crate) period: String,
    pub(crate) limit: Option<Decimal>,
}

/// The caps a call of this instance counts against, with the limits in force.
pub(crate) fn caps(ctx: &Context, global: Option<Decimal>, now: OffsetDateTime) -> Vec<Cap> {
    let t = now.to_offset(time::UtcOffset::UTC);
    let day = format!("{:04}-{:02}-{:02}", t.year(), u8::from(t.month()), t.day());
    let month = format!("{:04}-{:02}", t.year(), u8::from(t.month()));
    let i = &ctx.inst;
    let mut out = vec![
        Cap {
            caller: String::new(),
            scope: "global",
            name: "global",
            scope_id: String::new(),
            period: day.clone(),
            limit: global,
        },
        Cap {
            caller: i.caller.clone(),
            scope: "tenant_day",
            name: "tenant",
            scope_id: i.tenant_id.clone(),
            period: day,
            limit: ctx.tenant.as_ref().and_then(|p| p.daily_cap_usd),
        },
        Cap {
            caller: i.caller.clone(),
            scope: "tenant_month",
            name: "tenant",
            scope_id: i.tenant_id.clone(),
            period: month.clone(),
            limit: ctx.tenant.as_ref().and_then(|p| p.monthly_cap_usd),
        },
        Cap {
            caller: i.caller.clone(),
            scope: "client_month",
            name: "client",
            scope_id: format!("{}\n{}", i.tenant_id, i.client_id),
            period: month.clone(),
            limit: ctx.client.as_ref().and_then(|p| p.monthly_cap_usd),
        },
        Cap {
            caller: i.caller.clone(),
            scope: "instance_month",
            name: "instance",
            scope_id: i.instance_id.clone(),
            period: month.clone(),
            limit: i.monthly_cap_usd,
        },
    ];
    if let Some(group) = &i.group_id {
        out.push(Cap {
            caller: i.caller.clone(),
            scope: "group_month",
            name: "group",
            scope_id: format!("{}\n{group}", i.tenant_id),
            period: month,
            limit: ctx.group.as_ref().and_then(|p| p.monthly_cap_usd),
        });
    }
    out
}

/// The verdict before a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Go; the header level and whether only `cheap` models may answer.
    Go { level: Level, cheap_only: bool },
    /// `429 budget_exhausted`.
    Budget,
    /// `429 spend_cap_reached` for this scope.
    Cap(&'static str),
}

/// The instance's limit for `bucket`: an override, else `usd_per_working_hour`.
pub(crate) fn limit_of(ctx: &Context, override_limit: Option<Decimal>) -> Decimal {
    override_limit.unwrap_or(ctx.inst.budget.usd_per_working_hour)
}

/// Checks the bucket and the caps (one connection, reads only; a first refusal emits
/// `budget.hard` if the charge path has not).
pub(crate) async fn check(
    conn: &mut PgConnection,
    ctx: &Context,
    bucket: &str,
    global: Option<Decimal>,
    now: OffsetDateTime,
) -> sqlx::Result<Gate> {
    for cap in caps(ctx, global, now) {
        let Some(limit) = cap.limit else { continue };
        let used =
            store::cap_used(conn, &cap.caller, cap.scope, &cap.scope_id, &cap.period).await?;
        if used >= limit {
            mark_cap_reached(conn, ctx, &cap, used, limit).await?;
            return Ok(Gate::Cap(cap.name));
        }
    }
    let (used, override_limit, hard_sent) =
        store::budget_row(conn, &ctx.inst.instance_id, bucket).await?;
    let limit = limit_of(ctx, override_limit);
    Ok(
        match assess(
            used,
            limit,
            ctx.inst.budget.warn_ratio,
            &ctx.inst.budget.on_exhausted,
        ) {
            Allowance::Open(level) => Gate::Go {
                level,
                cheap_only: false,
            },
            Allowance::CheapOnly => Gate::Go {
                level: Level::Exhausted,
                cheap_only: true,
            },
            Allowance::Stop => {
                if !hard_sent {
                    mark_hard(conn, ctx, bucket, used, limit).await?;
                }
                Gate::Budget
            }
        },
    )
}

/// A cap refused before any charge crossed it (a lowered cap): `spend_cap.reached` once.
async fn mark_cap_reached(
    conn: &mut PgConnection,
    ctx: &Context,
    cap: &Cap,
    used: Decimal,
    limit: Decimal,
) -> sqlx::Result<()> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let fresh: Option<bool> = sqlx::query_scalar(
        "INSERT INTO p_inference_gateway.caps (caller, scope, scope_id, period, hard_sent_at)
         VALUES ($1, $2, $3, $4, now())
         ON CONFLICT (caller, scope, scope_id, period) DO UPDATE SET hard_sent_at = now()
           WHERE p_inference_gateway.caps.hard_sent_at IS NULL
         RETURNING true",
    )
    .bind(&cap.caller)
    .bind(cap.scope)
    .bind(&cap.scope_id)
    .bind(&cap.period)
    .fetch_optional(&mut *tx)
    .await?;
    if fresh.is_some() {
        store::event(
            &mut tx,
            &ctx.inst,
            "spend_cap.reached",
            json!({ "scope": cap.name, "period": cap.period, "used_usd": used.to_string(),
                    "limit_usd": limit.to_string(), "attention": "needs_look" }),
        )
        .await?;
    }
    tx.commit().await
}

async fn mark_hard(
    conn: &mut PgConnection,
    ctx: &Context,
    bucket: &str,
    used: Decimal,
    limit: Decimal,
) -> sqlx::Result<()> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let fresh: Option<bool> = sqlx::query_scalar(
        "INSERT INTO p_inference_gateway.budgets (instance_id, hour_bucket, hard_sent_at)
         VALUES ($1, $2, now())
         ON CONFLICT (instance_id, hour_bucket) DO UPDATE SET hard_sent_at = now()
           WHERE p_inference_gateway.budgets.hard_sent_at IS NULL
         RETURNING true",
    )
    .bind(&ctx.inst.instance_id)
    .bind(bucket)
    .fetch_optional(&mut *tx)
    .await?;
    if fresh.is_some() {
        store::event(
            &mut tx,
            &ctx.inst,
            "budget.hard",
            hard_data(ctx, bucket, used, limit),
        )
        .await?;
    }
    tx.commit().await
}

fn hard_data(ctx: &Context, bucket: &str, used: Decimal, limit: Decimal) -> serde_json::Value {
    json!({
        "hour_bucket": bucket,
        "used_usd": used.to_string(),
        "limit_usd": limit.to_string(),
        "on_exhausted": ctx.inst.budget.on_exhausted,
        "attention": "needs_look",
    })
}

/// One answered (or failed) call, to be charged.
#[derive(Debug, Clone)]
pub(crate) struct Call {
    pub(crate) task_id: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) class: String,
    pub(crate) model: String,
    pub(crate) provider: String,
    pub(crate) requested_model: Option<String>,
    pub(crate) tokens: Tokens,
    pub(crate) cost: Decimal,
    pub(crate) price_version: Option<String>,
    pub(crate) price_source: String,
    pub(crate) status: u16,
    pub(crate) latency_ms: u32,
    pub(crate) routed_from: Option<String>,
    pub(crate) fallback_hop: u8,
    pub(crate) bucket: String,
    pub(crate) now: OffsetDateTime,
}

fn i64_of(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Charges a call in one transaction (decision 14): the usage row, the hourly row, the bucket and
/// the caps, and the events their crossings emit.
#[allow(
    clippy::too_many_lines,
    reason = "one call's whole bookkeeping, in order"
)]
pub(crate) async fn charge(
    conn: &mut PgConnection,
    ctx: &Context,
    call: &Call,
    global: Option<Decimal>,
) -> sqlx::Result<()> {
    let i = &ctx.inst;
    let labels = serde_json::to_value(&i.labels).unwrap_or_default();
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    sqlx::query(
        "INSERT INTO p_inference_gateway.usage (instance_id, caller, tenant_id, client_id, group_id, labels,
             managed, runtime, cost_centre, task_id, run_id, task_class, model_provider, model,
             requested_model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
             cost_usd, price_version, latency_ms, status, routed_from, fallback_hop, hour_bucket, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19,
                 $20, $21, $22, $23, $24, $25, $26, $27)",
    )
    .bind(&i.instance_id)
    .bind(&i.caller)
    .bind(&i.tenant_id)
    .bind(&i.client_id)
    .bind(&i.group_id)
    .bind(&labels)
    .bind(i.managed)
    .bind(&i.runtime)
    .bind(&i.cost_centre)
    .bind(&call.task_id)
    .bind(&call.run_id)
    .bind(&call.class)
    .bind(&call.provider)
    .bind(&call.model)
    .bind(&call.requested_model)
    .bind(i64_of(call.tokens.input))
    .bind(i64_of(call.tokens.output))
    .bind(i64_of(call.tokens.cache_read))
    .bind(i64_of(call.tokens.cache_write))
    .bind(call.cost)
    .bind(&call.price_version)
    .bind(i32::try_from(call.latency_ms).unwrap_or(i32::MAX))
    .bind(i32::from(call.status))
    .bind(&call.routed_from)
    .bind(i16::from(call.fallback_hop))
    .bind(&call.bucket)
    .bind(call.now)
    .execute(&mut *tx)
    .await?;
    let versions: Vec<String> = call.price_version.iter().cloned().collect();
    sqlx::query(
        "INSERT INTO p_inference_gateway.usage_hourly AS h (hour_utc, instance_id, runtime, model, task_class,
             caller, tenant_id, client_id, group_id, labels, managed, cost_centre, model_provider,
             requests, fallbacks, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
             cost_usd, price_versions, price_source)
         VALUES (date_trunc('hour', $1::timestamptz AT TIME ZONE 'UTC') AT TIME ZONE 'UTC', $2, $3, $4, $5,
                 $6, $7, $8, $9, $10, $11, $12, $13, 1, $14, $15, $16, $17, $18, $19, $20, $21)
         ON CONFLICT (hour_utc, instance_id, runtime, model, task_class) DO UPDATE SET
             requests = h.requests + 1,
             fallbacks = h.fallbacks + EXCLUDED.fallbacks,
             input_tokens = h.input_tokens + EXCLUDED.input_tokens,
             output_tokens = h.output_tokens + EXCLUDED.output_tokens,
             cache_read_tokens = h.cache_read_tokens + EXCLUDED.cache_read_tokens,
             cache_write_tokens = h.cache_write_tokens + EXCLUDED.cache_write_tokens,
             cost_usd = h.cost_usd + EXCLUDED.cost_usd,
             price_versions = ARRAY(SELECT DISTINCT unnest(h.price_versions || EXCLUDED.price_versions) ORDER BY 1),
             price_source = CASE WHEN EXCLUDED.price_source = 'negotiated' THEN 'negotiated' ELSE h.price_source END,
             xid = pg_current_xact_id(),
             seq = nextval('p_inference_gateway.usage_hourly_seq')",
    )
    .bind(call.now)
    .bind(&i.instance_id)
    .bind(&i.runtime)
    .bind(&call.model)
    .bind(&call.class)
    .bind(&i.caller)
    .bind(&i.tenant_id)
    .bind(&i.client_id)
    .bind(&i.group_id)
    .bind(&labels)
    .bind(i.managed)
    .bind(&i.cost_centre)
    .bind(&call.provider)
    .bind(i64::from(call.fallback_hop > 0))
    .bind(i64_of(call.tokens.input))
    .bind(i64_of(call.tokens.output))
    .bind(i64_of(call.tokens.cache_read))
    .bind(i64_of(call.tokens.cache_write))
    .bind(call.cost)
    .bind(&versions)
    .bind(&call.price_source)
    .execute(&mut *tx)
    .await?;
    if call.cost > Decimal::ZERO {
        charge_bucket(&mut tx, ctx, call).await?;
        for cap in caps(ctx, global, call.now) {
            charge_cap(&mut tx, ctx, &cap, call.cost).await?;
        }
    }
    tx.commit().await
}

async fn charge_bucket(conn: &mut PgConnection, ctx: &Context, call: &Call) -> sqlx::Result<()> {
    let row = sqlx::query(
        "INSERT INTO p_inference_gateway.budgets AS b (instance_id, hour_bucket, cost_usd)
         VALUES ($1, $2, $3)
         ON CONFLICT (instance_id, hour_bucket) DO UPDATE SET cost_usd = b.cost_usd + EXCLUDED.cost_usd
         RETURNING cost_usd, limit_usd, soft_sent_at IS NOT NULL AS soft, hard_sent_at IS NOT NULL AS hard",
    )
    .bind(&ctx.inst.instance_id)
    .bind(&call.bucket)
    .bind(call.cost)
    .fetch_one(&mut *conn)
    .await?;
    let used: Decimal = row.try_get("cost_usd")?;
    let limit = limit_of(ctx, row.try_get("limit_usd")?);
    let (soft_sent, hard_sent): (bool, bool) = (row.try_get("soft")?, row.try_get("hard")?);
    let warn = limit * ctx.inst.budget.warn_ratio;
    if !soft_sent && used >= warn {
        sqlx::query(
            "UPDATE p_inference_gateway.budgets SET soft_sent_at = now() WHERE instance_id = $1 AND hour_bucket = $2",
        )
        .bind(&ctx.inst.instance_id)
        .bind(&call.bucket)
        .execute(&mut *conn)
        .await?;
        store::event(
            conn,
            &ctx.inst,
            "budget.soft",
            json!({
                "hour_bucket": call.bucket,
                "used_usd": used.to_string(),
                "limit_usd": limit.to_string(),
                "warn_ratio": ctx.inst.budget.warn_ratio.to_string(),
                "attention": "info",
            }),
        )
        .await?;
    }
    if !hard_sent && used >= limit {
        sqlx::query(
            "UPDATE p_inference_gateway.budgets SET hard_sent_at = now() WHERE instance_id = $1 AND hour_bucket = $2",
        )
        .bind(&ctx.inst.instance_id)
        .bind(&call.bucket)
        .execute(&mut *conn)
        .await?;
        store::event(
            conn,
            &ctx.inst,
            "budget.hard",
            hard_data(ctx, &call.bucket, used, limit),
        )
        .await?;
    }
    Ok(())
}

async fn charge_cap(
    conn: &mut PgConnection,
    ctx: &Context,
    cap: &Cap,
    cost: Decimal,
) -> sqlx::Result<()> {
    let row = sqlx::query(
        "INSERT INTO p_inference_gateway.caps AS c (caller, scope, scope_id, period, used_usd)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (caller, scope, scope_id, period) DO UPDATE SET used_usd = c.used_usd + EXCLUDED.used_usd
         RETURNING used_usd, soft_sent_at IS NOT NULL AS soft, hard_sent_at IS NOT NULL AS hard",
    )
    .bind(&cap.caller)
    .bind(cap.scope)
    .bind(&cap.scope_id)
    .bind(&cap.period)
    .bind(cost)
    .fetch_one(&mut *conn)
    .await?;
    let Some(limit) = cap.limit else {
        return Ok(());
    };
    let used: Decimal = row.try_get("used_usd")?;
    let (soft_sent, hard_sent): (bool, bool) = (row.try_get("soft")?, row.try_get("hard")?);
    let soft = Decimal::new(8, 1);
    for (kind, column, crossed, sent, attention) in [
        (
            "spend_cap.soft",
            "soft_sent_at",
            used >= limit * soft,
            soft_sent,
            "info",
        ),
        (
            "spend_cap.reached",
            "hard_sent_at",
            used >= limit,
            hard_sent,
            "needs_look",
        ),
    ] {
        if crossed && !sent {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE p_inference_gateway.caps SET {column} = now()
                  WHERE caller = $1 AND scope = $2 AND scope_id = $3 AND period = $4"
            )))
            .bind(&cap.caller)
            .bind(cap.scope)
            .bind(&cap.scope_id)
            .bind(&cap.period)
            .execute(&mut *conn)
            .await?;
            store::event(
                conn,
                &ctx.inst,
                kind,
                json!({
                    "scope": cap.name,
                    "period": cap.period,
                    "used_usd": used.to_string(),
                    "limit_usd": limit.to_string(),
                    "attention": attention,
                }),
            )
            .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;
    use time::macros::datetime;

    use super::{Allowance, Level, assess, bucket, clock_hour, to_next_hour};

    fn d(n: i64) -> Decimal {
        Decimal::new(n, 2)
    }

    /// A7-2: soft at the warning ratio, hard at the limit, the 200 % backstop of
    /// `downgrade_class` and `continue`.
    #[test]
    fn the_budget_arithmetic() {
        let warn = Decimal::new(8, 1);
        let limit = d(250);
        assert_eq!(
            assess(d(100), limit, warn, "pause_task"),
            Allowance::Open(Level::Ok)
        );
        assert_eq!(
            assess(d(200), limit, warn, "pause_task"),
            Allowance::Open(Level::Soft)
        );
        assert_eq!(
            assess(d(249), limit, warn, "pause_task"),
            Allowance::Open(Level::Soft)
        );
        assert_eq!(assess(d(250), limit, warn, "pause_task"), Allowance::Stop);
        assert_eq!(
            assess(d(250), limit, warn, "downgrade_class"),
            Allowance::CheapOnly
        );
        assert_eq!(
            assess(d(499), limit, warn, "downgrade_class"),
            Allowance::CheapOnly
        );
        assert_eq!(
            assess(d(500), limit, warn, "downgrade_class"),
            Allowance::Stop
        );
        assert_eq!(
            assess(d(300), limit, warn, "continue"),
            Allowance::Open(Level::Exhausted)
        );
        assert_eq!(assess(d(500), limit, warn, "continue"), Allowance::Stop);
        // An override raises the limit the same arithmetic reads.
        assert_eq!(
            assess(d(250), d(500), warn, "pause_task"),
            Allowance::Open(Level::Ok)
        );
        assert_eq!(
            assess(Decimal::ZERO, Decimal::ZERO, warn, "pause_task"),
            Allowance::Stop
        );
    }

    #[test]
    fn the_bucket_follows_a_fresh_working_feed_else_the_clock() {
        let now = datetime!(2026-10-25 14:35:10 UTC);
        assert_eq!(clock_hour(now), "2026-10-25T14");
        assert_eq!(bucket(now, None), "2026-10-25T14");
        let working = (
            "working".to_owned(),
            datetime!(2026-10-25 14:30 UTC),
            "wh-17".to_owned(),
        );
        assert_eq!(bucket(now, Some(&working)), "wh-17");
        let waiting = (
            "waiting".to_owned(),
            datetime!(2026-10-25 14:30 UTC),
            "wh-17".to_owned(),
        );
        assert_eq!(bucket(now, Some(&waiting)), "2026-10-25T14");
        let stale = (
            "working".to_owned(),
            datetime!(2026-10-25 12:00 UTC),
            "wh-15".to_owned(),
        );
        assert_eq!(
            bucket(now, Some(&stale)),
            "2026-10-25T14",
            "a late feed falls back"
        );
        assert_eq!(to_next_hour(now), 3600 - (35 * 60 + 10));
    }
}
