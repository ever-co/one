//! R42: dangling pointers, found without anyone asking (spec 007 decision 10).
//!
//! Every 15 minutes the `projects.pointers` job checks the projects that are due: each active
//! one every six hours, sooner after a miss. A repository is *there* when the host's watch (the
//! GitHub installation) can read it, or a member with `projects:read` can see it with their own
//! account. It is *gone* only when members answered "not found" twice in a row:
//!
//! - a refused token (revoked, SAML, the app taken away) says nothing about the repository, so
//!   it concludes nothing, and neither does a failed answer or a team with no connected member;
//! - only a project this check marked dangling is brought back by it, and only while it still
//!   points where it was checked (a project whose registry entry was removed stays dangling);
//! - each run stops after two minutes, well inside the job's lease, and what it did not reach
//!   stays due.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use ever_one_plugin_api::{JobHandler, JobOutcome, Schedule};
use ever_one_vcs_api::RepoRef;
use serde_json::json;

use crate::Deps;
use crate::registry_pull::{Access, ask_members};
use crate::store::{self, Project};

/// The job kind.
pub(crate) const POINTERS_JOB: &str = "projects.pointers";
/// Projects claimed at a time, and per run.
const BATCH: i64 = 10;
const PER_RUN: usize = 50;
/// How long one run may take (the job lease is five minutes).
const BUDGET: Duration = Duration::from_secs(120);
/// Misses in a row before a project is marked dangling.
const MISSES: i32 = 2;

pub(crate) fn schedule() -> Schedule {
    Schedule {
        kind: POINTERS_JOB,
        every: Duration::from_mins(15),
        payload: json!({}),
    }
}

/// Whether the repository is there (`Some(true)`), gone (`Some(false)`), or unknown.
async fn reachable(deps: &Deps, workspace: WorkspaceId, p: &Project) -> Option<bool> {
    let repo = RepoRef {
        host: p.provider.clone(),
        owner: p.owner.clone(),
        repo: p.repo.clone(),
    };
    // The host's own view first: the installation a watch reads with can still see it.
    if let Some(host) = deps.vcs.get(&p.provider)
        && let Ok(Some(_)) = host.watch_head(workspace, &repo, &p.branch).await
    {
        return Some(true);
    }
    match ask_members(deps, workspace, &repo, "projects:read", true).await {
        (Access::Seen, _) => Some(true),
        (Access::NotSeen, asked) if asked > 0 => Some(false),
        _ => None,
    }
}

/// Checks one project. Whether its status changed.
async fn check(deps: &Deps, p: Project) -> bool {
    let Ok(workspace) = p.workspace_id.parse::<WorkspaceId>() else {
        return false;
    };
    let id = p.id.clone();
    let Some(there) = reachable(deps, workspace, &p).await else {
        return false;
    };
    let Ok(mut conn) = deps.pool.acquire().await else {
        return false;
    };
    if there {
        let _ = store::pointer_seen(&mut conn, &p.id).await;
    } else if p.status == "active" {
        match store::pointer_missed(&mut conn, &p).await {
            Ok(misses) if misses >= MISSES => {}
            // Not yet: checked again in 30 minutes.
            Ok(_) => return false,
            Err(e) => {
                tracing::warn!(project = %id, error = %e, "projects: pointer miss not recorded");
                return false;
            }
        }
    }
    drop(conn);
    let was = p.status.clone();
    match crate::ops::set_pointer(deps, workspace, p, there).await {
        Ok(now) if now.status != was => {
            tracing::info!(project = %id, status = %now.status, "projects: pointer re-checked");
            true
        }
        Ok(_) => false,
        Err(e) => {
            tracing::warn!(project = %id, error = %e, "projects: pointer not updated");
            false
        }
    }
}

/// Checks the pointers that are due, or only `project` when given. Returns how many changed.
pub(crate) async fn run(deps: &Deps, project: Option<&str>) -> usize {
    if let Some(id) = project {
        let found = match deps.pool.acquire().await {
            Ok(mut conn) => store::by_id(&mut conn, id).await.ok().flatten(),
            Err(_) => None,
        };
        return match found {
            Some(p) => usize::from(check(deps, p).await),
            None => 0,
        };
    }
    let started = Instant::now();
    let (mut done, mut changed) = (0, 0);
    while done < PER_RUN && started.elapsed() < BUDGET {
        let due = match deps.pool.acquire().await {
            Ok(mut conn) => match store::pointers_due(&mut conn, BATCH).await {
                Ok(due) => due,
                Err(e) => {
                    tracing::warn!(error = %e, "projects: pointers due not read");
                    break;
                }
            },
            Err(_) => break,
        };
        if due.is_empty() {
            break;
        }
        for p in due {
            done += 1;
            changed += usize::from(check(deps, p).await);
        }
    }
    changed
}

struct Pointers(Deps);

#[async_trait]
impl JobHandler for Pointers {
    fn kind(&self) -> &'static str {
        POINTERS_JOB
    }

    async fn run(&self, payload: serde_json::Value) -> JobOutcome {
        run(
            &self.0,
            payload.get("project").and_then(serde_json::Value::as_str),
        )
        .await;
        JobOutcome::Done
    }
}

pub(crate) fn handler(deps: &Deps) -> Arc<dyn JobHandler> {
    Arc::new(Pointers(deps.clone()))
}
