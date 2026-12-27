//! The gateway's rows (IG §5; spec 017): instances, tokens, kills, activity, usage, the hourly
//! feed and events. Every statement here is short; none runs while a network call is in flight
//! (never hold a transaction that has an id across a network call).

use std::collections::{BTreeMap, BTreeSet};

use ever_one_platform_api::inference::{
    Budget, ClassModels, InferenceClientPolicy, InferenceGroupPolicy, InferenceTenantPolicy,
    UsageHourlyRow,
};
use ever_one_platform_api::provisioner::Event;
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

/// A registered instance.
#[derive(Debug, Clone)]
pub(crate) struct InstanceRow {
    pub(crate) instance_id: String,
    pub(crate) caller: String,
    pub(crate) tenant_id: String,
    pub(crate) client_id: String,
    pub(crate) group_id: Option<String>,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) managed: bool,
    pub(crate) runtime: String,
    pub(crate) cost_centre: String,
    pub(crate) models: BTreeMap<String, ClassModels>,
    pub(crate) budget: Budget,
    pub(crate) monthly_cap_usd: Option<Decimal>,
    pub(crate) runtime_providers_callable: Vec<String>,
}

/// An instance with the caller-set layers that apply to it.
#[derive(Debug, Clone)]
pub(crate) struct Context {
    pub(crate) inst: InstanceRow,
    pub(crate) tenant: Option<InferenceTenantPolicy>,
    pub(crate) client: Option<InferenceClientPolicy>,
    pub(crate) group: Option<InferenceGroupPolicy>,
}

fn decode<T: serde::de::DeserializeOwned>(v: Option<Value>) -> Option<T> {
    v.and_then(|v| serde_json::from_value(v).ok())
}

/// The live (not deregistered) instance with its layers.
pub(crate) async fn context(
    conn: &mut PgConnection,
    instance: &str,
) -> sqlx::Result<Option<Context>> {
    let row = sqlx::query(
        "SELECT i.instance_id, i.caller, i.tenant_id, i.client_id, i.group_id, i.labels, i.managed,
                i.runtime, i.cost_centre, i.models, i.budget, i.monthly_cap_usd,
                i.runtime_providers_callable,
                t.policy AS tenant_policy, c.policy AS client_policy, g.policy AS group_policy
           FROM p_inference_gateway.instances i
           LEFT JOIN p_inference_gateway.policies t
             ON t.caller = i.caller AND t.tenant_id = i.tenant_id AND t.scope = 'tenant' AND t.scope_id = ''
           LEFT JOIN p_inference_gateway.policies c
             ON c.caller = i.caller AND c.tenant_id = i.tenant_id AND c.scope = 'client' AND c.scope_id = i.client_id
           LEFT JOIN p_inference_gateway.policies g
             ON g.caller = i.caller AND g.tenant_id = i.tenant_id AND g.scope = 'group' AND g.scope_id = i.group_id
          WHERE i.instance_id = $1 AND i.deregistered_at IS NULL",
    )
    .bind(instance)
    .fetch_optional(conn)
    .await?;
    let Some(r) = row else { return Ok(None) };
    let models: Value = r.try_get("models")?;
    let budget: Value = r.try_get("budget")?;
    let labels: Value = r.try_get("labels")?;
    let (Ok(models), Ok(budget)) = (
        serde_json::from_value::<BTreeMap<String, ClassModels>>(models),
        serde_json::from_value::<Budget>(budget),
    ) else {
        tracing::error!(
            instance,
            "inference-gateway: a stored registration no longer decodes"
        );
        return Ok(None);
    };
    Ok(Some(Context {
        inst: InstanceRow {
            instance_id: r.try_get("instance_id")?,
            caller: r.try_get("caller")?,
            tenant_id: r.try_get("tenant_id")?,
            client_id: r.try_get("client_id")?,
            group_id: r.try_get("group_id")?,
            labels: serde_json::from_value(labels).unwrap_or_default(),
            managed: r.try_get("managed")?,
            runtime: r.try_get("runtime")?,
            cost_centre: r.try_get("cost_centre")?,
            models,
            budget,
            monthly_cap_usd: r.try_get("monthly_cap_usd")?,
            runtime_providers_callable: r.try_get("runtime_providers_callable")?,
        },
        tenant: decode(r.try_get("tenant_policy")?),
        client: decode(r.try_get("client_policy")?),
        group: decode(r.try_get("group_policy")?),
    }))
}

