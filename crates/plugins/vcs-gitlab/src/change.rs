//! GitLab as the host of a `GitOps` target's repository (spec 028 / H07): the changes Ever
//! One proposes there, with the connection's token (it needs at least Developer on the project).
//!
//! - A proposal is **one commit** through the commits API, whose actions create, update or delete
//!   each file. GitLab's commits API cannot be told which parent to expect, so the branch is read
//!   first and a branch that is no longer at the parent the caller saw is refused before anything
//!   is written. For a push between that read and the commit, each action names the last commit of
//!   its file at that parent (`last_commit_id`): GitLab refuses the commit when the file changed
//!   since, and a push to other files stays below it. The commit is always on top of the branch:
//!   never a force-push.
//! - Change requests are merge requests. Closing one adds a note first (why: "superseded by
//!   !N"); a merge is GitLab's own, refused as a conflict when GitLab will not merge it (draft,
//!   pipeline, conflicts, approvals, already merged).
//!
//! A connection without a credential writes nothing.

use ever_one_core::OneError;
use ever_one_vcs_api::{
    ChangeRequest, ChangeRequestState, CommitState, CommitStatus, Credential, FileChange, RepoRef,
    SourceCx, with_marker,
};
use reqwest::Method;
use serde_json::{Value, json};

use crate::GitLab;
use crate::api::{enc, project_path, upstream};

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// GitLab's own words for a refused write (`message` or `error`), shortened.
fn said(v: &Value) -> String {
    let message =
        v.get("message")
            .or_else(|| v.get("error"))
            .map_or_else(String::new, |m| match m {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            });
    message.chars().take(300).collect()
}

/// A refused write as an error: conflicts as conflicts, missing access as forbidden.
fn refused(status: u16, v: &Value, what: &str) -> OneError {
    match status {
        403 => OneError::forbidden(format!(
            "GitLab refused to {what} (the token needs Developer on the project): {}",
            said(v)
        )),
        404 => OneError::not_found(format!("GitLab: {}", said(v))),
        400 | 405 | 406 | 409 | 422 => OneError::Conflict(format!("GitLab: {}", said(v))),
        429 => OneError::too_many(format!("GitLab rate limit: {}", said(v))),
        s => upstream(format!("{s} trying to {what}: {}", said(v))),
    }
}

/// GitLab's name for a contract state (GitLab has no `error`: an error is a failure there).
const fn gitlab_state(state: CommitState) -> &'static str {
    match state {
        CommitState::Pending => "pending",
        CommitState::Success => "success",
        CommitState::Failure | CommitState::Error => "failed",
    }
}

/// Whether a refused status is GitLab saying the context is already in that state: posting the
/// same state twice answers 400 "Cannot transition status", which is the outcome we wanted.
fn is_repeated_state(status: u16, v: &Value) -> bool {
    status == 400 && said(v).contains("Cannot transition status")
}

/// Notes a page of the list holds at most.
const NOTES_PER_PAGE: usize = 100;
/// Pages of notes read while looking for a marker (5,000 notes).
const MAX_NOTE_PAGES: u32 = 50;

impl GitLab {
    /// The token a connection writes with.
    fn write_token(&self, cx: &SourceCx) -> Result<String, OneError> {
        if cx
            .base_url
            .as_deref()
            .is_some_and(|b| b.trim_end_matches('/') != self.0.api.base)
        {
            return Err(OneError::invalid(
                "this GitLab provider serves its configured instance only",
            ));
        }
        match &cx.credential {
            Credential::Token { value, .. } => Ok(value.clone()),
            Credential::None => Err(OneError::forbidden(
                "a connection without a credential proposes no changes: connect the project with a token",
            )),
            other => Err(OneError::invalid(format!(
                "a GitLab connection is a token or none, not `{}`",
                other.kind()
            ))),
        }
    }

