//! What an unset variable leaves behind (spec 030 / H09 decisions 12 and 20). Unsetting a
//! variable keeps its row as a tombstone and its secret value in the backend, so releases that
//! pin it keep working. Thirty days later the `secrets.variables_purge` schedule removes the
//! value from its backend and then the row; the backend's own retention removes the kept
//! versions after that.

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_secrets_api::config::RETIRED_KEPT;
use ever_one_secrets_api::{SLOT_ENVIRONMENT, SecretTarget};
use serde_json::Value;
use sqlx::Row;

use crate::Deps;
use crate::vars::pg;

/// The job's kind.
pub(crate) const PURGE_JOB: &str = "secrets.variables_purge";

/// How long an unset variable's value outlives it.
const KEEP_DAYS: i32 = 30;

/// How many tombstones one run removes (the next run takes the rest).
const BATCH: i64 = 500;

/// The daily purge.
pub(crate) struct Purge(pub(crate) Deps);

#[async_trait]
impl JobHandler for Purge {
    fn kind(&self) -> &'static str {
        PURGE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match purge(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// Removes the tombstones past retention, each after its value; how many went.
pub(crate) async fn purge(deps: &Deps) -> Result<u64, OneError> {
    // Where replaced or removed values were is kept as long as the contract says, then forgotten:
    // it never held a value.
    let kept_days = i32::try_from(RETIRED_KEPT.as_secs() / 86_400).unwrap_or(i32::MAX);
    sqlx::query(
        "DELETE FROM p_secrets.retired_values WHERE retired_at < now() - make_interval(days => $1)",
    )
    .bind(kept_days)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    // Read first, then act: no connection is held across a backend call.
    let rows = sqlx::query(
        "SELECT id, workspace_id, name, backend FROM p_secrets.variables
          WHERE deleted_at < now() - make_interval(days => $1)
          ORDER BY deleted_at
          LIMIT $2",
    )
    .bind(KEEP_DAYS)
    .bind(BATCH)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut purged = 0;
    for row in rows {
        let id: String = row.try_get("id").map_err(pg)?;
        let workspace: String = row.try_get("workspace_id").map_err(pg)?;
        let name: String = row.try_get("name").map_err(pg)?;
        let backend: Option<String> = row.try_get("backend").map_err(pg)?;
        if let Some(backend) = backend {
            let Ok(workspace) = workspace.parse::<WorkspaceId>() else {
                continue;
            };
            // A backend that is gone or refuses keeps the tombstone: the next run tries again.
            let Some(b) = deps.backends.get(&backend) else {
                continue;
            };
            let target = SecretTarget {
                workspace,
                project: None,
                actor: None,
                slot: Some(id.clone()),
            };
            if b.delete(&target, SLOT_ENVIRONMENT, &name).await.is_err() {
                continue;
            }
        }
        purged +=
            sqlx::query("DELETE FROM p_secrets.variables WHERE id = $1 AND deleted_at IS NOT NULL")
                .bind(&id)
                .execute(&deps.pool)
                .await
                .map_err(pg)?
                .rows_affected();
    }
    Ok(purged)
}
