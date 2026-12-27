//! `previews.on_pull_request` (spec 033 / H12 decisions 6, 9 and 10): `source.pull_request` from
//! the sources plugin opens, updates and destroys a project's `pr:<n>` preview when
//! `previews.pull_requests` is on and the pull request passes the filters. Trust is decided per
//! head commit; an untrusted head waits for a member's approval of that commit, or is left alone
//! when `previews.untrusted` is `off`. A `/ever preview` comment from an account that may write
//! to the repository approves the head the host shows (decision 10), as the console does. Titles,
//! branch names, labels, logins and comments are data only.

use async_trait::async_trait;
use ever_one_core::{Event, OneError, Principal, WorkspaceId};
use ever_one_deploy_api::PreviewRef;
use ever_one_plugin_api::EventConsumer;
use serde::Deserialize;

use crate::branches::glob;
use crate::requests::{PreviewRequest, start_destroy, start_preview};
use crate::settings::{PullRequests, Settings, Untrusted};
use crate::{Deps, settings, store};

/// What `source.pull_request` says (H08, `sources.route_pr`).
#[derive(Debug, Deserialize)]
pub(crate) struct PullRequested {
    pub(crate) project_id: String,
    pub(crate) number: u64,
    pub(crate) action: String,
    pub(crate) head_sha: String,
    pub(crate) head_ref: String,
    pub(crate) base_ref: String,
    pub(crate) from_fork: bool,
    pub(crate) author_login: String,
    pub(crate) author_permission: String,
    #[serde(default)]
    pub(crate) labels: Vec<String>,
    #[serde(default)]
    pub(crate) draft: bool,
    /// For `commented`: the `/ever …` command (`preview`), its writer and what the writer may do
    /// in the repository, asked of the host.
    #[serde(default)]
    pub(crate) command: Option<String>,
    #[serde(default)]
    pub(crate) commenter_login: Option<String>,
    #[serde(default)]
    pub(crate) commenter_permission: Option<String>,
    /// The repository: its host and `owner/name` (absent from deliveries stored without it).
    #[serde(default)]
    pub(crate) host: Option<String>,
    #[serde(default)]
    pub(crate) repo: Option<String>,
}

/// Whether a comment approves (decision 10): `/ever preview` from an account with write access
/// that is not a bot.
pub(crate) fn approves(pr: &PullRequested) -> bool {
    pr.command.as_deref() == Some("preview")
        && pr
            .commenter_login
            .as_deref()
            .is_some_and(|l| !l.is_empty() && !l.ends_with("[bot]"))
        && matches!(pr.commenter_permission.as_deref(), Some("write" | "admin"))
}

/// Whether the pull request passes the project's filters (decision 6). An empty list lets every
/// value through; base branches match as `previews.branches` do.
pub(crate) fn passes(settings: &Settings, pr: &PullRequested) -> bool {
    (settings.labels.is_empty() || pr.labels.iter().any(|l| settings.labels.contains(l)))
        && !(settings.skip_drafts && pr.draft)
        && (settings.base_branches.is_empty()
            || settings.base_branches.iter().any(|b| glob(b, &pr.base_ref)))
}

/// Decision 9: trusted when the head is the base repository and the author may write to it (a
/// bot only when the project lists it); anything else, an unknown permission included, is not.
pub(crate) fn trusted(settings: &Settings, pr: &PullRequested) -> bool {
    if pr.from_fork {
        return false;
    }
    if pr.author_login.ends_with("[bot]") {
        return settings.trusted_bots.contains(&pr.author_login);
    }
    matches!(pr.author_permission.as_str(), "write" | "admin")
}

/// The consumer.
pub(crate) struct OnPullRequest(pub(crate) Deps);

#[async_trait]
impl EventConsumer for OnPullRequest {
    fn name(&self) -> &'static str {
        "previews.on_pull_request"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "source.pull_request"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        // Only the sources plugin's topic speaks for a workspace's pull requests.
        let Some(workspace) = event
            .topic
            .strip_prefix("sources:")
            .and_then(|w| w.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        let Ok(pr) = serde_json::from_value::<PullRequested>(event.data.clone()) else {
            tracing::warn!("previews: a pull request event that is not one");
            return Ok(());
        };
        handle(&self.0, workspace, &pr).await
    }
}

