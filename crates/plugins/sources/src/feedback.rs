//! Pull-request feedback (spec 033 / H12): consumer `sources.feedback` writes a preview's
//! `preview.feedback` to its pull request through the project's binding on that repository: the
//! commit status (`set_commit_status`) and the one marked comment (`upsert_pr_comment`), whose
//! ref it keeps so the next write edits it in place. The previews plugin renders both; this
//! consumer adds nothing to them.
//!
//! A host that refuses, cannot be reached, or does not give feedback is logged and the event is
//! done: an `Err` would hold every later event behind it, and the next change writes again.

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_plugin_api::EventConsumer;
use ever_one_vcs_api::{CommitStatus, RepoRef};
use serde::Deserialize;

use crate::Deps;
use crate::connections;
use crate::store;

/// What `preview.feedback` says (`previews`).
#[derive(Debug, Deserialize)]
struct Feedback {
    project_id: String,
    host: String,
    /// `owner/name`.
    repo: String,
    number: u64,
    head_sha: String,
    marker: String,
    body: String,
    #[serde(default)]
    status: Option<CommitStatus>,
}

/// Consumer `sources.feedback`.
pub(crate) struct WriteFeedback(pub(crate) Deps);

#[async_trait]
impl EventConsumer for WriteFeedback {
    fn name(&self) -> &'static str {
        "sources.feedback"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "preview.feedback"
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
        let Ok(feedback) = serde_json::from_value::<Feedback>(event.data.clone()) else {
            tracing::warn!("sources: a preview feedback event that is not one");
            return Ok(());
        };
        write(&self.0, workspace, &feedback).await
    }
}

/// Writes one preview's feedback to its pull request.
///
/// # Errors
/// Storage failures (the consumer retries the event).
async fn write(deps: &Deps, workspace: WorkspaceId, f: &Feedback) -> Result<(), OneError> {
    let Some((owner, name)) = f.repo.split_once('/') else {
        return Ok(());
    };
    let (binding, known) = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let binding =
            store::bindings_for_repo(&mut conn, &f.host, None, owner, name, Some(workspace))
                .await?
                .into_iter()
                .find(|b| {
                    b.project_id == f.project_id
                        && (b.health == "ok" || b.health == "webhook_failing")
                });
        let known: Option<String> = sqlx::query_scalar(
            "SELECT comment_ref FROM p_sources.pr_comments
              WHERE project_id = $1 AND host = $2 AND repo = $3 AND number = $4",
        )
        .bind(&f.project_id)
        .bind(&f.host)
        .bind(&f.repo)
        .bind(i64::try_from(f.number).unwrap_or(i64::MAX))
        .fetch_optional(&mut *conn)
        .await
        .map_err(store::pg)?;
        (binding, known)
    };
    let Some(binding) = binding else {
        tracing::info!(
            number = f.number,
            "sources: no healthy binding gives feedback here"
        );
        return Ok(());
    };
    let (_, provider, cx) = match connections::load(deps, workspace, &binding.connection_id).await {
        Ok(loaded) => loaded,
        Err(e) => {
            tracing::info!(number = f.number, error = %e, "sources: feedback without a connection");
            return Ok(());
        }
    };
    let repo = RepoRef {
        host: f.host.clone(),
        owner: owner.to_owned(),
        repo: name.to_owned(),
    };
    if let Some(status) = &f.status
        && let Err(e) = provider
            .set_commit_status(&cx, &repo, &f.head_sha, status)
            .await
    {
        tracing::info!(number = f.number, error = %e, "sources: a commit status was not set");
    }
    match provider
        .upsert_pr_comment(&cx, &repo, f.number, &f.marker, &f.body, known.as_deref())
        .await
    {
        Ok(comment) => {
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            sqlx::query(
                "INSERT INTO p_sources.pr_comments (project_id, host, repo, number, comment_ref)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (project_id, host, repo, number)
                 DO UPDATE SET comment_ref = EXCLUDED.comment_ref, updated_at = now()",
            )
            .bind(&f.project_id)
            .bind(&f.host)
            .bind(&f.repo)
            .bind(i64::try_from(f.number).unwrap_or(i64::MAX))
            .bind(&comment)
            .execute(&mut *conn)
            .await
            .map_err(store::pg)?;
        }
        Err(e) => {
            tracing::info!(number = f.number, error = %e, "sources: a preview comment was not written");
        }
    }
    Ok(())
}
