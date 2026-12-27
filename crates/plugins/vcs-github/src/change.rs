//! GitHub as the host of a `GitOps` target's repository (spec 028 / H07): the changes Ever
//! One proposes there.
//!
//! - A proposal is **one commit**, made through the Git Data API: a tree on the parent's, a commit
//!   with that one parent, then the branch moved only forward (`force: false`). A branch that is
//!   no longer at the parent the caller saw is refused before anything is written, and GitHub
//!   refuses a move that is not a fast-forward: never a force-push.
//! - Change requests are pull requests. Closing one comments first (why: "superseded by #N"); a
//!   merge is GitHub's own merge, refused as a conflict when GitHub will not merge it (checks,
//!   conflicts, branch rules, already merged).
//!
//! An installation writes with a token minted for the one repository with `contents: write` and
//! `pull_requests: write` (cached per repository for 50 minutes), whatever else the App was
//! granted; a personal token writes as itself; a connection without a credential writes nothing.

use ever_one_core::OneError;
use ever_one_vcs_api::{
    ChangeRequest, ChangeRequestState, Credential, FileChange, RepoRef, SourceCx,
};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use crate::GitHub;
use crate::api::{Api, fail, path_segment, upstream};
use crate::source::{repo_path, text};

/// How a write authenticates, and where it goes.
pub(crate) struct Writer {
    pub(crate) token: String,
    pub(crate) api: Api,
}

/// A stable spelling of a permission set, for a token cache key.
fn permission_key(permissions: &Value) -> String {
    let mut parts: Vec<String> = permissions
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("")))
                .collect()
        })
        .unwrap_or_default();
    parts.sort();
    parts.join(",")
}

impl Api {
    /// A write: the JSON GitHub answers (`Null` for an empty body), `None` for 404. GitHub's 405
    /// ("not mergeable") is a conflict like 409 and 422.
    pub(crate) async fn write(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: &Value,
    ) -> Result<Option<Value>, OneError> {
        let response = self
            .request(method, path, token)
            .json(body)
            .send()
            .await
            .map_err(upstream)?;
        match response.status() {
            StatusCode::NOT_FOUND => return Ok(None),
            StatusCode::METHOD_NOT_ALLOWED => {
                let detail: String = response
                    .text()
                    .await
                    .unwrap_or_default()
                    .chars()
                    .take(300)
                    .collect();
                return Err(OneError::Conflict(format!("GitHub: {detail}")));
            }
            status if !status.is_success() => return Err(fail(response).await),
            _ => {}
        }
        let bytes = response.bytes().await.map_err(upstream)?;
        if bytes.is_empty() {
            return Ok(Some(Value::Null));
        }
        serde_json::from_slice(&bytes).map(Some).map_err(upstream)
    }

    /// The commit a branch points at; `None` when the branch does not exist.
    async fn branch_head(
        &self,
        token: &str,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<Option<String>, OneError> {
        let path = format!("{}/git/ref/heads/{}", repo_path(repo), path_segment(branch));
        Ok(self
            .json_or_absent(self.request(Method::GET, &path, token))
            .await?
            .and_then(|v| text(&v, "/object/sha")))
    }

    /// A commit object (`tree`, `parents`); `None` when the repository has no such commit.
    async fn git_commit(
        &self,
        token: &str,
        repo: &RepoRef,
        sha: &str,
    ) -> Result<Option<Value>, OneError> {
        let path = format!("{}/git/commits/{}", repo_path(repo), path_segment(sha));
        self.json_or_absent(self.request(Method::GET, &path, token))
            .await
    }
}

fn not_written(what: &str, repo: &RepoRef) -> OneError {
    upstream(format!(
        "GitHub answered no {what} for {}",
        repo.full_name()
    ))
}

/// One tree entry: the new content, or `sha: null`, which removes the path.
fn tree_entry(file: &FileChange) -> Value {
    match &file.content {
        Some(content) => json!({
            "path": file.path, "mode": "100644", "type": "blob", "content": content
        }),
        None => json!({ "path": file.path, "mode": "100644", "type": "blob", "sha": Value::Null }),
    }
}

impl GitHub {
    /// A write token for an installation: the one repository, narrowed to `permissions`. Cached
    /// per repository and permission set for 50 minutes, so a token minted for one set is never
    /// reused for another.
    async fn installation_write_token(
        &self,
        cx: &SourceCx,
        installation: &str,
        repo: &RepoRef,
        permissions: &Value,
    ) -> Result<String, OneError> {
        let app = cx.app.as_ref().map_or("", |a| a.id.as_str());
        let key = format!(
            "{app}/{installation}/{}#write:{}",
            repo.full_name().to_ascii_lowercase(),
            permission_key(permissions)
        );
        let now = OffsetDateTime::now_utc();
        if let Some((token, until)) = self
            .0
            .install_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            && *until > now
        {
            return Ok(token.clone());
        }
        let jwt = self.jwt_for(cx)?;
        let permissions = permissions.clone();
        let minted = self
            .api_for(cx)
            .narrowed_token(
                &jwt,
                installation,
                Some(std::slice::from_ref(&repo.repo)),
                permissions,
            )
            .await;
        let (token, _) = match minted {
            Ok(minted) => minted,
            // GitHub answers 422 when the repository is not the installation's.
            Err(OneError::Conflict(why)) => {
                return Err(OneError::forbidden(format!(
                    "the installation cannot write {}: {why}",
                    repo.full_name()
                )));
            }
            Err(e) => return Err(e),
        };
        self.0
            .install_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, (token.clone(), now + Duration::minutes(50)));
        Ok(token)
    }

