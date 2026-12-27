//! The usage statement (IG §4.4; spec 017 decision 21): at-cost lines from the hourly rows, totals
//! per model provider (the at-cost export per provider), client, group, cost centre and runtime,
//! signed with Ed25519 over the canonical JSON. Evidence behind the `CostStatement`, never booked.

use std::collections::BTreeMap;

use base64::Engine as _;
use ever_one_platform_api::inference::{StatementLine, StatementTotals, UsageStatement};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use rust_decimal::Decimal;
use sha2::{Digest as _, Sha256};
use sqlx::{PgConnection, Row as _};
use time::{Date, Month, OffsetDateTime, Time, UtcOffset};

/// The statement key.
pub(crate) struct StatementKey {
    pair: Ed25519KeyPair,
    /// Base64 of the public key.
    pub(crate) public_b64: String,
    /// The first 16 hex digits of the public key's SHA-256.
    pub(crate) key_id: String,
    /// Whether it was generated at boot (development).
    pub(crate) ephemeral: bool,
}

impl std::fmt::Debug for StatementKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatementKey")
            .field("key_id", &self.key_id)
            .field("ephemeral", &self.ephemeral)
            .finish_non_exhaustive()
    }
}

impl StatementKey {
    /// From a base64 32-byte seed, or a fresh one when `seed` is `None`.
    ///
    /// # Errors
    /// The seed is not base64 of 32 bytes.
    pub(crate) fn new(seed: Option<&str>) -> Result<Self, String> {
        let (bytes, ephemeral) = if let Some(text) = seed {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(text.trim())
                .map_err(|_| "the statement key is not base64".to_owned())?;
            let seed: [u8; 32] = raw
                .try_into()
                .map_err(|_| "the statement key is not 32 bytes".to_owned())?;
            (seed, false)
        } else {
            let mut seed = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut seed);
            (seed, true)
        };
        let pair = Ed25519KeyPair::from_seed_unchecked(&bytes)
            .map_err(|_| "the statement key is not an Ed25519 seed".to_owned())?;
        let public = pair.public_key().as_ref().to_vec();
        Ok(Self {
            pair,
            public_b64: base64::engine::general_purpose::STANDARD.encode(&public),
            key_id: hex::encode(Sha256::digest(&public))[..16].to_owned(),
            ephemeral,
        })
    }

    /// Signs the statement in place (its `signature` empty while signing).
    pub(crate) fn sign(&self, statement: &mut UsageStatement) {
        statement.key_id.clone_from(&self.key_id);
        statement.public_key.clone_from(&self.public_b64);
        statement.signature = String::new();
        let canonical = canonical(statement);
        statement.signature = base64::engine::general_purpose::STANDARD
            .encode(self.pair.sign(canonical.as_bytes()).as_ref());
    }
}

fn canonical(statement: &UsageStatement) -> String {
    let mut value = serde_json::to_value(statement).unwrap_or_default();
    value["signature"] = serde_json::Value::String(String::new());
    ever_one_instance_proto::canonical_json(&value)
}

/// Whether `statement`'s signature verifies under its own `public_key` (for callers and tests).
#[must_use]
pub fn verify(statement: &UsageStatement) -> bool {
    let engine = base64::engine::general_purpose::STANDARD;
    let (Ok(public), Ok(signature)) = (
        engine.decode(&statement.public_key),
        engine.decode(&statement.signature),
    ) else {
        return false;
    };
    UnparsedPublicKey::new(&ED25519, public)
        .verify(canonical(statement).as_bytes(), &signature)
        .is_ok()
}

