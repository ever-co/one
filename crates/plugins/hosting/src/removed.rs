//! A deleted project's (or team's) sites stop serving. Without this its Kubernetes objects kept
//! running, publicly, after the project was gone.
//!
//! Two ways in: the `project.deleted` and `team.deleted` events, and a sweep in the hourly reaper
//! job for whatever the events miss (an event dead-lettered while the cluster was down, a project
//! deleted before this shipped, an account deletion that removes a personal workspace without
//! `team.deleted`, a build that went live after the team was deleted).
//!
//! For each site the objects go first and the row only after every one is gone (as the preview
//! reaper does), and only while no deploy has landed since it was read. Its log-ingest token is
//! revoked. A project's hosts and custom domains are released only once all its sites are gone, so
//! another project never reserves a host an old Ingress still claims. Renders and their artifacts
//! are left as they are.

use std::collections::BTreeSet;

use async_trait::async_trait;
use ever_one_core::{Event, OneError};
use ever_one_deploy_api::{PreviewRef, SiteAlias};
use ever_one_plugin_api::EventConsumer;
use serde_json::Value;
use sqlx::Row;
use time::OffsetDateTime;

use crate::previews::remove_objects;
use crate::{Deps, pg};

/// Whose sites to remove.
pub(crate) enum Gone {
    /// A deleted project.
    Project(String),
    /// A deleted workspace (team or personal): every project in it.
    Workspace(String),
}

/// Consumes `project.deleted` and `team.deleted`.
pub(crate) struct Removed(pub(crate) Deps);

#[async_trait]
impl EventConsumer for Removed {
    fn name(&self) -> &'static str {
        "hosting.removed"
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(event_type, "project.deleted" | "team.deleted")
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let gone = if event.event_type == "project.deleted" {
            let Some(id) = event.data.get("id").and_then(Value::as_str) else {
                return Ok(());
            };
            Gone::Project(id.to_owned())
        } else {
            let Some(workspace) = event.topic.strip_prefix("team:") else {
                return Ok(());
            };
            Gone::Workspace(workspace.to_owned())
        };
        let left = remove_sites(&self.0, &gone).await?;
        if left > 0 {
            // Retried by the consumer; past its retries, the reaper's sweep finishes the job.
            return Err(OneError::internal(format!(
                "{left} site(s) are not removed yet; retrying"
            )));
        }
        Ok(())
    }
}

/// Removes `gone`'s sites; returns how many are left. Stops at the first site it cannot finish,
/// so an unreachable cluster costs one site's timeouts, not every site's.
pub(crate) async fn remove_sites(deps: &Deps, gone: &Gone) -> Result<usize, OneError> {
    let (sql, key) = match gone {
        Gone::Project(id) => (
            "SELECT project_id, env, ref_key, last_deployed_at FROM p_hosting.sites
              WHERE project_id = $1",
            id,
        ),
        Gone::Workspace(ws) => (
            "SELECT project_id, env, ref_key, last_deployed_at FROM p_hosting.sites
              WHERE workspace_id = $1",
            ws,
        ),
    };
    let sites = sqlx::query(sql)
        .bind(key)
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?;
    let mut projects: BTreeSet<String> = BTreeSet::new();
    if let Gone::Project(id) = gone {
        projects.insert(id.clone());
    }
    let mut left = 0;
    for (i, site) in sites.iter().enumerate() {
        let project_id: String = site.try_get("project_id").map_err(pg)?;
        let env: String = site.try_get("env").map_err(pg)?;
        let ref_key: String = site.try_get("ref_key").map_err(pg)?;
        let deployed: OffsetDateTime = site.try_get("last_deployed_at").map_err(pg)?;
        projects.insert(project_id.clone());
        // Marked first: an apply from here on writes nothing, or takes back what it wrote.
        sqlx::query(
            "UPDATE p_hosting.sites SET removing_at = COALESCE(removing_at, now())
              WHERE project_id = $1 AND env = $2 AND ref_key = $3",
        )
        .bind(&project_id)
        .bind(&env)
        .bind(&ref_key)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
        if !remove_objects(deps, &project_id, &env, &ref_key).await {
            left = sites.len() - i;
            break;
        }
        // Only the row as it was read: a deploy that landed meanwhile brought its objects back,
        // so the row stays and the next pass removes them again.
        let token: Option<Option<String>> = sqlx::query_scalar(
            "DELETE FROM p_hosting.sites
              WHERE project_id = $1 AND env = $2 AND ref_key = $3 AND last_deployed_at = $4
             RETURNING logs_token",
        )
        .bind(&project_id)
        .bind(&env)
        .bind(&ref_key)
        .bind(deployed)
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?;
        let Some(token) = token else {
            left = sites.len() - i;
            break;
        };
        revoke(deps, &project_id, &env, &ref_key, token).await;
        tracing::info!(project = %project_id, %env, %ref_key, "hosting: a deleted project's site removed");
    }
    // Hosts and domains go only with the last site of their project.
    let projects: Vec<String> = projects.into_iter().collect();
    let still: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT project_id FROM p_hosting.sites WHERE project_id = ANY($1)",
    )
    .bind(&projects)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let done: Vec<String> = projects
        .into_iter()
        .filter(|p| !still.contains(p))
        .collect();
    for sql in [
        "DELETE FROM p_hosting.hosts WHERE project_id = ANY($1)",
        "DELETE FROM p_hosting.domains WHERE project_id = ANY($1)",
    ] {
        sqlx::query(sql)
            .bind(&done)
            .execute(&deps.pool)
            .await
            .map_err(pg)?;
    }
    if let Gone::Workspace(ws) = gone
        && left == 0
    {
        for sql in [
            "DELETE FROM p_hosting.domains WHERE workspace_id = $1",
            "DELETE FROM p_hosting.domain_failures WHERE workspace_id = $1",
        ] {
            sqlx::query(sql)
                .bind(ws)
                .execute(&deps.pool)
                .await
                .map_err(pg)?;
        }
    }
    Ok(left)
}

