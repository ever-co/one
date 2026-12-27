//! Pull requests (spec 029 / H08 decision 22): consumer `sources.route_pr` forwards each verified
//! `vcs.pull_request` as one `source.pull_request` per project that has bindings on the
//! repository, with `from_fork` and the author's permission (asked of the host once per head
//! commit, through the project's binding's own connection). It decides nothing: what a pull
//! request does is spec H12's. Titles, branch names and labels are data only.
//!
//! A `/ever …` comment (`commented`, spec H12) is forwarded with the pull request as the host has
//! it now (a comment delivery may not carry the head), the command, and the commenter's
//! permission, asked the same way. A pull request the host no longer shows open forwards nothing,
//! and neither does one whose head moved after a delivery that carries the head it was written on.

use std::collections::BTreeMap;

use async_trait::async_trait;
use ever_one_core::{Event, OneError};
use ever_one_plugin_api::EventConsumer;
use ever_one_vcs_api::{
    PULL_REQUEST_EVENT, PullRequestAction, PullRequestEvent, RepoPermission, RepoRef, ever_command,
};
use serde_json::json;

use crate::Deps;
use crate::connections;
use crate::ops::{publish, rfc3339_now, short};
use crate::store::{self, Binding};

/// Consumer `sources.route_pr`.
pub(crate) struct RoutePr(pub(crate) Deps);

#[async_trait]
impl EventConsumer for RoutePr {
    fn name(&self) -> &'static str {
        "sources.route_pr"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == PULL_REQUEST_EVENT
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Ok(pr) = serde_json::from_value::<PullRequestEvent>(event.data.clone()) else {
            tracing::warn!("sources: a pull request event that is not one");
            return Ok(());
        };
        if event.topic != format!("vcs:{}", pr.host) {
            return Ok(());
        }
        route_pr(&self.0, &pr).await
    }
}

fn permission_text(p: RepoPermission) -> &'static str {
    match p {
        RepoPermission::Admin => "admin",
        RepoPermission::Write => "write",
        RepoPermission::Read => "read",
        RepoPermission::None => "none",
        RepoPermission::Unknown => "unknown",
    }
}

/// What `login` (the author, or a comment's writer) may do in the repository at the pull
/// request's head, from the cache or the host (an answer the host could not give is `unknown`
/// and is not cached).
async fn permission(
    deps: &Deps,
    b: &Binding,
    pr: &PullRequestEvent,
    login: &str,
) -> Result<&'static str, OneError> {
    let repo_key = pr
        .repo_external_id
        .clone()
        .unwrap_or_else(|| format!("{}/{}", pr.owner, pr.repo).to_lowercase());
    {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let cached: Option<String> = sqlx::query_scalar(
            "SELECT permission FROM p_sources.pr_permissions
              WHERE connection_id = $1 AND repo_key = $2 AND head_sha = $3 AND login = $4",
        )
        .bind(&b.connection_id)
        .bind(&repo_key)
        .bind(&pr.head_sha)
        .bind(login)
        .fetch_optional(&mut *conn)
        .await
        .map_err(store::pg)?;
        if let Some(p) = cached {
            return Ok(match p.as_str() {
                "admin" => "admin",
                "write" => "write",
                "read" => "read",
                _ => "none",
            });
        }
    }
    let workspace = b
        .workspace_id
        .parse()
        .map_err(|_| OneError::internal("a binding row's workspace is not a workspace id"))?;
    let asked = match connections::load(deps, workspace, &b.connection_id).await {
        Ok((_, provider, cx)) => {
            let repo = RepoRef {
                host: pr.host.clone(),
                owner: pr.owner.clone(),
                repo: pr.repo.clone(),
            };
            provider
                .author_permission(&cx, &repo, login)
                .await
                .unwrap_or(RepoPermission::Unknown)
        }
        Err(_) => RepoPermission::Unknown,
    };
    let text = permission_text(asked);
    if asked != RepoPermission::Unknown {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        sqlx::query(
            "INSERT INTO p_sources.pr_permissions (connection_id, repo_key, head_sha, login, permission)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(&b.connection_id)
        .bind(&repo_key)
        .bind(&pr.head_sha)
        .bind(login)
        .bind(text)
        .execute(&mut *conn)
        .await
        .map_err(store::pg)?;
    }
    Ok(text)
}

/// A comment's pull request as the host shows it now, through the binding's connection: its
/// head, branches, fork, author, labels and draft. `None` when the host cannot say or the pull
/// request is no longer open.
async fn as_the_host_has_it(
    deps: &Deps,
    b: &Binding,
    pr: &PullRequestEvent,
) -> Option<PullRequestEvent> {
    let workspace = b.workspace_id.parse().ok()?;
    let (_, provider, cx) = connections::load(deps, workspace, &b.connection_id)
        .await
        .ok()?;
    let repo = RepoRef {
        host: pr.host.clone(),
        owner: pr.owner.clone(),
        repo: pr.repo.clone(),
    };
    let info = provider.pull_request(&cx, &repo, pr.number).await.ok()??;
    if info.state != "open" {
        return None;
    }
    let mut now = pr.clone();
    now.head_sha = info.head_sha;
    now.head_ref = info.head_ref;
    now.head_repo = info.head_repo;
    now.base_ref = info.base_ref;
    now.from_fork = info.from_fork;
    now.author_login = info.author_login;
    now.labels = info.labels;
    now.draft = info.draft;
    Some(now)
}

