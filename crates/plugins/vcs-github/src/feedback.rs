//! Feedback on commits and pull requests (spec 033 / H12 §3.7; H10 deploy statuses): commit
//! statuses, one marked comment per pull request, and GitHub's own deployments.
//!
//! An installation writes these with tokens of their own, narrowed to the one repository:
//! `statuses` and `pull_requests` for statuses and comments, `deployments` for deployments. They
//! are cached per permission set, so such a token is never reused for a contents write, nor the
//! reverse.

use ever_one_core::OneError;
use ever_one_vcs_api::{CommitState, CommitStatus, RepoRef, SourceCx, with_marker};
use reqwest::Method;
use serde_json::{Value, json};

use crate::GitHub;
use crate::api::{Api, path_segment, upstream};
use crate::source::{repo_path, text};

/// GitHub cuts a status description at 140 characters.
const DESCRIPTION_LIMIT: usize = 140;
/// Comments per page of a listing (GitHub's maximum).
const PAGE: usize = 100;

fn comment_permissions() -> Value {
    json!({ "statuses": "write", "pull_requests": "write", "metadata": "read" })
}

fn deployment_permissions() -> Value {
    json!({ "deployments": "write", "metadata": "read" })
}

/// A description as GitHub takes it: at most 140 characters.
fn description(line: &str) -> String {
    line.chars().take(DESCRIPTION_LIMIT).collect()
}

/// A deployment status state (GitHub's own names; a deployment in flight is `in_progress`).
fn deployment_state(state: CommitState) -> &'static str {
    match state {
        CommitState::Pending => "in_progress",
        other => other.as_str(),
    }
}