/// Revokes a removed site's log-ingest token (best effort, logged).
async fn revoke(deps: &Deps, project_id: &str, env: &str, ref_key: &str, token: Option<String>) {
    let Some(sealed) = token.filter(|t| !t.is_empty()) else {
        return;
    };
    let alias = SiteAlias {
        environment: env.to_owned(),
        preview: PreviewRef::from_key(ref_key),
    };
    let plain = deps.open_token(project_id, &alias, "logs", &sealed);
    if plain.is_empty() {
        tracing::warn!(project = %project_id, "hosting: a removed site's log token did not open; not revoked");
    } else if let Err(e) = deps.logs.revoke_ingest_token(&plain).await {
        tracing::warn!(error = %e, project = %project_id, "hosting: a removed site's log token was not revoked");
    }
}

/// Failures a sweep tolerates before it stops (the cluster is then likely unreachable): one site
/// that always fails never blocks the rest.
const SWEEP_FAILURES: usize = 3;

/// What the events missed: sites of deleted workspaces, and of projects that no longer exist or
/// whose workspace is deleted (every project with a site, a host or a domain is checked, in pages:
/// a deploy or a domain event that lands after the teardown, a reaped preview or a render that
/// never went live can leave a host or a domain with no site to remove). Run by the hourly reaper;
/// a failure is logged and left for the next run.
pub(crate) async fn sweep(deps: &Deps) {
    let mut gone: Vec<Gone> = match sqlx::query_scalar::<_, String>(
        "SELECT x.workspace_id FROM (
             SELECT workspace_id FROM p_hosting.sites
             UNION SELECT workspace_id FROM p_hosting.domains
             UNION SELECT workspace_id FROM p_hosting.domain_failures
         ) x JOIN one_workspaces w ON w.id = x.workspace_id
          WHERE w.deleted_at IS NOT NULL ORDER BY x.workspace_id",
    )
    .fetch_all(&deps.pool)
    .await
    {
        Ok(ws) => ws.into_iter().map(Gone::Workspace).collect(),
        Err(e) => {
            tracing::warn!(error = %e, "hosting: the deleted-workspace sweep could not read");
            Vec::new()
        }
    };
    let mut after = String::new();
    loop {
        // Each branch is cut at 500 too: the first 500 of the union are among them, and each
        // walks its `project_id` index and stops instead of reading the whole table.
        let page: Vec<String> = match sqlx::query_scalar(
            "SELECT project_id FROM (
                 (SELECT DISTINCT project_id FROM p_hosting.sites WHERE project_id > $1
                   ORDER BY project_id LIMIT 500)
                 UNION (SELECT DISTINCT project_id FROM p_hosting.hosts WHERE project_id > $1
                   ORDER BY project_id LIMIT 500)
                 UNION (SELECT DISTINCT project_id FROM p_hosting.domains WHERE project_id > $1
                   ORDER BY project_id LIMIT 500)
             ) p ORDER BY project_id LIMIT 500",
        )
        .bind(&after)
        .fetch_all(&deps.pool)
        .await
        {
            Ok(page) => page,
            Err(e) => {
                tracing::warn!(error = %e, "hosting: the deleted-project sweep could not read");
                break;
            }
        };
        let Some(last) = page.last().cloned() else {
            break;
        };
        // A deleted workspace's projects stay in the registry (deleting a workspace only marks
        // it), so its hosts with no site row (a reaped preview, a render that never went live)
        // are found here, through the project's workspace.
        let mut live: Vec<(String, String)> = Vec::new();
        for project in page {
            match deps.projects.by_id(&project).await {
                Err(OneError::NotFound(_)) => gone.push(Gone::Project(project)),
                Ok(p) => live.push((project, p.workspace.to_string())),
                Err(_) => {}
            }
        }
        let workspaces: Vec<String> = live.iter().map(|(_, ws)| ws.clone()).collect();
        match sqlx::query_scalar::<_, String>(
            "SELECT id FROM one_workspaces WHERE id = ANY($1) AND deleted_at IS NOT NULL",
        )
        .bind(&workspaces)
        .fetch_all(&deps.pool)
        .await
        {
            Ok(deleted) => gone.extend(
                live.into_iter()
                    .filter(|(_, ws)| deleted.contains(ws))
                    .map(|(project, _)| Gone::Project(project)),
            ),
            Err(e) => {
                tracing::warn!(error = %e, "hosting: the deleted-workspace sweep could not read");
            }
        }
        after = last;
    }
    let mut failures = 0;
    for g in &gone {
        let failed = match remove_sites(deps, g).await {
            Ok(0) => false,
            Ok(left) => {
                tracing::warn!(
                    left,
                    "hosting: a deleted project's sites are not all removed yet"
                );
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "hosting: the sweep could not remove a deleted project's sites");
                true
            }
        };
        if failed {
            failures += 1;
            if failures >= SWEEP_FAILURES {
                // Likely an unreachable cluster: the next run tries again.
                break;
            }
        }
    }
}