    /// The commit `branch` points at; `None` when the branch does not exist.
    async fn branch_head(
        &self,
        token: &str,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<Option<String>, OneError> {
        let path = format!(
            "/projects/{}/repository/branches/{}",
            project_path(repo),
            enc(branch)
        );
        let (status, v) = self
            .0
            .api
            .call(token, Method::GET, &path, &[], None)
            .await?;
        match status {
            200 => Ok(v
                .pointer("/commit/id")
                .and_then(Value::as_str)
                .map(str::to_owned)),
            404 => Ok(None),
            s => Err(refused(s, &v, "read a branch")),
        }
    }

    /// The last commit up to `sha` that changed `path`; `None` when there is no such file at `sha`.
    async fn last_commit_of(
        &self,
        token: &str,
        repo: &RepoRef,
        sha: &str,
        path: &str,
    ) -> Result<Option<String>, OneError> {
        let at = format!(
            "/projects/{}/repository/files/{}",
            project_path(repo),
            enc(path)
        );
        let response = self
            .0
            .api
            .raw(token, Method::HEAD, &at, &[("ref", sha)])
            .await?;
        match response.status().as_u16() {
            200 => response
                .headers()
                .get("x-gitlab-last-commit-id")
                .and_then(|id| id.to_str().ok())
                .map(|id| Some(id.to_owned()))
                .ok_or_else(|| upstream(format!("GitLab named no last commit of `{path}`"))),
            404 => Ok(None),
            s => Err(upstream(format!("{s} looking for `{path}`"))),
        }
    }

    pub(crate) async fn chg_create_branch(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        name: &str,
        from_sha: &str,
    ) -> Result<(), OneError> {
        let token = self.write_token(cx)?;
        let key = project_path(repo);
        let commit = format!("/projects/{key}/repository/commits/{}", enc(from_sha));
        let (status, v) = self
            .0
            .api
            .call(&token, Method::GET, &commit, &[], None)
            .await?;
        match status {
            200 => {}
            400 | 404 => {
                return Err(OneError::not_found(format!(
                    "the commit `{from_sha}` in {}",
                    repo.full_name()
                )));
            }
            s => return Err(refused(s, &v, "read a commit")),
        }
        // GitLab answers 400 both for an unknown ref and for a branch that exists: the commit was
        // looked up first, so 400 here means the branch.
        let (status, v) = self
            .0
            .api
            .call(
                &token,
                Method::POST,
                &format!("/projects/{key}/repository/branches"),
                &[("branch", name), ("ref", from_sha)],
                None,
            )
            .await?;
        match status {
            200 | 201 => Ok(()),
            400 | 409 => Err(OneError::Conflict(format!(
                "the branch `{name}` exists in {}: {}",
                repo.full_name(),
                said(&v)
            ))),
            s => Err(refused(s, &v, "create a branch")),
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
        let token = self.write_token(cx)?;
        // The commits API takes no expected parent: the branch must still be where the caller
        // saw it before anything is written.
        let head = self.branch_head(&token, repo, branch).await?;
        if head.as_deref() != Some(parent_sha) {
            return Err(OneError::Conflict(format!(
                "the branch `{branch}` of {} is at {}, not at {parent_sha}",
                repo.full_name(),
                head.as_deref().unwrap_or("nothing")
            )));
        }
        let mut actions = Vec::with_capacity(files.len());
        for file in files {
            let last = self
                .last_commit_of(&token, repo, parent_sha, &file.path)
                .await?;
            let name = match (&file.content, &last) {
                (None, _) => "delete",
                (Some(_), Some(_)) => "update",
                (Some(_), None) => "create",
            };
            let mut action = json!({ "action": name, "file_path": file.path });
            if let Some(content) = &file.content {
                action["content"] = json!(content);
            }
            if let Some(last) = last {
                action["last_commit_id"] = json!(last);
            }
            actions.push(action);
        }
        let body = json!({ "branch": branch, "commit_message": message, "actions": actions });
        let (status, v) = self
            .0
            .api
            .call(
                &token,
                Method::POST,
                &format!("/projects/{}/repository/commits", project_path(repo)),
                &[],
                Some(&body),
            )
            .await?;
        match status {
            200 | 201 => text(&v, "id").ok_or_else(|| upstream("GitLab answered no commit id")),
            s => Err(refused(s, &v, "commit")),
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
        let token = self.write_token(cx)?;
        let request = json!({
            "source_branch": head, "target_branch": base, "title": title, "description": body
        });
        let (status, v) = self
            .0
            .api
            .call(
                &token,
                Method::POST,
                &format!("/projects/{}/merge_requests", project_path(repo)),
                &[],
                Some(&request),
            )
            .await?;
        match status {
            200 | 201 => Ok(ChangeRequest {
                number: v
                    .get("iid")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| upstream("GitLab answered no merge request iid"))?,
                url: text(&v, "web_url").unwrap_or_default(),
            }),
            s => Err(refused(s, &v, "open a merge request")),
        }
    }

    async fn merge_request_json(
        &self,
        token: &str,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<Value>, OneError> {
        let path = format!("/projects/{}/merge_requests/{number}", project_path(repo));
        let (status, v) = self
            .0
            .api
            .call(token, Method::GET, &path, &[], None)
            .await?;
        match status {
            200 => Ok(Some(v)),
            404 => Ok(None),
            s => Err(refused(s, &v, "read a merge request")),
        }
    }

    pub(crate) async fn chg_state(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<ChangeRequestState>, OneError> {
        let token = self.write_token(cx)?;
        let Some(mr) = self.merge_request_json(&token, repo, number).await? else {
            return Ok(None);
        };
        Ok(Some(match text(&mr, "state").as_deref() {
            Some("opened") => ChangeRequestState {
                state: "open".into(),
                merge_sha: None,
            },
            Some("merged") => ChangeRequestState {
                state: "merged".into(),
                merge_sha: text(&mr, "merge_commit_sha").or_else(|| text(&mr, "squash_commit_sha")),
            },
            // `closed`, and `locked` (a merge request GitLab is closing).
            _ => ChangeRequestState {
                state: "closed".into(),
                merge_sha: None,
            },
        }))
    }

    pub(crate) async fn chg_close(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
        comment: &str,
    ) -> Result<(), OneError> {
        let token = self.write_token(cx)?;
        let base = format!("/projects/{}/merge_requests/{number}", project_path(repo));
        if !comment.is_empty() {
            let (status, v) = self
                .0
                .api
                .call(
                    &token,
                    Method::POST,
                    &format!("{base}/notes"),
                    &[],
                    Some(&json!({ "body": comment })),
                )
                .await?;
            if !matches!(status, 200 | 201) {
                return Err(refused(status, &v, "comment on a merge request"));
            }
        }
        let (status, v) = self
            .0
            .api
            .call(
                &token,
                Method::PUT,
                &base,
                &[],
                Some(&json!({ "state_event": "close" })),
            )
            .await?;
        match status {
            200 => Ok(()),
            s => Err(refused(s, &v, "close a merge request")),
        }
    }

    pub(crate) async fn chg_merge(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<String, OneError> {
        let token = self.write_token(cx)?;
        let path = format!(
            "/projects/{}/merge_requests/{number}/merge",
            project_path(repo)
        );
        let (status, v) = self
            .0
            .api
            .call(&token, Method::PUT, &path, &[], Some(&json!({})))
            .await?;
        if status != 200 {
            return Err(refused(status, &v, "merge a merge request"));
        }
        if let Some(sha) = text(&v, "merge_commit_sha").or_else(|| text(&v, "squash_commit_sha")) {
            return Ok(sha);
        }
        // A project that merges by fast-forward makes no merge commit: the target branch's head
        // is the merge.
        let target = text(&v, "target_branch").unwrap_or_else(|| "main".into());
        self.branch_head(&token, repo, &target)
            .await?
            .ok_or_else(|| upstream("the merge request's target branch is gone"))
    }

    pub(crate) async fn chg_set_status(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        sha: &str,
        status: &CommitStatus,
    ) -> Result<(), OneError> {
        let token = self.write_token(cx)?;
        let mut body = json!({
            "state": gitlab_state(status.state),
            "name": status.context,
            "description": status.description,
        });
        if let Some(url) = &status.target_url {
            body["target_url"] = json!(url);
        }
        let path = format!("/projects/{}/statuses/{}", project_path(repo), enc(sha));
        let (code, v) = self
            .0
            .api
            .call(&token, Method::POST, &path, &[], Some(&body))
            .await?;
        match code {
            200 | 201 => Ok(()),
            _ if is_repeated_state(code, &v) => Ok(()),
            s => Err(refused(s, &v, "set a commit status")),
        }
    }

    /// The newest note on the merge request that carries `marker` (system notes skipped).
    async fn marked_note(
        &self,
        token: &str,
        notes: &str,
        marker: &str,
    ) -> Result<Option<u64>, OneError> {
        if marker.is_empty() {
            return Ok(None);
        }
        let mut newest: Option<u64> = None;
        for page in 1..=MAX_NOTE_PAGES {
            let page = page.to_string();
            let (code, v) = self
                .0
                .api
                .call(
                    token,
                    Method::GET,
                    notes,
                    &[
                        ("per_page", "100"),
                        ("page", page.as_str()),
                        ("order_by", "created_at"),
                        ("sort", "asc"),
                    ],
                    None,
                )
                .await?;
            if code != 200 {
                return Err(refused(code, &v, "read merge request notes"));
            }
            let list = v.as_array().map_or(&[][..], Vec::as_slice);
            for note in list {
                let system = note.get("system").and_then(Value::as_bool) == Some(true);
                let carries = note
                    .get("body")
                    .and_then(Value::as_str)
                    .is_some_and(|b| b.contains(marker));
                if let (false, true, Some(id)) =
                    (system, carries, note.get("id").and_then(Value::as_u64))
                {
                    newest = newest.max(Some(id));
                }
            }
            if list.len() < NOTES_PER_PAGE {
                break;
            }
        }
        Ok(newest)
    }

    /// Edits note `id`; `false` when GitLab no longer has it.
    async fn edit_note(
        &self,
        token: &str,
        notes: &str,
        id: u64,
        body: &str,
    ) -> Result<bool, OneError> {
        let (code, v) = self
            .0
            .api
            .call(
                token,
                Method::PUT,
                &format!("{notes}/{id}"),
                &[],
                Some(&json!({ "body": body })),
            )
            .await?;
        match code {
            200 => Ok(true),
            404 => Ok(false),
            s => Err(refused(s, &v, "edit a merge request note")),
        }
    }

    pub(crate) async fn chg_upsert_note(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
        marker: &str,
        body: &str,
        known: Option<&str>,
    ) -> Result<String, OneError> {
        let token = self.write_token(cx)?;
        let notes = format!(
            "/projects/{}/merge_requests/{number}/notes",
            project_path(repo)
        );
        let body = with_marker(marker, body);
        if let Some(id) = known.and_then(|k| k.parse::<u64>().ok())
            && self.edit_note(&token, &notes, id, &body).await?
        {
            return Ok(id.to_string());
        }
        if let Some(id) = self.marked_note(&token, &notes, marker).await?
            && self.edit_note(&token, &notes, id, &body).await?
        {
            return Ok(id.to_string());
        }
        let (code, v) = self
            .0
            .api
            .call(
                &token,
                Method::POST,
                &notes,
                &[],
                Some(&json!({ "body": body })),
            )
            .await?;
        match code {
            200 | 201 => v
                .get("id")
                .and_then(Value::as_u64)
                .map(|id| id.to_string())
                .ok_or_else(|| upstream("GitLab answered no note id")),
            s => Err(refused(s, &v, "comment on a merge request")),
        }
    }
}
