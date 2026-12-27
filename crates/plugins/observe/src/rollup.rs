//! Hourly rollups and retention (spec 037 / H16 decision 17): the job
//! `observe.rollup` (hourly) sums each finished hour of `samples_1m` into `samples_1h` (the
//! count-weighted mean, the lowest, the highest, the hour's last minute's last, the count), then
//! deletes minutes older than `minute_retention_days` (14 by default) and hours older than
//! `hour_retention_days` (400), and traffic top lists with the hours, in slices. Reads use
//! minutes inside the minute retention and hours before it.

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;
use time::OffsetDateTime;

/// The job.
pub const ROLLUP_JOB: &str = "observe.rollup";

/// Rows deleted per statement.
const SLICE: i64 = 5_000;

/// How long each resolution is kept.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Retention {
    /// Days of minutes.
    pub minute_retention_days: i64,
    /// Days of hours.
    pub hour_retention_days: i64,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            minute_retention_days: 14,
            hour_retention_days: 400,
        }
    }
}

impl Retention {
    /// The oldest minute kept at `now`: reads before it use hours.
    #[must_use]
    pub fn minute_horizon(&self, now: OffsetDateTime) -> OffsetDateTime {
        now - time::Duration::days(self.minute_retention_days.clamp(1, 90))
    }
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

/// Sums every finished hour not summed yet, from `since` (or the oldest minute) to the hour
/// before `now`'s; how many hourly rows were written.
///
/// # Errors
/// Storage failures.
pub async fn roll_up(pool: &PgPool, now: OffsetDateTime) -> Result<u64, OneError> {
    let done = sqlx::query(
        "INSERT INTO p_observe.samples_1h (series_id, hour, avg, min, max, last, count)
         SELECT series_id, date_trunc('hour', minute) AS hour,
                sum(avg * count) / nullif(sum(count), 0), min(min), max(max),
                (array_agg(last ORDER BY minute DESC))[1], least(sum(count), 32767)::smallint
           FROM p_observe.samples_1m
          WHERE minute < date_trunc('hour', $1::timestamptz)
            AND minute >= coalesce(
                  (SELECT max(hour) + interval '1 hour' FROM p_observe.samples_1h),
                  '-infinity'::timestamptz)
          GROUP BY series_id, date_trunc('hour', minute)
         ON CONFLICT (series_id, hour) DO UPDATE
           SET avg = EXCLUDED.avg, min = EXCLUDED.min, max = EXCLUDED.max,
               last = EXCLUDED.last, count = EXCLUDED.count",
    )
    .bind(now)
    .execute(pool)
    .await
    .map_err(pg)?
    .rows_affected();
    Ok(done)
}

/// Deletes what is past retention at `now`, in slices; how many rows went.
///
/// # Errors
/// Storage failures.
pub async fn prune(
    pool: &PgPool,
    retention: Retention,
    now: OffsetDateTime,
) -> Result<u64, OneError> {
    let mut gone = 0;
    let minutes_before = retention.minute_horizon(now);
    let hours_before = now - time::Duration::days(retention.hour_retention_days.clamp(1, 3_650));
    for (sql, before) in [
        (
            "DELETE FROM p_observe.samples_1m WHERE (series_id, minute) IN (
                SELECT series_id, minute FROM p_observe.samples_1m WHERE minute < $1 LIMIT $2)",
            minutes_before,
        ),
        (
            "DELETE FROM p_observe.samples_1h WHERE (series_id, hour) IN (
                SELECT series_id, hour FROM p_observe.samples_1h WHERE hour < $1 LIMIT $2)",
            hours_before,
        ),
        (
            "DELETE FROM p_observe.traffic_top WHERE ctid IN (
                SELECT ctid FROM p_observe.traffic_top WHERE hour < $1 LIMIT $2)",
            hours_before,
        ),
        (
            "DELETE FROM p_observe.events WHERE id IN (
                SELECT id FROM p_observe.events WHERE occurred_at < $1 LIMIT $2)",
            now - time::Duration::days(crate::events::KEEP_DAYS),
        ),
    ] {
        for _ in 0..200 {
            let n = sqlx::query(sql)
                .bind(before)
                .bind(SLICE)
                .execute(pool)
                .await
                .map_err(pg)?
                .rows_affected();
            gone += n;
            if n == 0 {
                break;
            }
        }
    }
    // A series with nothing left goes too.
    gone += sqlx::query(
        "DELETE FROM p_observe.series s WHERE s.last_seen_at < $1
            AND NOT EXISTS (SELECT 1 FROM p_observe.samples_1h h WHERE h.series_id = s.id)
            AND NOT EXISTS (SELECT 1 FROM p_observe.samples_1m m WHERE m.series_id = s.id)",
    )
    .bind(minutes_before)
    .execute(pool)
    .await
    .map_err(pg)?
    .rows_affected();
    Ok(gone)
}

/// `observe.rollup`.
pub struct Rollup {
    /// The plugin's pool.
    pub pool: PgPool,
    /// Its retention.
    pub retention: Retention,
}

#[async_trait]
impl JobHandler for Rollup {
    fn kind(&self) -> &'static str {
        ROLLUP_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let now = OffsetDateTime::now_utc();
        if let Err(e) = roll_up(&self.pool, now).await {
            return JobOutcome::Retry(e.to_string());
        }
        match prune(&self.pool, self.retention, now).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}
