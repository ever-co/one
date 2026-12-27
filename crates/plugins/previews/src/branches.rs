//! `previews.on_branch` (spec 033 / H12 decision 7): a push to a branch that one of the project's
//! `previews.branches` patterns matches makes or updates its `branch:` preview at the pushed
//! commit; a deleted branch destroys it. The platform asks, so the audit names it.

use async_trait::async_trait;
use ever_one_core::{Event, OneError, Principal, WorkspaceId};
use ever_one_deploy_api::PreviewRef;
use ever_one_plugin_api::EventConsumer;
use serde::Deserialize;

use crate::requests::{PreviewRequest, start_destroy, start_preview};
use crate::{Deps, settings, store};

/// What `source.branch` says (H08, `sources.route_branch`).
#[derive(Debug, Deserialize)]
struct BranchPushed {
    workspace_id: String,
    project_id: String,
    branch: String,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    deleted: bool,
}

/// Whether `text` matches `pattern`, where `*` stands for any run of characters (`/` too:
/// `feature/*` matches `feature/login/v2`).
pub(crate) fn glob(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

/// The consumer.
pub(crate) struct OnBranch(pub(crate) Deps);

#[async_trait]
impl EventConsumer for OnBranch {
    fn name(&self) -> &'static str {
        "previews.on_branch"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "source.branch"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Ok(pushed) = serde_json::from_value::<BranchPushed>(event.data.clone()) else {
            tracing::warn!("previews: a branch event that is not one");
            return Ok(());
        };
        // Only the sources plugin's topic speaks for a workspace's branches.
        if event.topic != format!("sources:{}", pushed.workspace_id) {
            return Ok(());
        }
        let Ok(workspace) = pushed.workspace_id.parse::<WorkspaceId>() else {
            return Ok(());
        };
        let Some(PreviewRef::Branch(branch)) = PreviewRef::parse(&pushed.branch) else {
            return Ok(());
        };
        let settings = {
            let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
            settings::of_project(&mut conn, workspace, &pushed.project_id).await?
        };
        if !settings.branches.iter().any(|p| glob(p, &branch)) {
            return Ok(());
        }
        let ref_key = PreviewRef::Branch(branch).key();
        if pushed.deleted {
            let live = {
                let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
                store::live_of(&mut conn, &pushed.project_id, &ref_key).await?
            };
            if let Some(id) = live {
                start_destroy(&self.0, workspace, &id, &ref_key, &Principal::System).await?;
            }
            return Ok(());
        }
        match start_preview(
            &self.0,
            &PreviewRequest {
                workspace,
                project_id: &pushed.project_id,
                ref_key: &ref_key,
                origin: "branch",
                commit: pushed.commit.as_deref(),
                image: None,
                principal: &Principal::System,
                trust: "trusted",
                pending: false,
                number: None,
                head_ref: None,
                source_branch: None,
                host: None,
                repo: None,
            },
        )
        .await
        {
            Ok(_) => Ok(()),
            // Another push of the branch is making it now (that one deploys its own head), or it
            // is being destroyed.
            Err(OneError::Conflict(why)) => {
                tracing::info!("previews: a branch push left alone: {why}");
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::glob;

    #[test]
    fn a_star_matches_any_run() {
        assert!(glob("feature/*", "feature/login"));
        assert!(glob("feature/*", "feature/login/v2"));
        assert!(glob("*", "main"));
        assert!(glob("release-*-rc", "release-1.2-rc"));
        assert!(glob("main", "main"));
        assert!(!glob("feature/*", "fix/login"));
        assert!(!glob("main", "maintenance"));
        assert!(!glob("release-*-rc", "release-1.2"));
    }
}