/// Who registered `instance` (live or not), if anyone.
pub(crate) async fn owner(
    conn: &mut PgConnection,
    instance: &str,
) -> sqlx::Result<Option<(String, bool)>> {
    sqlx::query(
        "SELECT caller, deregistered_at IS NULL AS live FROM p_inference_gateway.instances WHERE instance_id = $1",
    )
    .bind(instance)
    .fetch_optional(conn)
    .await?
    .map(|r| Ok((r.try_get("caller")?, r.try_get("live")?)))
    .transpose()
}

/// The instance a live token belongs to.
pub(crate) async fn token_instance(
    conn: &mut PgConnection,
    token_hash: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT instance_id FROM p_inference_gateway.tokens
          WHERE token_hash = $1 AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(token_hash)
    .fetch_optional(conn)
    .await
}

/// Stores a token's hash.
pub(crate) async fn insert_token(
    conn: &mut PgConnection,
    instance: &str,
    token_hash: &str,
    expires_at: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO p_inference_gateway.tokens (token_hash, instance_id, expires_at) VALUES ($1, $2, $3)",
    )
    .bind(token_hash)
    .bind(instance)
    .bind(expires_at)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Whether the instance holds a token that is live for at least `margin` seconds more.
pub(crate) async fn has_live_token(
    conn: &mut PgConnection,
    instance: &str,
    margin_s: i64,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_inference_gateway.tokens
          WHERE instance_id = $1 AND revoked_at IS NULL AND expires_at > now() + make_interval(secs => $2::double precision))",
    )
    .bind(instance)
    .bind(margin_s)
    .fetch_one(conn)
    .await
}

/// The active non-provider kill switch that stops this instance, if any: `(scope, reason)`.
pub(crate) async fn active_kill(
    conn: &mut PgConnection,
    i: &InstanceRow,
) -> sqlx::Result<Option<(String, String)>> {
    sqlx::query(
        "SELECT scope, reason FROM p_inference_gateway.kills
          WHERE lifted_at IS NULL AND caller = $1 AND (
                (scope = 'instance' AND scope_id = $2)
             OR (scope = 'tenant' AND tenant_id = $3)
             OR (scope = 'client' AND tenant_id = $3 AND scope_id = $4)
             OR (scope = 'group' AND tenant_id = $3 AND scope_id = $5)
             OR (scope = 'label' AND tenant_id = $3 AND strpos(scope_id, '=') > 1 AND
                 $6::jsonb @> jsonb_build_object(split_part(scope_id, '=', 1),
                                                 substr(scope_id, strpos(scope_id, '=') + 1))))
          ORDER BY created_at LIMIT 1",
    )
    .bind(&i.caller)
    .bind(&i.instance_id)
    .bind(&i.tenant_id)
    .bind(&i.client_id)
    // No group: NULL, which no `scope_id` equals (Postgres refuses a NUL byte in text).
    .bind(i.group_id.as_deref())
    .bind(serde_json::to_value(&i.labels).unwrap_or_default())
    .fetch_optional(conn)
    .await?
    .map(|r| Ok((r.try_get("scope")?, r.try_get("reason")?)))
    .transpose()
}

/// The model providers a caller's active kill switches stop.
pub(crate) async fn killed_providers(
    conn: &mut PgConnection,
    caller: &str,
) -> sqlx::Result<BTreeSet<String>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT scope_id FROM p_inference_gateway.kills
          WHERE lifted_at IS NULL AND caller = $1 AND scope = 'model_provider'",
    )
    .bind(caller)
    .fetch_all(conn)
    .await?;
    Ok(ids.into_iter().collect())
}

/// The latest activity transition: `(state, at, hour_bucket)`.
pub(crate) async fn activity(
    conn: &mut PgConnection,
    instance: &str,
) -> sqlx::Result<Option<(String, OffsetDateTime, String)>> {
    sqlx::query(
        "SELECT state, at, hour_bucket FROM p_inference_gateway.activity WHERE instance_id = $1",
    )
    .bind(instance)
    .fetch_optional(conn)
    .await?
    .map(|r| {
        Ok((
            r.try_get("state")?,
            r.try_get("at")?,
            r.try_get("hour_bucket")?,
        ))
    })
    .transpose()
}

