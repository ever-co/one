//! The `pg` metrics store (spec 037 / H16 decision 17): series and minutes in the
//! plugin's own schema. Reads mean what `query::evaluate` says: the store fetches the minutes of
//! the query's range and lets the contract's reference combine them, so every store answers
//! alike (the conformance suite holds it). Traffic top lists (decision 21) are summed per
//! hour in `p_observe.traffic_top`.

use std::collections::BTreeMap;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_metrics_api::query::{StoredMinute, evaluate};
use ever_one_metrics_api::{
    Aggregate, Matcher, MetricBatch, MetricQuery, MetricsStore, QueryResult, SeriesInfo,
    SeriesQuota, TopCount, TopQuery, TopRow, WriteOutcome, catalogue, traffic,
};
use sqlx::{PgPool, Row};
use time::OffsetDateTime;

/// The store over the plugin's pool.
#[derive(Debug, Clone)]
pub struct PgStore {
    pool: PgPool,
    retention: crate::rollup::Retention,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

/// The labels in a canonical text: a series is the same series whatever order they came in.
fn labels_key(labels: &BTreeMap<String, String>) -> String {
    serde_json::to_string(labels).unwrap_or_default()
}

impl PgStore {
    /// The store over `pool` (the plugin's schema migrated), with the default retention.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self::with_retention(pool, crate::rollup::Retention::default())
    }

    /// The store over `pool`, reading hours before `retention`'s minute horizon.
    #[must_use]
    pub const fn with_retention(pool: PgPool, retention: crate::rollup::Retention) -> Self {
        Self { pool, retention }
    }
}