    async fn writer(&self, cx: &SourceCx, repo: &RepoRef) -> Result<Writer, OneError> {
        self.writer_with(
            cx,
            repo,
            &json!({ "contents": "write", "pull_requests": "write", "metadata": "read" }),
        )
        .await
    }

    /// As [`GitHub::writer`], an installation's token narrowed to `permissions`.
    pub(crate) async fn writer_with(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        permissions: &Value,
    ) -> Result<Writer, OneError> {
        self.same_instance(cx)?;
        match &cx.credential {
            Credential::Installation { id } => Ok(Writer {
                token: self
                    .installation_write_token(cx, id, repo, permissions)
                    .await?,
                api: self.api_for(cx),
            }),
            Credential::Token { value, .. } => Ok(Writer {
                token: value.clone(),
                api: self.0.api.clone(),
            }),
            Credential::None => Err(OneError::forbidden(
                "a connection without a credential proposes no changes: connect the repository through the GitHub App or with a token",
            )),
            other => Err(OneError::invalid(format!(
                "a GitHub connection is an installation, a token or none, not `{}`",
                other.kind()
            ))),
        }
    }

    pub(crate) async fn chg_create_branch(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        name: &str,
        from_sha: &str,
    ) -> Result<(), OneError> {
        let w = self.writer(cx, repo).await?;
        // GitHub answers 422 both for an unknown commit and for a branch that exists: the commit
        // is looked up first, so 422 below means the branch.
        if w.api.git_commit(&w.token, repo, from_sha).await?.is_none() {
            return Err(OneError::not_found(format!(
                "the commit `{from_sha}` in {}",
                repo.full_name()
            )));
        }
        let path = format!("{}/git/refs", repo_path(repo));
        let body = json!({ "ref": format!("refs/heads/{name}"), "sha": from_sha });
        match w.api.write(Method::POST, &path, &w.token, &body).await {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(OneError::not_found(format!(
                "the repository {}",
                repo.full_name()
            ))),
            Err(OneError::Conflict(_)) => Err(OneError::Conflict(format!(
                "the branch `{name}` exists in {}",
                repo.full_name()
            ))),
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn chg_commit_files(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        branch: &str,
        parent_sha: &str,
        files: &[FileChange],
        message: &str,
    ) -> Result<String, OneError> {
        let w = self.writer(cx, repo).await?;
        let base = repo_path(repo);
        // The branch must still be where the caller saw it (the contract's never-a-force-push).
        let head = w.api.branch_head(&w.token, repo, branch).await?;
        if head.as_deref() != Some(parent_sha) {
            return Err(OneError::Conflict(format!(
                "the branch `{branch}` of {} is at {}, not at {parent_sha}",
                repo.full_name(),
                head.as_deref().unwrap_or("nothing")
            )));
        }
        let parent = w
            .api
            .git_commit(&w.token, repo, parent_sha)
            .await?
            .ok_or_else(|| OneError::not_found(format!("the commit `{parent_sha}`")))?;
        let base_tree =
            text(&parent, "/tree/sha").ok_or_else(|| not_written("tree of the parent", repo))?;
        let entries: Vec<Value> = files.iter().map(tree_entry).collect();
        let tree = w
            .api
            .write(
                Method::POST,
                &format!("{base}/git/trees"),
                &w.token,
                &json!({ "base_tree": base_tree, "tree": entries }),
            )
            .await?
            .and_then(|v| text(&v, "/sha"))
            .ok_or_else(|| not_written("tree", repo))?;
        let commit = w
            .api
            .write(
                Method::POST,
                &format!("{base}/git/commits"),
                &w.token,
                &json!({ "message": message, "tree": tree, "parents": [parent_sha] }),
            )
            .await?
            .and_then(|v| text(&v, "/sha"))
            .ok_or_else(|| not_written("commit", repo))?;
        // Forward only: a branch that moved since the check above is refused by GitHub (422).
        let moved = w
            .api
            .write(
                Method::PATCH,
                &format!("{base}/git/refs/heads/{}", path_segment(branch)),
                &w.token,
                &json!({ "sha": commit, "force": false }),
            )
            .await;
        match moved {
            Ok(Some(_)) => Ok(commit),
            Ok(None) => Err(OneError::not_found(format!("the branch `{branch}`"))),
            Err(OneError::Conflict(why)) => Err(OneError::Conflict(format!(
                "the branch `{branch}` moved past {parent_sha}: {why}"
            ))),
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn chg_open(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<ChangeRequest, OneError> {
        let w = self.writer(cx, repo).await?;
        let path = format!("{}/pulls", repo_path(repo));
        let opened = w
            .api
            .write(
                Method::POST,
                &path,
                &w.token,
                &json!({ "title": title, "head": head, "base": base, "body": body }),
            )
            .await?
            .ok_or_else(|| OneError::not_found(format!("the repository {}", repo.full_name())))?;
        let number = opened
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| not_written("pull request number", repo))?;
        Ok(ChangeRequest {
            number,
            url: text(&opened, "/html_url").unwrap_or_default(),
        })
    }

    pub(crate) async fn chg_state(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<ChangeRequestState>, OneError> {
        let w = self.writer(cx, repo).await?;
        let path = format!("{}/pulls/{number}", repo_path(repo));
        let Some(pr) = w
            .api
            .json(w.api.request(Method::GET, &path, &w.token))
            .await?
        else {
            return Ok(None);
        };
        // An open pull request has a test merge commit too: only a merged one names its merge.
        if pr.get("merged").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(Some(ChangeRequestState {
                state: "merged".into(),
                merge_sha: text(&pr, "/merge_commit_sha"),
            }));
        }
        Ok(Some(ChangeRequestState {
            state: if text(&pr, "/state").as_deref() == Some("open") {
                "open".into()
            } else {
                "closed".into()
            },
            merge_sha: None,
        }))
    }

    pub(crate) async fn chg_close(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
        comment: &str,
    ) -> Result<(), OneError> {
        let w = self.writer(cx, repo).await?;
        let base = repo_path(repo);
        let missing =
            || OneError::not_found(format!("pull request #{number} of {}", repo.full_name()));
        if !comment.is_empty() {
            w.api
                .write(
                    Method::POST,
                    &format!("{base}/issues/{number}/comments"),
                    &w.token,
                    &json!({ "body": comment }),
                )
                .await?
                .ok_or_else(missing)?;
        }
        w.api
            .write(
                Method::PATCH,
                &format!("{base}/pulls/{number}"),
                &w.token,
                &json!({ "state": "closed" }),
            )
            .await?
            .ok_or_else(missing)?;
        Ok(())
    }

    pub(crate) async fn chg_merge(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<String, OneError> {
        let w = self.writer(cx, repo).await?;
        let path = format!("{}/pulls/{number}/merge", repo_path(repo));
        let merged = w
            .api
            .write(
                Method::PUT,
                &path,
                &w.token,
                &json!({ "merge_method": "merge" }),
            )
            .await?
            .ok_or_else(|| {
                OneError::not_found(format!("pull request #{number} of {}", repo.full_name()))
            })?;
        if merged.get("merged").and_then(Value::as_bool) != Some(true) {
            return Err(OneError::Conflict(format!(
                "GitHub did not merge pull request #{number}: {}",
                text(&merged, "/message").unwrap_or_default()
            )));
        }
        text(&merged, "/sha").ok_or_else(|| not_written("merge commit", repo))
    }
}