/// A bucket's spend and its override limit: `(cost_usd, limit_usd, hard_sent)`.
pub(crate) async fn budget_row(
    conn: &mut PgConnection,
    instance: &str,
    bucket: &str,
) -> sqlx::Result<(Decimal, Option<Decimal>, bool)> {
    Ok(sqlx::query(
        "SELECT cost_usd, limit_usd, hard_sent_at IS NOT NULL AS hard FROM p_inference_gateway.budgets
          WHERE instance_id = $1 AND hour_bucket = $2",
    )
    .bind(instance)
    .bind(bucket)
    .fetch_optional(conn)
    .await?
    .map(|r| -> sqlx::Result<_> {
        Ok((r.try_get("cost_usd")?, r.try_get("limit_usd")?, r.try_get("hard")?))
    })
    .transpose()?
    .unwrap_or((Decimal::ZERO, None, false)))
}

/// A cap counter's spend.
pub(crate) async fn cap_used(
    conn: &mut PgConnection,
    caller: &str,
    scope: &str,
    scope_id: &str,
    period: &str,
) -> sqlx::Result<Decimal> {
    Ok(sqlx::query_scalar(
        "SELECT used_usd FROM p_inference_gateway.caps
          WHERE caller = $1 AND scope = $2 AND scope_id = $3 AND period = $4",
    )
    .bind(caller)
    .bind(scope)
    .bind(scope_id)
    .bind(period)
    .fetch_optional(conn)
    .await?
    .unwrap_or(Decimal::ZERO))
}

/// Appends an event to the caller's feed (IG §3.2): tenancy keys, labels and `managed` on every one.
pub(crate) async fn event(
    conn: &mut PgConnection,
    i: &InstanceRow,
    kind: &str,
    mut data: Value,
) -> sqlx::Result<()> {
    if let Some(object) = data.as_object_mut() {
        object.insert("instance_id".into(), Value::String(i.instance_id.clone()));
        object.insert(
            "group_id".into(),
            i.group_id.clone().map_or(Value::Null, Value::String),
        );
        object.insert("managed".into(), Value::Bool(i.managed));
    }
    raw_event(
        conn,
        &i.caller,
        kind,
        Some(&i.instance_id),
        &i.tenant_id,
        Some(&i.client_id),
        &i.labels,
        data,
    )
    .await
}

/// An event that may name no instance (kill switches).
#[allow(
    clippy::too_many_arguments,
    reason = "the event envelope's fields, each once"
)]
pub(crate) async fn raw_event(
    conn: &mut PgConnection,
    caller: &str,
    kind: &str,
    instance: Option<&str>,
    tenant: &str,
    client: Option<&str>,
    labels: &BTreeMap<String, String>,
    data: Value,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO p_inference_gateway.events (id, caller, kind, instance_id, tenant_id, client_id, labels, data)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(ever_one_platform_api::ids::mint("evt"))
    .bind(caller)
    .bind(kind)
    .bind(instance)
    .bind(tenant)
    .bind(client)
    .bind(serde_json::to_value(labels).unwrap_or_default())
    .bind(data)
    .execute(conn)
    .await
    .map(|_| ())
}

/// A feed cursor: the writing transaction and the sequence number (`<xid>-<seq>`; `0` = start).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cursor {
    pub(crate) xid: String,
    pub(crate) seq: i64,
}

impl Cursor {
    /// `0`, or `<xid>-<seq>` with two non-negative integers.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if text.is_empty() || text == "0" {
            return Some(Self {
                xid: "0".to_owned(),
                seq: 0,
            });
        }
        let (xid, seq) = text.split_once('-')?;
        let xid_ok = !xid.is_empty() && xid.len() <= 20 && xid.bytes().all(|b| b.is_ascii_digit());
        let seq = seq.parse::<i64>().ok().filter(|n| *n >= 0)?;
        xid_ok.then(|| Self {
            xid: xid.to_owned(),
            seq,
        })
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.xid == "0" && self.seq == 0 {
            f.write_str("0")
        } else {
            write!(f, "{}-{}", self.xid, self.seq)
        }
    }
}