/// `YYYY-MM` → the month's first instant and the next month's (UTC).
pub(crate) fn period_bounds(period: &str) -> Option<(OffsetDateTime, OffsetDateTime)> {
    let (y, m) = period.split_once('-')?;
    if y.len() != 4 || m.len() != 2 {
        return None;
    }
    let year: i32 = y.parse().ok()?;
    let month = Month::try_from(m.parse::<u8>().ok()?).ok()?;
    let start = Date::from_calendar_date(year, month, 1).ok()?;
    let next = if month == Month::December {
        Date::from_calendar_date(year + 1, Month::January, 1).ok()?
    } else {
        Date::from_calendar_date(year, month.next(), 1).ok()?
    };
    Some((
        start
            .with_time(Time::MIDNIGHT)
            .assume_offset(UtcOffset::UTC),
        next.with_time(Time::MIDNIGHT).assume_offset(UtcOffset::UTC),
    ))
}

fn u64_of(r: &sqlx::postgres::PgRow, name: &str) -> sqlx::Result<u64> {
    let v: i64 = r.try_get(name)?;
    Ok(u64::try_from(v).unwrap_or_default())
}

type LineKey = (String, Option<String>, String, String, String, String);

/// Builds (unsigned) the tenant's statement for `period` from its hourly rows.
#[allow(
    clippy::too_many_lines,
    reason = "the two reads, the lines and the totals, in order"
)]
pub(crate) async fn build(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
    period: &str,
    now: OffsetDateTime,
) -> sqlx::Result<Option<UsageStatement>> {
    let Some((start, end)) = period_bounds(period) else {
        return Ok(None);
    };
    let rows = sqlx::query(
        "SELECT client_id, group_id, instance_id, runtime, model_provider, model, cost_centre,
                bool_or(managed) AS managed, (array_agg(labels ORDER BY hour_utc DESC))[1] AS labels,
                sum(requests)::bigint AS requests, sum(input_tokens)::bigint AS input_tokens,
                sum(output_tokens)::bigint AS output_tokens, sum(cache_read_tokens)::bigint AS cache_read_tokens,
                sum(cache_write_tokens)::bigint AS cache_write_tokens, sum(cost_usd) AS cost_usd,
                max(price_source) AS price_source
           FROM p_inference_gateway.usage_hourly
          WHERE caller = $1 AND tenant_id = $2 AND hour_utc >= $3 AND hour_utc < $4
          GROUP BY client_id, group_id, instance_id, runtime, model_provider, model, cost_centre
          ORDER BY client_id, group_id NULLS FIRST, instance_id, runtime, model, cost_centre",
    )
    .bind(caller)
    .bind(tenant)
    .bind(start)
    .bind(end)
    .fetch_all(&mut *conn)
    .await?;
    let versions = sqlx::query(
        "SELECT client_id, group_id, instance_id, runtime, model, cost_centre, array_agg(DISTINCT v ORDER BY v) AS versions
           FROM p_inference_gateway.usage_hourly, unnest(price_versions) AS v
          WHERE caller = $1 AND tenant_id = $2 AND hour_utc >= $3 AND hour_utc < $4
          GROUP BY client_id, group_id, instance_id, runtime, model, cost_centre",
    )
    .bind(caller)
    .bind(tenant)
    .bind(start)
    .bind(end)
    .fetch_all(&mut *conn)
    .await?;
    let mut by_key: BTreeMap<LineKey, Vec<String>> = BTreeMap::new();
    for r in versions {
        by_key.insert(
            (
                r.try_get("client_id")?,
                r.try_get("group_id")?,
                r.try_get("instance_id")?,
                r.try_get("runtime")?,
                r.try_get("model")?,
                r.try_get("cost_centre")?,
            ),
            r.try_get("versions")?,
        );
    }
    let mut lines = Vec::with_capacity(rows.len());
    let mut totals = StatementTotals::default();
    for r in rows {
        let key: LineKey = (
            r.try_get("client_id")?,
            r.try_get("group_id")?,
            r.try_get("instance_id")?,
            r.try_get("runtime")?,
            r.try_get("model")?,
            r.try_get("cost_centre")?,
        );
        let cost: Decimal = r.try_get::<Decimal, _>("cost_usd")?.round_dp(6);
        let labels: serde_json::Value = r.try_get("labels")?;
        let line = StatementLine {
            client_id: key.0.clone(),
            group_id: key.1.clone(),
            instance_id: key.2.clone(),
            managed: r.try_get("managed")?,
            runtime: key.3.clone(),
            model_provider: r.try_get("model_provider")?,
            model: key.4.clone(),
            cost_centre: key.5.clone(),
            requests: u64_of(&r, "requests")?,
            input_tokens: u64_of(&r, "input_tokens")?,
            output_tokens: u64_of(&r, "output_tokens")?,
            cost_usd: cost,
            labels: serde_json::from_value(labels).unwrap_or_default(),
            cache_read_tokens: u64_of(&r, "cache_read_tokens")?,
            cache_write_tokens: u64_of(&r, "cache_write_tokens")?,
            price_version: by_key.get(&key).map(|v| v.join(",")).unwrap_or_default(),
            price_source: r.try_get("price_source")?,
        };
        totals.cost_usd += cost;
        *totals
            .by_model_provider
            .entry(line.model_provider.clone())
            .or_default() += cost;
        *totals.by_client.entry(line.client_id.clone()).or_default() += cost;
        *totals
            .by_group
            .entry(line.group_id.clone().unwrap_or_default())
            .or_default() += cost;
        *totals
            .by_cost_centre
            .entry(line.cost_centre.clone())
            .or_default() += cost;
        *totals.by_runtime.entry(line.runtime.clone()).or_default() += cost;
        lines.push(line);
    }
    // Closed from the 3rd day of the next month (IG §4.4).
    let closes = end + time::Duration::days(2);
    let status = if now >= closes { "closed" } else { "open" };
    let statement_id = format!(
        "ust_{}",
        &hex::encode(Sha256::digest(
            format!("{caller}\n{tenant}\n{period}").as_bytes()
        ))[..24]
    );
    Ok(Some(UsageStatement {
        statement_id,
        caller: caller.to_owned(),
        tenant_id: tenant.to_owned(),
        period: period.to_owned(),
        revision: 1,
        status: status.to_owned(),
        currency: "USD".to_owned(),
        total_usd: totals.cost_usd,
        lines,
        basis: "computed".to_owned(),
        signature: String::new(),
        totals,
        key_id: String::new(),
        public_key: String::new(),
    }))
}