async fn live(deps: &Deps, project_id: &str, ref_key: &str) -> Result<Option<String>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::live_of(&mut conn, project_id, ref_key).await
}

/// Decision 10: `/ever preview` approves the head the host shows now, when the project's
/// untrusted pull requests wait for approvals and its preview waits for exactly that head. Any
/// other comment, a reader's or a bot's, or a head that moved, approves nothing.
async fn approve_by_comment(
    deps: &Deps,
    workspace: WorkspaceId,
    pr: &PullRequested,
    ref_key: &str,
) -> Result<(), OneError> {
    if !approves(pr) {
        if pr.command.as_deref() == Some("preview") {
            tracing::info!(
                number = pr.number,
                "previews: a /ever preview comment without write access approves nothing"
            );
        }
        return Ok(());
    }
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let settings = settings::of_project(&mut conn, workspace, &pr.project_id).await?;
    if settings.pull_requests == PullRequests::Off || settings.untrusted == Untrusted::Off {
        return Ok(());
    }
    let Some(id) = store::live_of(&mut conn, &pr.project_id, ref_key).await? else {
        return Ok(());
    };
    let Some(group) = store::get(&mut conn, workspace, &id).await? else {
        return Ok(());
    };
    drop(conn);
    if group.status != "pending_approval" {
        return Ok(());
    }
    // `approves` made sure there is a writer.
    let by = format!("vcs:{}", pr.commenter_login.as_deref().unwrap_or_default());
    if !crate::requests::approve_head(
        deps,
        &group,
        &pr.head_sha,
        &by,
        &Principal::System,
        "comment",
    )
    .await?
    {
        tracing::info!(
            number = pr.number,
            "previews: a /ever preview comment for a head that is no longer the one waiting"
        );
    }
    Ok(())
}