/// The caller's events after `after` (at most 500), committed below this snapshot's `xmin`.
pub(crate) async fn events(
    conn: &mut PgConnection,
    caller: &str,
    after: &Cursor,
) -> sqlx::Result<(Vec<Event>, Cursor)> {
    let rows = sqlx::query(
        "SELECT xid::text AS xid_text, seq, id, kind, at, instance_id, tenant_id, client_id, labels, data
           FROM p_inference_gateway.events
          WHERE caller = $1 AND xid >= $2::xid8 AND (xid, seq) > ($2::xid8, $3)
            AND xid < pg_snapshot_xmin(pg_current_snapshot())
          ORDER BY events.xid, events.seq LIMIT 500",
    )
    .bind(caller)
    .bind(&after.xid)
    .bind(after.seq)
    .fetch_all(conn)
    .await?;
    let mut cursor = after.clone();
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        cursor = Cursor {
            xid: r.try_get("xid_text")?,
            seq: r.try_get("seq")?,
        };
        let labels: Value = r.try_get("labels")?;
        out.push(Event {
            id: r.try_get("id")?,
            kind: r.try_get("kind")?,
            at: r.try_get("at")?,
            machine_id: None,
            instance_id: r.try_get("instance_id")?,
            tenant_id: r.try_get("tenant_id")?,
            client_id: r.try_get("client_id")?,
            target_id: None,
            pjob_id: None,
            batch_id: None,
            labels: serde_json::from_value(labels).unwrap_or_default(),
            data: r.try_get("data")?,
        });
    }
    Ok((out, cursor))
}

fn u64_of(r: &sqlx::postgres::PgRow, name: &str) -> sqlx::Result<u64> {
    let v: i64 = r.try_get(name)?;
    Ok(u64::try_from(v).unwrap_or_default())
}

/// The tenant's hourly rows changed after `after` (at most 1000), below this snapshot's `xmin`.
pub(crate) async fn hourly(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
    after: &Cursor,
) -> sqlx::Result<(Vec<UsageHourlyRow>, Cursor)> {
    let rows = sqlx::query(
        "SELECT xid::text AS xid_text, seq, hour_utc, instance_id, tenant_id, client_id, group_id, runtime,
                model, task_class, requests, input_tokens, output_tokens, cache_read_tokens,
                cache_write_tokens, cost_usd, model_provider, cost_centre, managed, labels, fallbacks
           FROM p_inference_gateway.usage_hourly
          WHERE caller = $1 AND tenant_id = $2 AND xid >= $3::xid8 AND (xid, seq) > ($3::xid8, $4)
            AND xid < pg_snapshot_xmin(pg_current_snapshot())
          ORDER BY usage_hourly.xid, usage_hourly.seq LIMIT 1000",
    )
    .bind(caller)
    .bind(tenant)
    .bind(&after.xid)
    .bind(after.seq)
    .fetch_all(conn)
    .await?;
    let mut cursor = after.clone();
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        cursor = Cursor {
            xid: r.try_get("xid_text")?,
            seq: r.try_get("seq")?,
        };
        let labels: Value = r.try_get("labels")?;
        out.push(UsageHourlyRow {
            hour_utc: r.try_get("hour_utc")?,
            instance_id: r.try_get("instance_id")?,
            tenant_id: r.try_get("tenant_id")?,
            client_id: r.try_get("client_id")?,
            group_id: r.try_get("group_id")?,
            runtime: r.try_get("runtime")?,
            model: r.try_get("model")?,
            task_class: r.try_get("task_class")?,
            requests: u64_of(&r, "requests")?,
            input_tokens: u64_of(&r, "input_tokens")?,
            output_tokens: u64_of(&r, "output_tokens")?,
            cost_usd: r.try_get("cost_usd")?,
            model_provider: r.try_get("model_provider")?,
            cache_read_tokens: u64_of(&r, "cache_read_tokens")?,
            cache_write_tokens: u64_of(&r, "cache_write_tokens")?,
            cost_centre: r.try_get("cost_centre")?,
            managed: r.try_get("managed")?,
            labels: serde_json::from_value(labels).unwrap_or_default(),
            fallbacks: u64_of(&r, "fallbacks")?,
        });
    }
    Ok((out, cursor))
}

#[cfg(test)]
mod tests {
    use super::Cursor;

    #[test]
    fn cursors_round_trip_and_refuse_junk() {
        let c = Cursor::parse("4711-42").expect("cursor");
        assert_eq!((c.xid.as_str(), c.seq), ("4711", 42));
        assert_eq!(c.to_string(), "4711-42");
        assert_eq!(Cursor::parse("0").expect("start").to_string(), "0");
        for bad in ["x-1", "1-x", "1--1", "-1", "123456789012345678901-1"] {
            assert!(Cursor::parse(bad).is_none(), "{bad}");
        }
    }
}