impl GitHub {
    pub(crate) async fn fb_set_status(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        sha: &str,
        status: &CommitStatus,
    ) -> Result<(), OneError> {
        let w = self.writer_with(cx, repo, &comment_permissions()).await?;
        let path = format!("{}/statuses/{}", repo_path(repo), path_segment(sha));
        let mut body = json!({
            "state": status.state.as_str(),
            "context": status.context,
            "description": description(&status.description),
        });
        if let Some(url) = &status.target_url {
            body["target_url"] = json!(url);
        }
        match w.api.write(Method::POST, &path, &w.token, &body).await {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(OneError::not_found(format!(
                "the repository {}",
                repo.full_name()
            ))),
            // GitHub answers 422 for a commit the repository does not have.
            Err(OneError::Conflict(why)) => Err(OneError::not_found(format!(
                "the commit `{sha}` in {}: {why}",
                repo.full_name()
            ))),
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn fb_upsert_comment(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
        marker: &str,
        body: &str,
        known: Option<&str>,
    ) -> Result<String, OneError> {
        let w = self.writer_with(cx, repo, &comment_permissions()).await?;
        let base = repo_path(repo);
        let text = with_marker(marker, body);
        let missing =
            || OneError::not_found(format!("pull request #{number} of {}", repo.full_name()));
        // The comment the caller saw, when it is still this pull request's.
        if let Some(id) = known.and_then(|k| k.parse::<u64>().ok())
            && comment_of(&w.api, &w.token, &base, id).await? == Some(number)
            && edit(&w.api, &w.token, &base, id, &text).await?
        {
            return Ok(id.to_string());
        }
        // Else the newest comment that carries the marker.
        if let Some(id) = newest_with(&w.api, &w.token, &base, number, marker)
            .await?
            .ok_or_else(missing)?
            && edit(&w.api, &w.token, &base, id, &text).await?
        {
            return Ok(id.to_string());
        }
        let created = w
            .api
            .write(
                Method::POST,
                &format!("{base}/issues/{number}/comments"),
                &w.token,
                &json!({ "body": text }),
            )
            .await?
            .ok_or_else(missing)?;
        created
            .get("id")
            .and_then(Value::as_u64)
            .map(|id| id.to_string())
            .ok_or_else(|| upstream("GitHub answered a comment without an id"))
    }

    pub(crate) async fn fb_report_deployment(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        sha: &str,
        environment: &str,
        state: CommitState,
        url: Option<&str>,
    ) -> Result<(), OneError> {
        let w = self
            .writer_with(cx, repo, &deployment_permissions())
            .await?;
        let base = repo_path(repo);
        let not_here = || OneError::not_found(format!("the repository {}", repo.full_name()));
        let listing = format!(
            "{base}/deployments?sha={}&environment={}&per_page=1",
            path_segment(sha),
            path_segment(environment)
        );
        // GitHub lists the newest first.
        let existing = w
            .api
            .json(w.api.request(Method::GET, &listing, &w.token))
            .await?
            .ok_or_else(not_here)?
            .as_array()
            .and_then(|list| list.first())
            .and_then(|d| d.get("id").and_then(Value::as_u64));
        let id = if let Some(id) = existing {
            id
        } else {
            let made = w
                .api
                .write(
                    Method::POST,
                    &format!("{base}/deployments"),
                    &w.token,
                    &json!({
                        "ref": sha,
                        "environment": environment,
                        "auto_merge": false,
                        "required_contexts": [],
                        "transient_environment": true,
                        "production_environment": false,
                    }),
                )
                .await
                .map_err(|e| match e {
                    OneError::Conflict(why) => OneError::not_found(format!(
                        "the commit `{sha}` in {}: {why}",
                        repo.full_name()
                    )),
                    other => other,
                })?
                .ok_or_else(not_here)?;
            made.get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| upstream("GitHub answered a deployment without an id"))?
        };
        let mut body = json!({ "state": deployment_state(state) });
        if let Some(url) = url {
            body["environment_url"] = json!(url);
        }
        w.api
            .write(
                Method::POST,
                &format!("{base}/deployments/{id}/statuses"),
                &w.token,
                &body,
            )
            .await?
            .ok_or_else(not_here)?;
        Ok(())
    }
}

/// The pull request number comment `id` belongs to; `None` when the comment is gone.
async fn comment_of(api: &Api, token: &str, base: &str, id: u64) -> Result<Option<u64>, OneError> {
    let path = format!("{base}/issues/comments/{id}");
    let Some(v) = api.json(api.request(Method::GET, &path, token)).await? else {
        return Ok(None);
    };
    Ok(text(&v, "/issue_url").and_then(|u| u.rsplit('/').next().and_then(|n| n.parse().ok())))
}

/// Replaces comment `id`'s body; whether the comment still exists.
async fn edit(api: &Api, token: &str, base: &str, id: u64, body: &str) -> Result<bool, OneError> {
    Ok(api
        .write(
            Method::PATCH,
            &format!("{base}/issues/comments/{id}"),
            token,
            &json!({ "body": body }),
        )
        .await?
        .is_some())
}

/// The id of the newest comment on pull request `number` that carries `marker`: the outer
/// `None` when the pull request is unknown, the inner one when no comment carries it.
async fn newest_with(
    api: &Api,
    token: &str,
    base: &str,
    number: u64,
    marker: &str,
) -> Result<Option<Option<u64>>, OneError> {
    let mut newest = None;
    let mut page = 1;
    loop {
        let path = format!("{base}/issues/{number}/comments?per_page={PAGE}&page={page}");
        let Some(list) = api.json(api.request(Method::GET, &path, token)).await? else {
            return Ok(None);
        };
        let list = list.as_array().cloned().unwrap_or_default();
        for comment in &list {
            let carries = !marker.is_empty()
                && comment
                    .get("body")
                    .and_then(Value::as_str)
                    .is_some_and(|b| b.contains(marker));
            if carries && let Some(id) = comment.get("id").and_then(Value::as_u64) {
                newest = Some(id);
            }
        }
        if list.len() < PAGE {
            return Ok(Some(newest));
        }
        page += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_description_is_cut_at_140_characters() {
        assert_eq!(description(&"é".repeat(200)).chars().count(), 140);
        assert_eq!(description("Ready"), "Ready");
    }

    #[test]
    fn a_pending_deployment_is_in_progress() {
        assert_eq!(deployment_state(CommitState::Pending), "in_progress");
        assert_eq!(deployment_state(CommitState::Success), "success");
        assert_eq!(deployment_state(CommitState::Failure), "failure");
        assert_eq!(deployment_state(CommitState::Error), "error");
    }
}
