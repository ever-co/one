//! The core's own upkeep, run by every worker: what no plugin may do because it touches the core's
//! tables (spec 010: no plugin reads or alters `one_job`).
//!
//! - Every 15 minutes, the job queue keeps no mail it is done with. A sent message keeps only its
//!   tag. The mail handler already leaves it so (its `done_payload`, which the worker applies),
//!   and this catches mail sent before that, or by an older build during a rollout. A parked
//!   message in plain text (queued before mail was sealed) is never sent, so it keeps only its tag
//!   too. Sealed parked mail is left for `ever-one reseal`. Batched on the partial index
//!   `one_job_mail_unstripped`, so a backlog never holds one long lock and the pass never scans
//!   the queue's whole history.

use std::time::Duration;

use ever_one_db::{DbError, PgPool};
use tokio_util::sync::CancellationToken;

/// How often the upkeep runs.
const EVERY: Duration = Duration::from_mins(15);
/// Messages one statement strips, and the most statements one pass issues.
const STRIP_BATCH: i64 = 500;
const STRIP_BATCHES: usize = 200;

/// Runs the upkeep until cancelled. Several workers may run it at once: each batch skips the rows
/// another holds.
pub(crate) async fn run(pool: PgPool, cancel: CancellationToken) {
    loop {
        match strip_done_mail(&pool).await {
            Ok(0) => {}
            Ok(stripped) => {
                tracing::info!(
                    stripped,
                    "housekeeping: mail the queue was done with stripped"
                );
            }
            Err(error) => tracing::warn!(%error, "housekeeping: mail not stripped"),
        }
        tokio::select! {
            () = tokio::time::sleep(EVERY) => {},
            () = cancel.cancelled() => return,
        }
    }
}

/// Strips up to `STRIP_BATCH * STRIP_BATCHES` messages, oldest first; how many it stripped. The
/// kind is written out (not bound), so the planner matches the partial index's predicate.
pub(crate) async fn strip_done_mail(pool: &PgPool) -> Result<u64, DbError> {
    let mut stripped = 0;
    for _ in 0..STRIP_BATCHES {
        let batch = sqlx::query(
            "UPDATE one_job SET payload = jsonb_build_object('tag', payload -> 'tag')
              WHERE id IN (
                SELECT id FROM one_job
                 WHERE kind = 'mail.send' AND (payload ? 'sealed' OR payload ? 'to')
                   AND (completed_at IS NOT NULL
                        OR (parked_at IS NOT NULL AND NOT payload ? 'sealed'))
                 ORDER BY id
                 LIMIT $1
                 FOR UPDATE SKIP LOCKED)",
        )
        .bind(STRIP_BATCH)
        .execute(pool)
        .await
        .map_err(DbError::sql)?
        .rows_affected();
        stripped += batch;
        if batch < STRIP_BATCH.unsigned_abs() {
            break;
        }
    }
    Ok(stripped)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_pass_names_the_mail_job_the_index_names() {
        assert_eq!(ever_one_mail_api::SEND_JOB, "mail.send");
    }
}
