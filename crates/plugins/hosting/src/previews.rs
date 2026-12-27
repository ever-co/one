//! Per-ref previews' quiet period (spec 001 D17; rule R151; spec 012 §3.5): a preview ref's site
//! that has not been deployed for `preview_ttl_days` is removed, objects and all, and `deployments`
//! is told (`hosting.preview_removed`, naming the render removed) so it forgets that pointer. The
//! ref's host stays reserved: deploying it again brings the same URL back. Environments are never
//! removed here.
//!
//! The Kubernetes objects go first and the row only after every one is gone, so a failed delete
//! is retried by the next run instead of leaving a site running with no row. A deploy that lands
//! in between keeps its row (the delete is guarded by the quiet period) and gets its objects back.

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::{PreviewRef, SiteAlias};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde_json::{Value, json};
use sqlx::Row;

use crate::manifests::site_name;
use crate::{Deps, pg};

/// The job kind.
pub(crate) const REAP_JOB: &str = "hosting.previews_reap";

/// Removes one site's Kubernetes objects; `false` at the first one that is not removed (logged),
/// so the caller keeps the site's row and tries again later rather than leaving objects with no
/// row, and an unreachable cluster costs one timeout, not five.
pub(crate) async fn remove_objects(
    deps: &Deps,
    project_id: &str,
    env: &str,
    ref_key: &str,
) -> bool {
    let name = site_name(project_id, env, ref_key);
    let ns = &deps.settings.namespace;
    for path in [
        format!("/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses/{name}"),
        format!("/apis/networking.k8s.io/v1/namespaces/{ns}/networkpolicies/{name}"),
        format!("/api/v1/namespaces/{ns}/services/{name}"),
        format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}"),
        format!("/api/v1/namespaces/{ns}/secrets/{name}"),
    ] {
        if let Err(e) = deps.kube.delete(&path).await {
            tracing::warn!(%path, error = %e, "hosting: a site object was not removed yet");
            return false;
        }
    }
    true
}

/// The job.
pub(crate) struct Reap(pub(crate) Deps);

#[async_trait]
impl JobHandler for Reap {
    fn kind(&self) -> &'static str {
        REAP_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        // Deleted projects' sites the events missed, then the quiet previews.
        crate::removed::sweep(&self.0).await;
        match reap(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// Removes the previews past their quiet period; returns how many.
pub(crate) async fn reap(deps: &Deps) -> Result<usize, OneError> {
    let days = i32::try_from(deps.settings.preview_ttl_days.max(1)).unwrap_or(i32::MAX);
    let due = sqlx::query(
        "SELECT project_id, env, ref_key, workspace_id, render_id FROM p_hosting.sites
          WHERE ref_key <> '' AND last_deployed_at < now() - make_interval(days => $1)
          ORDER BY last_deployed_at LIMIT 100",
    )
    .bind(days)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut removed = 0;
    for r in &due {
        let project_id: String = r.try_get("project_id").map_err(pg)?;
        let env: String = r.try_get("env").map_err(pg)?;
        let ref_key: String = r.try_get("ref_key").map_err(pg)?;
        let workspace: String = r.try_get("workspace_id").map_err(pg)?;
        let render_id: String = r.try_get("render_id").map_err(pg)?;
        if !remove_objects(deps, &project_id, &env, &ref_key).await {
            // The row stays, so the next run tries again.
            continue;
        }
        // Then the row, only while it is still quiet: a deploy that just landed keeps it.
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        let gone = sqlx::query(
            "DELETE FROM p_hosting.sites
              WHERE project_id = $1 AND env = $2 AND ref_key = $3
                AND last_deployed_at < now() - make_interval(days => $4)
             RETURNING logs_token",
        )
        .bind(&project_id)
        .bind(&env)
        .bind(&ref_key)
        .bind(days)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        let Some(gone) = gone else {
            drop(tx);
            // A deploy landed while the objects went: it keeps its row, and gets them back.
            if let Ok(project) = deps.projects.by_id(&project_id).await {
                let alias = SiteAlias {
                    environment: env.clone(),
                    preview: PreviewRef::from_key(&ref_key),
                };
                // A site marked for removal meanwhile is not applied: logged, and the run goes on.
                if let Err(e) = deps.apply_site(&project, &alias).await {
                    tracing::warn!(error = %e, project = %project_id, "hosting: a preview kept by a late deploy was not re-applied");
                }
            }
            continue;
        };
        let logs_token: Option<String> = gone.try_get("logs_token").map_err(pg)?;
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("hosting:{workspace}"),
                "hosting.preview_removed",
                json!({ "project_id": project_id, "env": env, "ref_key": ref_key,
                        "render_id": render_id }),
            ),
        )
        .await
        .map_err(OneError::from)?;
        tx.commit().await.map_err(pg)?;
        // Its runtime is gone: so is its right to ship logs (best effort; a token left over
        // writes into a preview no one serves).
        if let Some(sealed) = logs_token.filter(|t| !t.is_empty()) {
            let alias = SiteAlias {
                environment: env.clone(),
                preview: PreviewRef::from_key(&ref_key),
            };
            let token = deps.open_token(&project_id, &alias, "logs", &sealed);
            if !token.is_empty()
                && let Err(e) = deps.logs.revoke_ingest_token(&token).await
            {
                tracing::warn!(error = %e, project = %project_id, "hosting: a removed preview's log token was not revoked");
            }
        }
        tracing::info!(project = %project_id, %env, %ref_key, "hosting: preview removed after its quiet period");
        removed += 1;
    }
    Ok(removed)
}
