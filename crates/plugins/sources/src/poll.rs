//! Polling (spec 029 / H08 decision 21): the job `sources.git_poll` finds new commits for the
//! bindings no webhook speaks for — a host with no hook to install (`vcs-git`), a hook the host
//! refused, a webhook that has been failing for 30 minutes, and a binding whose generic webhook
//! was just called (`next_poll_at` set to now).
//!
//! Every 30 seconds it claims the due bindings in one short transaction (`FOR UPDATE SKIP
//! LOCKED`, the next poll time written before the lock is released), then asks each host for the
//! bound ref's head **with no transaction open**, and routes a moved head exactly as a webhook's
//! push would be ([`crate::routing`]): the same ref matching, skip markers, watch paths and
//! `source.changed`. A host that knows no file lists or commit messages (`vcs-git`) routes every
//! moved head; the build evaluates the watch paths there.

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::{JobHandler, JobOutcome, Schedule};
use ever_one_vcs_api::{ChangedFiles, Push, PushDetails, RepoRef};

use crate::Deps;
use crate::connections;
use crate::routing;
use crate::store::{self, Binding};
use crate::watch::tag_matches;

/// The job kind.
pub(crate) const POLL_JOB: &str = "sources.git_poll";
/// How often the job looks for due bindings.
const EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// How many bindings one run claims.
const BATCH: i64 = 50;
/// The all-zero id a deleted ref is routed with.
const ZERO: &str = "0000000000000000000000000000000000000000";

/// The schedule.
pub(crate) fn schedule() -> Schedule {
    Schedule {
        kind: POLL_JOB,
        every: EVERY,
        payload: serde_json::Value::Null,
    }
}

/// The handler of `sources.git_poll`.
pub(crate) struct Poll(pub(crate) Deps);

#[async_trait]
impl JobHandler for Poll {
    fn kind(&self) -> &'static str {
        POLL_JOB
    }

    async fn run(&self, _payload: serde_json::Value) -> JobOutcome {
        match poll_due(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// Polls every due binding once; how many were asked of their host.
///
/// # Errors
/// Storage failures (the job retries).
pub(crate) async fn poll_due(deps: &Deps) -> Result<usize, OneError> {
    let due = {
        let mut tx = deps.pool.begin().await.map_err(store::pg)?;
        // A webhook failing for 30 minutes hands its bindings to the poller, and takes them back
        // when a delivery verifies again.
        store::sync_webhook_health(&mut tx).await?;
        let due = store::claim_polls(&mut tx, BATCH).await?;
        tx.commit().await.map_err(store::pg)?;
        due
    };
    let asked = due.len();
    for binding in due {
        if let Err(error) = poll_one(deps, &binding).await {
            // One binding's failure never fails the others': it is asked again at its next poll.
            tracing::warn!(resource = %binding.resource_id, %error, "sources: a poll failed");
        }
    }
    Ok(asked)
}

/// What the bound ref points at now: `(the ref as Git names it, its commit)`; `None` when it is
/// gone.
async fn head_of(
    provider: &dyn ever_one_vcs_api::VcsProvider,
    cx: &ever_one_vcs_api::SourceCx,
    repo: &RepoRef,
    b: &Binding,
) -> Result<Option<(String, String)>, OneError> {
    match b.ref_kind.as_str() {
        "branch" => {
            let git_ref = format!("refs/heads/{}", b.ref_value);
            Ok(provider
                .resolve_ref(cx, repo, &git_ref)
                .await?
                .map(|sha| (git_ref, sha)))
        }
        "tag" => Ok(provider
            .tags(cx, repo, 1)
            .await?
            .into_iter()
            .find(|t| tag_matches(&b.ref_value, &t.name))
            .map(|t| (format!("refs/tags/{}", t.name), t.sha))),
        // A pinned commit never moves.
        _ => Ok(None),
    }
}

async fn poll_one(deps: &Deps, b: &Binding) -> Result<(), OneError> {
    let workspace = b
        .workspace_id
        .parse()
        .map_err(|_| OneError::internal("a binding row's workspace is not a workspace id"))?;
    let (_, provider, cx) = connections::load(deps, workspace, &b.connection_id).await?;
    let repo = RepoRef {
        host: b.host.clone(),
        owner: b.repo_owner.clone(),
        repo: b.repo_name.clone(),
    };
    let tag = b.ref_kind == "tag";
    let found = match head_of(provider.as_ref(), &cx, &repo, b).await {
        Ok(found) => found,
        Err(OneError::Forbidden(_)) => {
            // The host refuses the connection: the binding pauses until a check finds it again.
            routing::mark_unavailable(deps, b, workspace).await?;
            return Ok(());
        }
        // A changed host key stops the connection until a person accepts it.
        Err(e) => return Err(connections::noted(deps, &b.connection_id, e).await),
    };
    let (git_ref, head) = match found {
        Some(found) => found,
        // A branch that existed and is gone was deleted; a tag glob with no match yet is not news.
        None if !tag && b.last_seen_sha.as_deref().is_some_and(|s| s != ZERO) => {
            (format!("refs/heads/{}", b.ref_value), ZERO.to_owned())
        }
        None => return Ok(()),
    };
    if b.last_seen_sha.as_deref() == Some(head.as_str()) {
        return Ok(());
    }
    let push = Push {
        host: b.host.clone(),
        installation: format!("poll:{}", b.connection_id),
        owner: b.repo_owner.clone(),
        repo: b.repo_name.clone(),
        git_ref: git_ref.clone(),
        before: b.last_seen_sha.clone().unwrap_or_default(),
        head_sha: head.clone(),
        files: ChangedFiles::default(),
        delivery: format!("poll:{}:{head}", b.resource_id),
        workspace: Some(workspace),
    };
    // A poll knows no file list and no message: the routing asks the host for both, and treats
    // what the host cannot say as "changed, no marker".
    let details = PushDetails {
        repo_id: b.repo_external_id.clone(),
        head_message: None,
        files_truncated: true,
    };
    let name = git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| git_ref.strip_prefix("refs/tags/"))
        .unwrap_or(&git_ref);
    let outcome = routing::route_one(deps, b, &push, &details, name, tag).await?;
    tracing::debug!(resource = %b.resource_id, ?outcome, "sources: polled");
    Ok(())
}