#[async_trait]
impl MetricsStore for PgStore {
    fn kind(&self) -> &'static str {
        "pg"
    }

    async fn write(
        &self,
        batch: &MetricBatch,
        quota: &dyn SeriesQuota,
    ) -> Result<WriteOutcome, OneError> {
        let mut outcome = WriteOutcome::default();
        let mut tx = self.pool.begin().await.map_err(pg)?;
        for sample in &batch.samples {
            if catalogue::check(&sample.name, &sample.labels).is_err() || !sample.value.is_sound() {
                outcome.refused += 1;
                continue;
            }
            let workspace = sample.workspace.to_string();
            let key = labels_key(&sample.labels);
            let existing: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM p_observe.series
                  WHERE workspace_id = $1 AND name = $2 AND labels_key = $3",
            )
            .bind(&workspace)
            .bind(&sample.name)
            .bind(&key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(pg)?;
            let id = if let Some(id) = existing {
                sqlx::query(
                    "UPDATE p_observe.series SET last_seen_at = greatest(last_seen_at, $2)
                      WHERE id = $1",
                )
                .bind(id)
                .bind(batch.at)
                .execute(&mut *tx)
                .await
                .map_err(pg)?;
                id
            } else {
                if let Some(max) = quota.max_series(sample.workspace) {
                    let held: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM p_observe.series WHERE workspace_id = $1",
                    )
                    .bind(&workspace)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(pg)?;
                    if u64::try_from(held).unwrap_or(u64::MAX) >= max {
                        outcome.over_quota += 1;
                        continue;
                    }
                }
                sqlx::query_scalar(
                    "INSERT INTO p_observe.series (workspace_id, name, labels, labels_key, last_seen_at)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT (workspace_id, name, labels_key)
                       DO UPDATE SET last_seen_at = greatest(p_observe.series.last_seen_at, $5)
                     RETURNING id",
                )
                .bind(&workspace)
                .bind(&sample.name)
                .bind(serde_json::to_value(&sample.labels).unwrap_or_default())
                .bind(&key)
                .bind(batch.at)
                .fetch_one(&mut *tx)
                .await
                .map_err(pg)?
            };
            // A minute written twice keeps the second.
            let v = &sample.value;
            sqlx::query(
                "INSERT INTO p_observe.samples_1m (series_id, minute, avg, min, max, last, count)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (series_id, minute) DO UPDATE
                   SET avg = EXCLUDED.avg, min = EXCLUDED.min, max = EXCLUDED.max,
                       last = EXCLUDED.last, count = EXCLUDED.count",
            )
            .bind(id)
            .bind(batch.at)
            .bind(v.avg)
            .bind(v.min)
            .bind(v.max)
            .bind(v.last)
            .bind(i16::try_from(v.count).unwrap_or(i16::MAX))
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
            outcome.accepted += 1;
        }
        tx.commit().await.map_err(pg)?;
        Ok(outcome)
    }

    async fn query(&self, query: &MetricQuery) -> Result<QueryResult, OneError> {
        query.validate()?;
        // Minutes inside the minute retention, hours before it.
        let horizon = self.retention.minute_horizon(OffsetDateTime::now_utc());
        let rows = sqlx::query(
            "SELECT s.labels, m.minute, m.avg, m.min, m.max, m.last, m.count
               FROM p_observe.samples_1m m JOIN p_observe.series s ON s.id = m.series_id
              WHERE s.workspace_id = $1 AND s.name = $2
                AND m.minute >= greatest($3, $5) AND m.minute < $4
             UNION ALL
             SELECT s.labels, h.hour, h.avg, h.min, h.max, h.last, h.count
               FROM p_observe.samples_1h h JOIN p_observe.series s ON s.id = h.series_id
              WHERE s.workspace_id = $1 AND s.name = $2
                AND h.hour >= $3 AND h.hour < least($4, $5)",
        )
        .bind(query.workspace.to_string())
        .bind(&query.series)
        .bind(query.from)
        .bind(query.to)
        .bind(horizon)
        .fetch_all(&self.pool)
        .await
        .map_err(pg)?;
        let mut minutes = Vec::with_capacity(rows.len());
        for r in rows {
            let labels: serde_json::Value = r.try_get("labels").map_err(pg)?;
            let count: i16 = r.try_get("count").map_err(pg)?;
            minutes.push(StoredMinute {
                labels: serde_json::from_value(labels).unwrap_or_default(),
                at: r.try_get("minute").map_err(pg)?,
                value: Aggregate {
                    avg: r.try_get("avg").map_err(pg)?,
                    min: r.try_get("min").map_err(pg)?,
                    max: r.try_get("max").map_err(pg)?,
                    last: r.try_get("last").map_err(pg)?,
                    count: u16::try_from(count).unwrap_or(0),
                },
            });
        }
        Ok(evaluate(query, &minutes))
    }

    async fn series(
        &self,
        workspace: WorkspaceId,
        name: Option<&str>,
        matchers: &[Matcher],
    ) -> Result<Vec<SeriesInfo>, OneError> {
        let rows = sqlx::query(
            "SELECT name, labels, last_seen_at FROM p_observe.series
              WHERE workspace_id = $1 AND ($2::text IS NULL OR name = $2)
              ORDER BY name, labels_key",
        )
        .bind(workspace.to_string())
        .bind(name)
        .fetch_all(&self.pool)
        .await
        .map_err(pg)?;
        let mut out = Vec::new();
        for r in rows {
            let labels: BTreeMap<String, String> =
                serde_json::from_value(r.try_get("labels").map_err(pg)?).unwrap_or_default();
            if !matchers.iter().all(|m| m.matches(&labels)) {
                continue;
            }
            let last_seen: OffsetDateTime = r.try_get("last_seen_at").map_err(pg)?;
            out.push(SeriesInfo {
                name: r.try_get("name").map_err(pg)?,
                labels,
                last_seen,
            });
        }
        Ok(out)
    }

    async fn delete_workspace(&self, workspace: WorkspaceId) -> Result<u64, OneError> {
        let gone = sqlx::query("DELETE FROM p_observe.series WHERE workspace_id = $1")
            .bind(workspace.to_string())
            .execute(&self.pool)
            .await
            .map_err(pg)?
            .rows_affected();
        sqlx::query("DELETE FROM p_observe.traffic_top WHERE workspace_id = $1")
            .bind(workspace.to_string())
            .execute(&self.pool)
            .await
            .map_err(pg)?;
        Ok(gone)
    }

    async fn write_top(
        &self,
        minute: OffsetDateTime,
        counts: &[TopCount],
    ) -> Result<u64, OneError> {
        // One row per key in the statement: the same key twice in a minute is summed first.
        let mut sums: BTreeMap<(String, &str, &str, &str), i64> = BTreeMap::new();
        for c in counts {
            if c.host.is_empty() || c.host.len() > 253 || c.key.is_empty() {
                continue;
            }
            let n = sums
                .entry((
                    c.workspace.to_string(),
                    c.host.as_str(),
                    c.kind.as_str(),
                    traffic::cut_key(&c.key),
                ))
                .or_default();
            *n = n.saturating_add(i64::try_from(c.count).unwrap_or(i64::MAX));
        }
        if sums.is_empty() {
            return Ok(0);
        }
        let mut columns: (Vec<String>, Vec<&str>, Vec<&str>, Vec<&str>, Vec<i64>) =
            Default::default();
        for ((workspace, host, kind, key), n) in sums {
            columns.0.push(workspace);
            columns.1.push(host);
            columns.2.push(kind);
            columns.3.push(key);
            columns.4.push(n);
        }
        let kept = sqlx::query(
            "INSERT INTO p_observe.traffic_top (workspace_id, host, kind, hour, key, count)
             SELECT w, h, k, date_trunc('hour', $6::timestamptz), key, n
               FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::bigint[])
                    AS t(w, h, k, key, n)
             ON CONFLICT (workspace_id, host, kind, hour, key)
               DO UPDATE SET count = p_observe.traffic_top.count + EXCLUDED.count",
        )
        .bind(&columns.0)
        .bind(&columns.1)
        .bind(&columns.2)
        .bind(&columns.3)
        .bind(&columns.4)
        .bind(minute)
        .execute(&self.pool)
        .await
        .map_err(pg)?
        .rows_affected();
        Ok(kept)
    }

    async fn top(&self, query: &TopQuery) -> Result<Vec<TopRow>, OneError> {
        query.validate()?;
        let rows = sqlx::query(
            "SELECT key, sum(count)::bigint AS n FROM p_observe.traffic_top
              WHERE workspace_id = $1 AND host = $2 AND kind = $3
                AND hour >= date_trunc('hour', $4::timestamptz) AND hour < $5
              GROUP BY key
              ORDER BY n DESC, key
              LIMIT $6",
        )
        .bind(query.workspace.to_string())
        .bind(&query.host)
        .bind(query.kind.as_str())
        .bind(query.from)
        .bind(query.to)
        .bind(i64::try_from(query.limit).unwrap_or(50))
        .fetch_all(&self.pool)
        .await
        .map_err(pg)?;
        rows.iter()
            .map(|r| {
                let n: i64 = r.try_get("n").map_err(pg)?;
                Ok(TopRow {
                    key: r.try_get("key").map_err(pg)?,
                    count: u64::try_from(n).unwrap_or(0),
                })
            })
            .collect()
    }
}