/// Acts on one pull request.
///
/// # Errors
/// Storage failures (the consumer retries the event).
pub(crate) async fn handle(
    deps: &Deps,
    workspace: WorkspaceId,
    pr: &PullRequested,
) -> Result<(), OneError> {
    let Ok(number) = i32::try_from(pr.number) else {
        return Ok(());
    };
    let ref_key = PreviewRef::Pull(pr.number).key();
    // Closing destroys whatever the settings say now.
    if matches!(pr.action.as_str(), "closed" | "merged") {
        if let Some(id) = live(deps, &pr.project_id, &ref_key).await? {
            start_destroy(deps, workspace, &id, &ref_key, &Principal::System).await?;
        }
        return Ok(());
    }
    if pr.action == "commented" {
        return approve_by_comment(deps, workspace, pr, &ref_key).await;
    }
    let settings = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        settings::of_project(&mut conn, workspace, &pr.project_id).await?
    };
    if settings.pull_requests == PullRequests::Off {
        return Ok(());
    }
    let existing = live(deps, &pr.project_id, &ref_key).await?;
    if !passes(&settings, pr) {
        // A label taken away (or a draft) ends a preview the filter no longer lets through.
        if let Some(id) = existing {
            start_destroy(deps, workspace, &id, &ref_key, &Principal::System).await?;
        }
        return Ok(());
    }
    // A label change on a live preview deploys nothing new.
    if matches!(pr.action.as_str(), "labeled" | "unlabeled") && existing.is_some() {
        return Ok(());
    }
    let trust = trusted(&settings, pr);
    if !trust && settings.untrusted == Untrusted::Off {
        return Ok(());
    }
    // An untrusted head waits for a member, unless this very commit was approved already.
    // `build-without-secrets` waits too until platform access protection reaches the edge.
    let approved = if trust {
        false
    } else {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::live_approval(&mut conn, &pr.project_id, &ref_key)
            .await?
            .is_some_and(|approved| approved == pr.head_sha)
    };
    let started = start_preview(
        deps,
        &PreviewRequest {
            workspace,
            project_id: &pr.project_id,
            ref_key: &ref_key,
            origin: "pr",
            commit: Some(&pr.head_sha),
            image: None,
            principal: &Principal::System,
            trust: if trust { "trusted" } else { "untrusted" },
            pending: !trust && !approved,
            number: Some(number),
            head_ref: Some(&pr.head_ref),
            // A trusted head is a branch of the base repository a git instance can follow;
            // an untrusted one, approved or not, deploys at its commit only.
            source_branch: trust.then_some(pr.head_ref.as_str()),
            host: pr.host.as_deref(),
            repo: pr.repo.as_deref(),
        },
    )
    .await;
    match started {
        Ok(_) => Ok(()),
        // Another delivery is making it now (it deploys its own head), or it is being destroyed.
        Err(OneError::Conflict(why)) => {
            tracing::info!("previews: a pull request left alone: {why}");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::{PullRequested, approves, passes, trusted};
    use crate::settings::Settings;

    fn pr(from_fork: bool, login: &str, permission: &str) -> PullRequested {
        PullRequested {
            project_id: "prj_1".into(),
            number: 42,
            action: "opened".into(),
            head_sha: "a".repeat(40),
            head_ref: "feature/x".into(),
            base_ref: "main".into(),
            from_fork,
            author_login: login.into(),
            author_permission: permission.into(),
            labels: vec!["preview".into()],
            draft: false,
            command: None,
            commenter_login: None,
            commenter_permission: None,
            host: None,
            repo: None,
        }
    }

    #[test]
    fn only_a_writers_ever_preview_approves() {
        let comment = |command: &str, login: &str, permission: &str| PullRequested {
            action: "commented".into(),
            command: Some(command.into()),
            commenter_login: Some(login.into()),
            commenter_permission: Some(permission.into()),
            ..pr(true, "mallory", "read")
        };
        assert!(approves(&comment("preview", "ada", "write")));
        assert!(approves(&comment("preview", "ada", "admin")));
        assert!(
            !approves(&comment("preview", "mallory", "read")),
            "a reader"
        );
        assert!(!approves(&comment("preview", "ada", "unknown")));
        assert!(
            !approves(&comment("preview", "renovate[bot]", "admin")),
            "a bot"
        );
        assert!(
            !approves(&comment("deploy", "ada", "admin")),
            "another command"
        );
        assert!(!approves(&pr(false, "ada", "admin")), "not a comment");
    }

    #[test]
    fn trust_is_the_same_repository_and_write_access() {
        let s = Settings::default();
        assert!(trusted(&s, &pr(false, "ada", "write")));
        assert!(trusted(&s, &pr(false, "ada", "admin")));
        assert!(!trusted(&s, &pr(true, "ada", "admin")), "a fork");
        assert!(!trusted(&s, &pr(false, "ada", "read")));
        assert!(!trusted(&s, &pr(false, "ada", "unknown")));
        assert!(!trusted(&s, &pr(false, "renovate[bot]", "write")), "a bot");
        let listed = Settings {
            trusted_bots: vec!["renovate[bot]".into()],
            ..Settings::default()
        };
        assert!(trusted(&listed, &pr(false, "renovate[bot]", "write")));
        assert!(!trusted(&listed, &pr(true, "renovate[bot]", "write")));
    }

    #[test]
    fn the_filters_let_through_what_they_name() {
        let open = Settings::default();
        assert!(passes(&open, &pr(false, "ada", "write")));
        let mut draft = pr(false, "ada", "write");
        draft.draft = true;
        assert!(!passes(&open, &draft), "drafts wait by default");
        let labelled = Settings {
            labels: vec!["deploy-preview".into()],
            ..Settings::default()
        };
        assert!(!passes(&labelled, &pr(false, "ada", "write")));
        let based = Settings {
            base_branches: vec!["release/*".into()],
            ..Settings::default()
        };
        assert!(!passes(&based, &pr(false, "ada", "write")), "base main");
    }
}
