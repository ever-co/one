//! The nightly pull-request check (spec 033 / H12 decision 23, A-H12-13): consumer
//! `sources.pr_check` reads `preview.pr_check`, which `previews.sweep` publishes for every open
//! pull request's preview. It asks the host for that pull request through the project's healthy
//! binding on the repository. One that is closed, merged or gone is routed as a `closed` or
//! `merged` pull request (`route_pr`), as if its webhook had come, so the previews plugin
//! destroys its preview through the path a webhook takes.
//!
//! A host that cannot say (unreachable, refusing, not supporting the read) is logged and the
//! event is done: the next night asks again. The delivery id names the night
//! (`sweep:<number>:<date>`), so one night forwards a pull request once, and the next asks anew.

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_plugin_api::EventConsumer;
use ever_one_vcs_api::{PullRequestAction, PullRequestEvent, RepoRef};
use serde::Deserialize;

use crate::Deps;
use crate::connections;
use crate::pulls::route_pr;
use crate::store;

/// What `preview.pr_check` says (`previews`, `previews.sweep`).
#[derive(Debug, Deserialize)]
struct Check {
    project_id: String,
    host: String,
    /// `owner/name`.
    repo: String,
    number: u64,
}

/// Consumer `sources.pr_check`.
pub(crate) struct PrCheck(pub(crate) Deps);

#[async_trait]
impl EventConsumer for PrCheck {
    fn name(&self) -> &'static str {
        "sources.pr_check"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "preview.pr_check"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        // Only the previews plugin's topic speaks for a workspace's previews.
        let Some(workspace) = event
            .topic
            .strip_prefix("previews:")
            .and_then(|w| w.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        let Ok(check) = serde_json::from_value::<Check>(event.data.clone()) else {
            tracing::warn!("sources: a pull-request check that is not one");
            return Ok(());
        };
        check_one(&self.0, workspace, &check).await
    }
}

/// Asks the host for one pull request and routes it when it is no longer open.
///
/// # Errors
/// Storage failures (the consumer retries the event).
async fn check_one(deps: &Deps, workspace: WorkspaceId, c: &Check) -> Result<(), OneError> {
    let Some((owner, name)) = c.repo.split_once('/') else {
        return Ok(());
    };
    let binding = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::bindings_for_repo(&mut conn, &c.host, None, owner, name, Some(workspace))
            .await?
            .into_iter()
            .find(|b| {
                b.project_id == c.project_id && (b.health == "ok" || b.health == "webhook_failing")
            })
    };
    let Some(binding) = binding else {
        tracing::info!(
            number = c.number,
            "sources: no healthy binding to check a pull request through"
        );
        return Ok(());
    };
    let (_, provider, cx) = match connections::load(deps, workspace, &binding.connection_id).await {
        Ok(loaded) => loaded,
        Err(e) => {
            tracing::info!(number = c.number, error = %e, "sources: a pull-request check without a connection");
            return Ok(());
        }
    };
    let repo = RepoRef {
        host: c.host.clone(),
        owner: owner.to_owned(),
        repo: name.to_owned(),
    };
    let info = match provider.pull_request(&cx, &repo, c.number).await {
        Ok(info) => info,
        Err(e) => {
            tracing::info!(number = c.number, error = %e, "sources: the host did not say how a pull request stands");
            return Ok(());
        }
    };
    let action = match info.as_ref().map(|i| i.state.as_str()) {
        Some("open") => return Ok(()),
        Some("merged") => PullRequestAction::Merged,
        // Closed, or gone from the host.
        _ => PullRequestAction::Closed,
    };
    let night = time::OffsetDateTime::now_utc().date();
    let info = info.unwrap_or_else(|| ever_one_vcs_api::PullRequestInfo {
        number: c.number,
        title: String::new(),
        state: "closed".into(),
        head_sha: String::new(),
        head_ref: String::new(),
        head_repo: c.repo.clone(),
        base_ref: String::new(),
        from_fork: false,
        author_login: String::new(),
        draft: false,
        labels: Vec::new(),
    });
    tracing::info!(
        number = c.number,
        "sources: a pull request closed while its webhook was missed"
    );
    route_pr(
        deps,
        &PullRequestEvent {
            host: c.host.clone(),
            installation: String::new(),
            owner: owner.to_owned(),
            repo: name.to_owned(),
            repo_external_id: None,
            number: c.number,
            action,
            head_sha: info.head_sha,
            head_ref: info.head_ref,
            head_repo: info.head_repo,
            base_ref: info.base_ref,
            from_fork: info.from_fork,
            author_login: info.author_login,
            author_association: None,
            labels: info.labels,
            draft: info.draft,
            comment: None,
            delivery: format!("sweep:{}:{night}", c.number),
            workspace: Some(workspace),
        },
    )
    .await
}
