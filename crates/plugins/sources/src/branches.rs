//! Branch pushes per project (spec 033 / H12 decision 7): every verified push of a branch becomes
//! one `source.branch` per project that has healthy bindings on the repository, whatever branch
//! those bindings follow. A deleted branch says `deleted`. It decides nothing: which branches open
//! a preview is the `previews` plugin's. Branch names are data only.

use std::collections::BTreeMap;

use ever_one_core::OneError;
use ever_one_vcs_api::source::is_zero_sha;
use ever_one_vcs_api::{Push, PushDetails};
use serde_json::json;

use crate::Deps;
use crate::ops::{publish, rfc3339_now, short};
use crate::store::{self, Binding};

/// Forwards one branch push to every project with healthy bindings on its repository.
///
/// # Errors
/// Storage failures (the consumer retries the event).
pub(crate) async fn route_branch(
    deps: &Deps,
    push: &Push,
    details: &PushDetails,
) -> Result<(), OneError> {
    let Some(branch) = push.git_ref.strip_prefix("refs/heads/") else {
        return Ok(());
    };
    let bindings = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::bindings_for_repo(
            &mut conn,
            &push.host,
            details.repo_id.as_deref(),
            &push.owner,
            &push.repo,
            push.workspace,
        )
        .await?
    };
    let mut projects: BTreeMap<(String, String), Vec<Binding>> = BTreeMap::new();
    for b in bindings {
        if b.health == "ok" || b.health == "webhook_failing" {
            projects
                .entry((b.workspace_id.clone(), b.project_id.clone()))
                .or_default()
                .push(b);
        }
    }
    let deleted = is_zero_sha(&push.head_sha);
    for ((workspace_id, project_id), list) in projects {
        let workspace = workspace_id
            .parse()
            .map_err(|_| OneError::internal("a binding row's workspace is not a workspace id"))?;
        let resource_ids: Vec<&String> = list.iter().map(|b| &b.resource_id).collect();
        let mut tx = deps.pool.begin().await.map_err(store::pg)?;
        let fresh = sqlx::query(
            "INSERT INTO p_sources.branch_deliveries (project_id, delivery) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(&project_id)
        .bind(&push.delivery)
        .execute(&mut *tx)
        .await
        .map_err(store::pg)?
        .rows_affected()
            == 1;
        if fresh {
            publish(
                &mut tx,
                workspace,
                "source.branch",
                json!({
                    "workspace_id": workspace_id,
                    "project_id": project_id,
                    "resource_ids": resource_ids,
                    "kind": "git",
                    "branch": branch,
                    "commit": if deleted { None } else { Some(&push.head_sha) },
                    "commit_short": (!deleted).then(|| short(&push.head_sha)),
                    "deleted": deleted,
                    "delivery": push.delivery,
                    "at": rfc3339_now(),
                }),
            )
            .await?;
        }
        tx.commit().await.map_err(store::pg)?;
    }
    Ok(())
}
