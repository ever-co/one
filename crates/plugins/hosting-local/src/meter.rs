//! Serving time (spec 001 D18): every few minutes, each served environment's time since it was last
//! metered is published as `hosting.serving`; billing turns it into hosting minutes. Only whole
//! minutes are taken, so the remainder carries into the next run and nothing is lost or doubled.

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

/// The job kind.
pub(crate) const JOB: &str = "hosting-local.meter";

/// The job.
pub(crate) struct Meter(pub(crate) PgPool);

#[async_trait]
impl JobHandler for Meter {
    fn kind(&self) -> &'static str {
        JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match meter(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// A serving report's id: one per site and metered-up-to second. A preview ref's names the whole
/// ref key (billing deduplicates on the id, so a short hash could merge two refs' minutes).
fn serving_id(project: &str, env: &str, ref_key: &str, until: OffsetDateTime) -> String {
    let t = until.unix_timestamp();
    if ref_key.is_empty() {
        format!("hosting-local:{project}:{env}:{t}")
    } else {
        format!("hosting-local:{project}:{env}@{ref_key}:{t}")
    }
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

async fn meter(pool: &PgPool) -> Result<usize, OneError> {
    let mut tx = pool.begin().await.map_err(pg)?;
    let rows = sqlx::query(
        "WITH due AS (
             SELECT project_id, env, ref_key, COALESCE(metered_until, updated_at) AS since
               FROM p_hosting_local.sites
              WHERE COALESCE(metered_until, updated_at) <= now() - interval '15 minutes'
              ORDER BY 4 LIMIT 500 FOR UPDATE SKIP LOCKED)
         UPDATE p_hosting_local.sites s
            SET metered_until = due.since
                + floor(EXTRACT(EPOCH FROM now() - due.since) / 60) * interval '1 minute'
           FROM due
          WHERE s.project_id = due.project_id AND s.env = due.env AND s.ref_key = due.ref_key
         RETURNING s.project_id, s.env, s.ref_key, s.workspace_id, s.metered_until,
                   floor(EXTRACT(EPOCH FROM s.metered_until - due.since) / 60)::bigint AS minutes",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    for r in &rows {
        let project: String = r.try_get("project_id").map_err(pg)?;
        let env: String = r.try_get("env").map_err(pg)?;
        let ref_key: String = r.try_get("ref_key").map_err(pg)?;
        let workspace: String = r.try_get("workspace_id").map_err(pg)?;
        let until: OffsetDateTime = r.try_get("metered_until").map_err(pg)?;
        let minutes: i64 = r.try_get("minutes").map_err(pg)?;
        if minutes <= 0 {
            continue;
        }
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("hosting:{workspace}"),
                "hosting.serving",
                json!({
                    "id": serving_id(&project, &env, &ref_key, until),
                    "workspace_id": workspace, "project_id": project, "env": env,
                    "ref": Some(&ref_key).filter(|k| !k.is_empty()),
                    "minutes": minutes,
                }),
            ),
        )
        .await
        .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::serving_id;

    #[test]
    fn preview_refs_meter_separately() {
        let t = datetime!(2026-11-01 12:00 UTC);
        let env = serving_id("p1", "preview", "", t);
        assert_eq!(
            env,
            format!("hosting-local:p1:preview:{}", t.unix_timestamp()),
            "unchanged"
        );
        let a = serving_id("p1", "preview", "branch:feature/a", t);
        let b = serving_id("p1", "preview", "branch:feature/b", t);
        assert_ne!(a, env);
        assert_ne!(a, b);
        assert_eq!(
            a,
            serving_id("p1", "preview", "branch:feature/a", t),
            "stable"
        );
    }
}