/// Whether the head a comment's delivery carries (GitLab's full one, Bitbucket's short one) is the
/// one the host shows now. A push between the comment and its routing must not be approved with
/// it (spec H12). A delivery without a head (GitHub, Gitea) cannot tell, and passes.
fn same_head(delivered: &str, now: &str) -> bool {
    delivered.is_empty()
        || (delivered.len().min(now.len()) >= 7
            && (now.starts_with(delivered) || delivered.starts_with(now)))
}

/// The healthy bindings on the pull request's repository, per workspace and project (paused or
/// unavailable ones forward nothing).
async fn projects_of(
    deps: &Deps,
    pr: &PullRequestEvent,
) -> Result<BTreeMap<(String, String), Vec<Binding>>, OneError> {
    let bindings = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::bindings_for_repo(
            &mut conn,
            &pr.host,
            pr.repo_external_id.as_deref(),
            &pr.owner,
            &pr.repo,
            pr.workspace,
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
    Ok(projects)
}

/// Forwards one pull request to every project with bindings on its repository.
///
/// # Errors
/// Storage failures (the consumer retries the event).
pub(crate) async fn route_pr(deps: &Deps, pr: &PullRequestEvent) -> Result<(), OneError> {
    // One event per project.
    let projects = projects_of(deps, pr).await?;
    // A comment counts only as a `/ever …` command.
    let command = match (&pr.action, &pr.comment) {
        (PullRequestAction::Commented, Some(c)) => match ever_command(&c.body) {
            Some(command) => Some((command, c.login.clone())),
            None => return Ok(()),
        },
        (PullRequestAction::Commented, None) => return Ok(()),
        _ => None,
    };
    for ((workspace, project_id), list) in projects {
        let Some(first) = list.first() else { continue };
        let host_view;
        let pr = if command.is_some() {
            let Some(now) = as_the_host_has_it(deps, first, pr).await else {
                tracing::info!(
                    number = pr.number,
                    "sources: a comment's pull request is not open on the host, or unreadable"
                );
                continue;
            };
            if !same_head(&pr.head_sha, &now.head_sha) {
                tracing::info!(
                    number = pr.number,
                    "sources: a comment's pull request moved on after the comment; nothing forwarded"
                );
                continue;
            }
            host_view = now;
            &host_view
        } else {
            pr
        };
        let author_permission = permission(deps, first, pr, &pr.author_login).await?;
        let commenter = match &command {
            Some((command, login)) => Some((
                command.clone(),
                login.clone(),
                permission(deps, first, pr, login).await?,
            )),
            None => None,
        };
        let workspace = workspace
            .parse()
            .map_err(|_| OneError::internal("a binding row's workspace is not a workspace id"))?;
        let resource_ids: Vec<&String> = list.iter().map(|b| &b.resource_id).collect();
        let mut tx = deps.pool.begin().await.map_err(store::pg)?;
        let fresh = sqlx::query(
            "INSERT INTO p_sources.pr_deliveries (project_id, delivery) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(&project_id)
        .bind(&pr.delivery)
        .execute(&mut *tx)
        .await
        .map_err(store::pg)?
        .rows_affected()
            == 1;
        if fresh {
            let mut data = json!({
                    "project_id": project_id,
                    "resource_ids": resource_ids,
                    "kind": "git",
                    "number": pr.number,
                    "action": pr.action,
                    "ref": format!("pr:{}", pr.number),
                    "head_sha": pr.head_sha,
                    "commit_short": short(&pr.head_sha),
                    "head_ref": pr.head_ref,
                    "head_repo": pr.head_repo,
                    "base_ref": pr.base_ref,
                    "from_fork": pr.from_fork,
                    "author_login": pr.author_login,
                    "author_permission": author_permission,
                    "labels": pr.labels,
                    "draft": pr.draft,
                    "delivery": pr.delivery,
                    "host": pr.host,
                    "repo": format!("{}/{}", pr.owner, pr.repo),
                    "at": rfc3339_now(),
            });
            if let Some((command, login, commenter_permission)) = commenter {
                data["command"] = json!(command);
                data["commenter_login"] = json!(login);
                data["commenter_permission"] = json!(commenter_permission);
            }
            publish(&mut tx, workspace, "source.pull_request", data).await?;
        }
        tx.commit().await.map_err(store::pg)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::same_head;

    #[test]
    fn a_comment_passes_only_on_the_head_it_was_written_on() {
        let full = "c0ffee86d4f094c3e6c9ef40349f7d38b5d27d7a";
        assert!(same_head("", full), "a delivery without a head");
        assert!(same_head(full, full));
        assert!(same_head("c0ffee86d4f0", full), "a short hash");
        assert!(same_head(full, "c0ffee86d4f0"), "a host that answers short");
        assert!(!same_head("deadbeef0000", full), "a push after the comment");
        assert!(!same_head("c0f", full), "too short to tell");
    }
}
