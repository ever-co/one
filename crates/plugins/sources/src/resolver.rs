//! What a resource's source points at (the `SourceResolver` slot, spec 029 / H08 decisions 15
//! and 20) and the binding's health check (`sources.check`).
//!
//! Manual and API deploys (spec H10) come through here: they name the bound ref's head or any
//! commit the repository has, and skip markers do not apply to them.

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_vcs_api::{HeadResolver, ResolvedCommit};
use serde_json::{Value, json};

use crate::Deps;
use crate::connections;
use crate::ops::{Actor, publish, rfc3339_now};
use crate::store::{self, Binding};
use crate::watch::tag_matches;

/// The bound ref as Git names it.
pub(crate) fn bound_ref(b: &Binding) -> String {
    match b.ref_kind.as_str() {
        "branch" => format!("refs/heads/{}", b.ref_value),
        "tag" => format!("refs/tags/{}", b.ref_value),
        _ => b.ref_value.clone(),
    }
}

async fn binding(
    deps: &Deps,
    workspace: WorkspaceId,
    resource_id: &str,
) -> Result<Binding, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::binding_by_resource(&mut conn, Some(workspace), resource_id)
        .await?
        .ok_or_else(|| OneError::not_found("a Git source for this resource"))
}

fn repo_of(b: &Binding) -> ever_one_vcs_api::RepoRef {
    ever_one_vcs_api::RepoRef {
        host: b.host.clone(),
        owner: b.repo_owner.clone(),
        repo: b.repo_name.clone(),
    }
}

