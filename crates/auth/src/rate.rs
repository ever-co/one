//! Fixed-window rate limiting in Postgres — the self-host default (no Valkey required).

use ever_one_db::{DbError, DbResult};
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

/// Records a hit on `bucket` in the current window; returns whether it is within `limit`.
///
/// # Errors
/// Storage failures.
pub async fn hit(
    conn: &mut PgConnection,
    bucket: &str,
    window_secs: i64,
    limit: i32,
    now: OffsetDateTime,
) -> DbResult<bool> {
    let ts = now.unix_timestamp();
    let start = ts - ts.rem_euclid(window_secs.max(1));
    let start = OffsetDateTime::from_unix_timestamp(start).map_err(DbError::sql)?;
    let hits: i32 = sqlx::query(
        "INSERT INTO one_rate_limits (bucket, window_start, hits) VALUES ($1, $2, 1)
         ON CONFLICT (bucket, window_start) DO UPDATE SET hits = one_rate_limits.hits + 1
         RETURNING hits",
    )
    .bind(bucket)
    .bind(start)
    .fetch_one(&mut *conn)
    .await
    .map_err(DbError::sql)?
    .try_get("hits")
    .map_err(DbError::sql)?;
    Ok(hits <= limit)
}

/// Like [`hit`], but the window slides: the previous window's hits count for the share of it that
/// still falls within the last `window_secs`. A burst just before a boundary and another just
/// after it cannot take twice the limit, as they can with fixed windows. A refused hit is still
/// counted (the caller is over the limit either way).
///
/// # Errors
/// Storage failures.
pub async fn hit_sliding(
    conn: &mut PgConnection,
    bucket: &str,
    window_secs: i64,
    limit: i32,
    now: OffsetDateTime,
) -> DbResult<bool> {
    let window = window_secs.max(1);
    let ts = now.unix_timestamp();
    let elapsed = ts.rem_euclid(window);
    let start = ts - elapsed;
    let previous = OffsetDateTime::from_unix_timestamp(start - window).map_err(DbError::sql)?;
    let current = OffsetDateTime::from_unix_timestamp(start).map_err(DbError::sql)?;
    let hits: i32 = sqlx::query(
        "INSERT INTO one_rate_limits (bucket, window_start, hits) VALUES ($1, $2, 1)
         ON CONFLICT (bucket, window_start) DO UPDATE SET hits = one_rate_limits.hits + 1
         RETURNING hits",
    )
    .bind(bucket)
    .bind(current)
    .fetch_one(&mut *conn)
    .await
    .map_err(DbError::sql)?
    .try_get("hits")
    .map_err(DbError::sql)?;
    let before: i32 = sqlx::query_scalar(
        "SELECT hits FROM one_rate_limits WHERE bucket = $1 AND window_start = $2",
    )
    .bind(bucket)
    .bind(previous)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?
    .unwrap_or(0);
    Ok(sliding(before, hits, elapsed, window) <= i64::from(limit))
}

/// The hits in the last `window` seconds, `elapsed` seconds into the current window: all of the
/// current window's, and the previous window's in proportion to how much of it is still inside.
fn sliding(before: i32, current: i32, elapsed: i64, window: i64) -> i64 {
    let window = window.max(1);
    let inside = window - elapsed.clamp(0, window);
    // Rounded up: a hit is never forgotten early.
    i64::from(current) + (i64::from(before.max(0)) * inside + window - 1) / window
}

/// Drops windows older than a day (run from a schedule).
///
/// # Errors
/// Storage failures.
pub async fn prune(conn: &mut PgConnection) -> DbResult<u64> {
    let result =
        sqlx::query("DELETE FROM one_rate_limits WHERE window_start < now() - interval '1 day'")
            .execute(&mut *conn)
            .await
            .map_err(DbError::sql)?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::sliding;

    #[test]
    fn the_previous_window_counts_for_what_is_still_inside() {
        assert_eq!(sliding(20, 0, 0, 3600), 20, "at the boundary, all of it");
        assert_eq!(
            sliding(20, 1, 1, 3600),
            21,
            "a second later, still all of it"
        );
        assert_eq!(sliding(20, 5, 1800, 3600), 15, "half way");
        assert_eq!(sliding(20, 5, 3599, 3600), 6);
        assert_eq!(sliding(0, 7, 10, 3600), 7);
    }
}