#[cfg(test)]
mod tests {
    use ever_one_platform_api::inference::UsageStatement;
    use time::macros::datetime;

    use super::{StatementKey, period_bounds, verify};

    #[test]
    fn periods_are_calendar_months() {
        assert_eq!(
            period_bounds("2026-12"),
            Some((
                datetime!(2026-12-01 0:00 UTC),
                datetime!(2027-01-01 0:00 UTC)
            ))
        );
        for bad in ["2026-13", "2026-1", "26-10", "2026/10", ""] {
            assert!(period_bounds(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_signed_statement_verifies_and_a_changed_one_does_not() {
        let key = StatementKey::new(None).expect("key");
        assert!(key.ephemeral);
        let mut s = UsageStatement {
            statement_id: "ust_1".into(),
            caller: "c".into(),
            tenant_id: "t".into(),
            period: "2026-10".into(),
            revision: 1,
            status: "open".into(),
            currency: "USD".into(),
            lines: Vec::new(),
            total_usd: rust_decimal::Decimal::new(123, 2),
            basis: "computed".into(),
            signature: String::new(),
            totals: ever_one_platform_api::inference::StatementTotals::default(),
            key_id: String::new(),
            public_key: String::new(),
        };
        key.sign(&mut s);
        assert!(verify(&s));
        s.total_usd = rust_decimal::Decimal::new(124, 2);
        assert!(!verify(&s), "a changed total fails");
        let seeded =
            StatementKey::new(Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")).expect("seed");
        assert!(!seeded.ephemeral && seeded.key_id.len() == 16);
        assert!(StatementKey::new(Some("short")).is_err());
    }
}