fn valid_commit(sha: &str) -> bool {
    (sha.len() == 40 || sha.len() == 64)
        && sha
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// The `SourceResolver` provider.
pub(crate) struct Resolver(pub(crate) Deps);

#[async_trait]
impl HeadResolver for Resolver {
    async fn head(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
    ) -> Result<ResolvedCommit, OneError> {
        let b = binding(&self.0, workspace, resource_id).await?;
        let (_, provider, cx) = connections::load(&self.0, workspace, &b.connection_id).await?;
        let repo = repo_of(&b);
        let (sha, git_ref) = match b.ref_kind.as_str() {
            "branch" => {
                let r = bound_ref(&b);
                let sha = provider
                    .resolve_ref(&cx, &repo, &r)
                    .await
                    .map_err(connections::host_error)?
                    .ok_or_else(|| OneError::not_found(format!("the branch `{}`", b.ref_value)))?;
                (sha, r)
            }
            "tag" => {
                let tags = provider
                    .tags(&cx, &repo, 1)
                    .await
                    .map_err(connections::host_error)?;
                let newest = tags
                    .into_iter()
                    .find(|t| tag_matches(&b.ref_value, &t.name))
                    .ok_or_else(|| {
                        OneError::not_found(format!("a tag matching `{}`", b.ref_value))
                    })?;
                (newest.sha, format!("refs/tags/{}", newest.name))
            }
            _ => (b.ref_value.clone(), b.ref_value.clone()),
        };
        let message = match provider.commit(&cx, &repo, &sha).await {
            Ok(info) => info.map(|c| c.message),
            // A host that knows only Git's protocol (`vcs-git`) has no commit to read.
            Err(OneError::NotConfigured(_)) => None,
            Err(e) => return Err(connections::host_error(e)),
        };
        Ok(ResolvedCommit {
            commit: sha,
            git_ref,
            message,
        })
    }

    async fn commit(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: &str,
    ) -> Result<ResolvedCommit, OneError> {
        let commit = commit.trim().to_ascii_lowercase();
        if !valid_commit(&commit) {
            return Err(OneError::invalid(
                "invalid-commit: a full commit id (40 or 64 hex)",
            ));
        }
        let b = binding(&self.0, workspace, resource_id).await?;
        let (_, provider, cx) = connections::load(&self.0, workspace, &b.connection_id).await?;
        let info = match provider.commit(&cx, &repo_of(&b), &commit).await {
            Ok(info) => info.ok_or_else(|| {
                OneError::invalid("unknown-commit: the bound repository has no such commit")
            })?,
            // A host that knows only Git's protocol cannot say whether it has the commit: the
            // clone finds out. The commit is taken as named.
            Err(OneError::NotConfigured(_)) => {
                return Ok(ResolvedCommit {
                    commit,
                    git_ref: bound_ref(&b),
                    message: None,
                });
            }
            Err(e) => return Err(connections::host_error(e)),
        };
        Ok(ResolvedCommit {
            commit: info.sha,
            git_ref: bound_ref(&b),
            message: Some(info.message),
        })
    }
}

/// `sources.check`: a resource's binding and its health, re-checked against the host now (a
/// repository found again clears `unavailable`).
pub(crate) async fn check(
    deps: &Deps,
    actor: &Actor,
    resource_id: &str,
) -> Result<Value, OneError> {
    let b = match binding(deps, actor.workspace, resource_id).await {
        Ok(b) => b,
        // A tracked image has a watch instead of a binding (decision 24).
        Err(OneError::NotFound(why)) => {
            return match crate::images::view(deps, actor.workspace, resource_id).await {
                Some(image) => Ok(json!({ "resource_id": resource_id, "kind": "image",
                                          "image": image })),
                None => Err(OneError::NotFound(why)),
            };
        }
        Err(e) => return Err(e),
    };
    let (row, provider, cx) = connections::load(deps, actor.workspace, &b.connection_id).await?;
    let found = provider.repo_info(&cx, &repo_of(&b)).await;
    let (health, reason) = match &found {
        Ok(Some(_)) => ("ok", None),
        Ok(None) => (
            "unavailable",
            Some("the repository is gone or not visible to the connection"),
        ),
        Err(OneError::Forbidden(_)) => (
            "unavailable",
            Some("the connection can no longer read the repository"),
        ),
        // The host could not be asked: keep what is known.
        Err(_) => (b.health.as_str(), b.health_reason.as_deref()),
    };
    let head = match (&found, b.ref_kind.as_str()) {
        (Ok(Some(_)), "branch") => provider
            .resolve_ref(&cx, &repo_of(&b), &bound_ref(&b))
            .await
            .ok()
            .flatten(),
        _ => None,
    };
    if health != b.health && b.health != "paused" {
        let mut tx = deps.pool.begin().await.map_err(store::pg)?;
        if store::set_health(&mut tx, &b.resource_id, health, reason).await? {
            let git_ref = format!("{}:{}", b.ref_kind, b.ref_value);
            let kind = if health == "unavailable" {
                "source.unavailable"
            } else {
                "binding.updated"
            };
            publish(
                &mut tx,
                actor.workspace,
                kind,
                json!({ "resource_id": b.resource_id, "kind": "git", "ref": git_ref, "health": health,
                        "reason": reason, "at": rfc3339_now() }),
            )
            .await?;
        }
        tx.commit().await.map_err(store::pg)?;
    }
    let health = if b.health == "paused" {
        "paused"
    } else {
        health
    };
    let (hook, clone_kind) = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        (
            store::hook_for_repo(&mut conn, &b.connection_id, &b.repo_owner, &b.repo_name).await?,
            store::clone_secret(
                &mut conn,
                &b.connection_id,
                &crate::provision::repo_key(&b.repo_owner, &b.repo_name),
            )
            .await?
            .map(|c| c.kind),
        )
    };
    Ok(json!({
        "resource_id": b.resource_id,
        "connection": { "id": row.id, "host": row.host, "label": row.label, "status": row.status },
        "repo": format!("{}/{}", b.repo_owner, b.repo_name),
        "repo_external_id": b.repo_external_id,
        "ref": { b.ref_kind.clone(): b.ref_value },
        "root_dir": b.root_dir,
        "watch_paths": b.watch_paths,
        "skip_markers": b.skip_markers,
        "auto": b.auto,
        "last_seen_commit": b.last_seen_sha,
        "last_event_at": b.last_event_at.and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()),
        "head": head,
        "health": health,
        "health_reason": if health == "ok" { None } else { reason.map(str::to_owned).or(b.health_reason.clone()) },
        // How new commits are learnt of (the host's app, a webhook installed through the
        // connection, or polling) and why, when it is not the first choice.
        "delivery": b.delivery,
        "delivery_reason": b.delivery_reason,
        "next_poll_at": b.next_poll_at.and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()),
        "webhook": hook.as_ref().map(|h| json!({
            "state": h.state,
            "reason": h.state_reason,
            "failed_deliveries": h.failures,
            "last_delivery_at": h.last_delivery_at.and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()),
        })),
        // Whether clones are narrowed to this one repository, and why not when they are not.
        "clone": { "narrowed": b.clone_warning.is_none(), "credential": clone_kind,
                   "warning": b.clone_warning },
    }))
}
