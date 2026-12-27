//! The GitLab REST v4 calls the provider needs (gitlab.com or a self-managed instance).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_core::OneError;
use ever_one_vcs_api::{ChangedFiles, FileAt, HostAccount, Owner, RepoRef, RepoSummary};
use serde_json::{Value, json};

/// A GitLab instance.
#[derive(Clone)]
pub(crate) struct Api {
    pub(crate) http: reqwest::Client,
    /// `https://gitlab.com` (no trailing slash).
    pub(crate) base: String,
}

/// Pages of 100 a directory listing may take (5,000 entries).
const MAX_TREE_PAGES: u32 = 50;

pub(crate) fn upstream(message: impl Into<String>) -> OneError {
    OneError::Upstream {
        service: "gitlab".into(),
        message: message.into(),
    }
}

/// A path segment as GitLab wants it in a URL (`group/sub/repo` → `group%2Fsub%2Frepo`).
#[must_use]
pub(crate) fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>()
}

/// A project as GitLab addresses it in a URL: its encoded path, or its numeric id.
pub(crate) fn project_path(repo: &RepoRef) -> String {
    enc(&format!("{}/{}", repo.owner, repo.repo))
}

fn summary_of(p: &Value) -> RepoSummary {
    let text = |k: &str| {
        p.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    RepoSummary {
        owner: p
            .get("namespace")
            .and_then(|n| n.get("full_path"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        name: text("path"),
        private: text("visibility") != "public",
        default_branch: p
            .get("default_branch")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_owned(),
        html_url: text("web_url"),
    }
}

impl Api {
    pub(crate) async fn call(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<(u16, Value), OneError> {
        let mut request = self
            .http
            .request(method, format!("{}/api/v4{path}", self.base))
            .query(query);
        // No token: a public project read anonymously (a `none` connection, spec 029).
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        if let Some(b) = body {
            request = request.json(b);
        }
        let response = request
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        let value = response.json::<Value>().await.unwrap_or(Value::Null);
        if status == 401 {
            return Err(OneError::forbidden(
                "GitLab refused the token: reconnect GitLab",
            ));
        }
        Ok((status, value))
    }

    /// A call whose answer is not JSON (a file's bytes, a `HEAD`): the response as it came.
    pub(crate) async fn raw(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<reqwest::Response, OneError> {
        let mut request = self
            .http
            .request(method, format!("{}/api/v4{path}", self.base))
            .query(query);
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        if response.status().as_u16() == 401 {
            return Err(OneError::forbidden(
                "GitLab refused the token: reconnect GitLab",
            ));
        }
        Ok(response)
    }

    async fn get_ok(
        &self,
        token: &str,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value, OneError> {
        let (status, body) = self
            .call(token, reqwest::Method::GET, path, query, None)
            .await?;
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(upstream(format!("{status} on {path}")))
        }
    }

    /// Whether a token sees at least one project (the linking proof, spec 029 / H08 decision 4).
    pub(crate) async fn sees_a_project(&self, token: &str) -> Result<bool, OneError> {
        let list = self
            .get_ok(
                token,
                "/projects",
                &[
                    ("membership", "true"),
                    ("per_page", "1"),
                    ("simple", "true"),
                ],
            )
            .await?;
        Ok(list.as_array().is_some_and(|a| !a.is_empty()))
    }

    pub(crate) async fn whoami(&self, token: &str) -> Result<HostAccount, OneError> {
        let me = self.get_ok(token, "/user", &[]).await?;
        Ok(HostAccount {
            id: me.get("id").map(Value::to_string).unwrap_or_default(),
            login: me
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            avatar_url: me
                .get("avatar_url")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    pub(crate) async fn owners(&self, token: &str) -> Result<Vec<Owner>, OneError> {
        let me = self.whoami(token).await?;
        let groups = self
            .get_ok(
                token,
                "/groups",
                &[("min_access_level", "30"), ("per_page", "100")],
            )
            .await?;
        let mut out = vec![Owner {
            login: me.login,
            kind: "user".into(),
        }];
        out.extend(
            groups
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|g| g.get("full_path").and_then(Value::as_str))
                .map(|p| Owner {
                    login: p.to_owned(),
                    kind: "organization".into(),
                }),
        );
        Ok(out)
    }

    pub(crate) async fn repos(
        &self,
        token: &str,
        owner: &str,
    ) -> Result<Vec<RepoSummary>, OneError> {
        let me = self.whoami(token).await?;
        let path = if owner == me.login {
            format!("/users/{}/projects", enc(owner))
        } else {
            format!("/groups/{}/projects", enc(owner))
        };
        let list = self
            .get_ok(
                token,
                &path,
                &[("order_by", "last_activity_at"), ("per_page", "100")],
            )
            .await?;
        Ok(list
            .as_array()
            .into_iter()
            .flatten()
            .map(summary_of)
            .collect())
    }

    pub(crate) async fn repo(
        &self,
        token: &str,
        repo: &RepoRef,
    ) -> Result<Option<(RepoSummary, i64)>, OneError> {
        self.project(token, &project_path(repo)).await
    }

    /// A project by encoded path or numeric id, with its id; `None` when invisible.
    pub(crate) async fn project(
        &self,
        token: &str,
        key: &str,
    ) -> Result<Option<(RepoSummary, i64)>, OneError> {
        let (status, p) = self
            .call(
                token,
                reqwest::Method::GET,
                &format!("/projects/{key}"),
                &[],
                None,
            )
            .await?;
        match status {
            200 => Ok(Some((
                summary_of(&p),
                p.get("id").and_then(Value::as_i64).unwrap_or(0),
            ))),
            403 | 404 => Ok(None),
            s => Err(upstream(format!("{s} reading the project"))),
        }
    }

    pub(crate) async fn branches(
        &self,
        token: &str,
        repo: &RepoRef,
    ) -> Result<Vec<String>, OneError> {
        let list = self
            .get_ok(
                token,
                &format!("/projects/{}/repository/branches", project_path(repo)),
                &[("per_page", "100")],
            )
            .await?;
        Ok(list
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b.get("name").and_then(Value::as_str).map(str::to_owned))
            .collect())
    }

    /// The commit at the tip of `branch`, `None` when the branch does not exist.
    pub(crate) async fn head(
        &self,
        token: &str,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<Option<String>, OneError> {
        self.head_at(token, &project_path(repo), branch).await
    }

    /// [`Api::head`] by project key (encoded path or id).
    pub(crate) async fn head_at(
        &self,
        token: &str,
        key: &str,
        branch: &str,
    ) -> Result<Option<String>, OneError> {
        let (status, b) = self
            .call(
                token,
                reqwest::Method::GET,
                &format!("/projects/{key}/repository/branches/{}", enc(branch)),
                &[],
                None,
            )
            .await?;
        match status {
            200 => Ok(b
                .get("commit")
                .and_then(|c| c.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned)),
            404 => Ok(None),
            s => Err(upstream(format!("{s} reading a branch"))),
        }
    }

    pub(crate) async fn create_repo(
        &self,
        token: &str,
        owner: &str,
        name: &str,
        private: bool,
    ) -> Result<RepoSummary, OneError> {
        let me = self.whoami(token).await?;
        let mut body = json!({
            "name": name, "path": name, "initialize_with_readme": true,
            "visibility": if private { "private" } else { "public" },
        });
        if owner != me.login {
            let group = self
                .get_ok(token, &format!("/groups/{}", enc(owner)), &[])
                .await?;
            body["namespace_id"] = group.get("id").cloned().unwrap_or(Value::Null);
        }
        let (status, p) = self
            .call(token, reqwest::Method::POST, "/projects", &[], Some(&body))
            .await?;
        match status {
            201 => Ok(summary_of(&p)),
            400 if p.to_string().contains("taken") => Err(OneError::Conflict(format!(
                "name-collision: {owner}/{name} already exists"
            ))),
            s => Err(upstream(format!("{s} creating the project"))),
        }
    }

    /// A file at a ref: its content, blob id and the last commit that touched it.
    pub(crate) async fn file(
        &self,
        token: &str,
        repo: &RepoRef,
        path: &str,
        git_ref: &str,
    ) -> Result<Option<(FileAt, String)>, OneError> {
        let (status, f) = self
            .call(
                token,
                reqwest::Method::GET,
                &format!(
                    "/projects/{}/repository/files/{}",
                    project_path(repo),
                    enc(path)
                ),
                &[("ref", git_ref)],
                None,
            )
            .await?;
        match status {
            200 => {
                let raw = f
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .replace('\n', "");
                let bytes = STANDARD
                    .decode(raw)
                    .map_err(|_| upstream("a file that is not base64"))?;
                let content = String::from_utf8(bytes)
                    .map_err(|_| OneError::invalid("the file is not UTF-8 text"))?;
                let text = |k: &str| {
                    f.get(k)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                };
                Ok(Some((
                    FileAt {
                        content,
                        sha: text("blob_id"),
                    },
                    text("last_commit_id"),
                )))
            }
            404 => Ok(None),
            s => Err(upstream(format!("{s} reading a file"))),
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the host's files API one-to-one"
    )]
    pub(crate) async fn write(
        &self,
        token: &str,
        repo: &RepoRef,
        path: &str,
        content: &str,
        message: &str,
        branch: &str,
        last_commit: Option<&str>,
    ) -> Result<(), OneError> {
        let mut body = json!({
            "branch": branch, "content": STANDARD.encode(content), "encoding": "base64",
            "commit_message": message,
        });
        let method = if let Some(c) = last_commit {
            body["last_commit_id"] = json!(c);
            reqwest::Method::PUT
        } else {
            reqwest::Method::POST
        };
        let (status, r) = self
            .call(
                token,
                method,
                &format!(
                    "/projects/{}/repository/files/{}",
                    project_path(repo),
                    enc(path)
                ),
                &[],
                Some(&body),
            )
            .await?;
        match status {
            200 | 201 => Ok(()),
            400 | 409
                if r.to_string().contains("already exists")
                    || r.to_string().contains("changed") =>
            {
                Err(OneError::Conflict(
                    "stale: the file changed since it was read — read it again".into(),
                ))
            }
            s => Err(upstream(format!("{s} writing a file"))),
        }
    }

    pub(crate) async fn delete(
        &self,
        token: &str,
        repo: &RepoRef,
        path: &str,
        message: &str,
        branch: &str,
        last_commit: &str,
    ) -> Result<(), OneError> {
        let body =
            json!({ "branch": branch, "commit_message": message, "last_commit_id": last_commit });
        let (status, _) = self
            .call(
                token,
                reqwest::Method::DELETE,
                &format!(
                    "/projects/{}/repository/files/{}",
                    project_path(repo),
                    enc(path)
                ),
                &[],
                Some(&body),
            )
            .await?;
        match status {
            200 | 204 => Ok(()),
            400 | 409 => Err(OneError::Conflict(
                "stale: the file changed since it was read".into(),
            )),
            s => Err(upstream(format!("{s} deleting a file"))),
        }
    }

    /// Paths changed between two commits of a project (key: encoded path or id).
    pub(crate) async fn compare_at(
        &self,
        token: &str,
        key: &str,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        let (status, c) = self
            .call(
                token,
                reqwest::Method::GET,
                &format!("/projects/{key}/repository/compare"),
                &[("from", base), ("to", head), ("straight", "false")],
                None,
            )
            .await?;
        if status != 200 {
            return Ok(None);
        }
        Ok(Some(changed_of(c.get("diffs").unwrap_or(&Value::Null))))
    }

    /// File names directly under `dir` of a project (key: encoded path or id), every page of
    /// them. A listing longer than [`MAX_TREE_PAGES`] pages is an error, never a partial list: a
    /// missing name would read as a removed registry entry.
    pub(crate) async fn tree_at(
        &self,
        token: &str,
        key: &str,
        dir: &str,
        git_ref: &str,
    ) -> Result<Vec<String>, OneError> {
        let mut names = Vec::new();
        for page in 1..=MAX_TREE_PAGES {
            let page_text = page.to_string();
            let (status, list) = self
                .call(
                    token,
                    reqwest::Method::GET,
                    &format!("/projects/{key}/repository/tree"),
                    &[
                        ("path", dir.trim_end_matches('/')),
                        ("ref", git_ref),
                        ("per_page", "100"),
                        ("page", &page_text),
                    ],
                    None,
                )
                .await?;
            let entries = match status {
                200 => list.as_array().cloned().unwrap_or_default(),
                404 => return Ok(names),
                s => return Err(upstream(format!("{s} listing a directory"))),
            };
            let full = entries.len() == 100;
            names.extend(
                entries
                    .iter()
                    .filter(|e| e.get("type").and_then(Value::as_str) == Some("blob"))
                    .filter_map(|e| e.get("name").and_then(Value::as_str).map(str::to_owned)),
            );
            if !full {
                return Ok(names);
            }
        }
        Err(upstream("the directory is too long to list in full"))
    }

    /// A text file's content (key: encoded path or id); `None` when absent.
    pub(crate) async fn raw_at(
        &self,
        token: &str,
        key: &str,
        path: &str,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        let (status, f) = self
            .call(
                token,
                reqwest::Method::GET,
                &format!("/projects/{key}/repository/files/{}", enc(path)),
                &[("ref", git_ref)],
                None,
            )
            .await?;
        match status {
            200 => {
                let raw = f
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .replace('\n', "");
                let bytes = STANDARD
                    .decode(raw)
                    .map_err(|_| upstream("a file that is not base64"))?;
                String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|_| OneError::invalid("the file is not UTF-8 text"))
            }
            404 => Ok(None),
            s => Err(upstream(format!("{s} reading a file"))),
        }
    }

    /// Adds the team's hook (pushes, tag pushes and merge requests, spec 029 / H08 decision 8);
    /// returns its id.
    pub(crate) async fn add_hook(
        &self,
        token: &str,
        project_id: i64,
        url: &str,
        secret: &str,
    ) -> Result<i64, OneError> {
        let (status, h) = self
            .call(
                token,
                reqwest::Method::POST,
                &format!("/projects/{project_id}/hooks"),
                &[],
                Some(
                    &json!({ "url": url, "push_events": true, "tag_push_events": true,
                               "merge_requests_events": true, "note_events": true,
                               "token": secret,
                               "enable_ssl_verification": url.starts_with("https://") }),
                ),
            )
            .await?;
        match status {
            201 => Ok(h.get("id").and_then(Value::as_i64).unwrap_or(0)),
            403 => Err(OneError::forbidden(
                "adding a webhook needs Maintainer access to the GitLab project",
            )),
            s => Err(upstream(format!("{s} adding the webhook"))),
        }
    }

    /// Removes a hook this platform added (already gone counts as removed).
    pub(crate) async fn remove_hook(
        &self,
        token: &str,
        project_id: i64,
        hook_id: i64,
    ) -> Result<(), OneError> {
        let (status, _) = self
            .call(
                token,
                reqwest::Method::DELETE,
                &format!("/projects/{project_id}/hooks/{hook_id}"),
                &[],
                None,
            )
            .await?;
        match status {
            200..=299 | 404 => Ok(()),
            s => Err(upstream(format!("{s} removing the webhook"))),
        }
    }
}

/// GitLab compare/commit diffs → changed paths.
#[must_use]
pub(crate) fn changed_of(diffs: &Value) -> ChangedFiles {
    let mut files = ChangedFiles::default();
    for d in diffs.as_array().into_iter().flatten() {
        let path = |k: &str| {
            d.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let flag = |k: &str| d.get(k).and_then(Value::as_bool).unwrap_or(false);
        if flag("new_file") {
            files.added.push(path("new_path"));
        } else if flag("deleted_file") {
            files.removed.push(path("old_path"));
        } else if flag("renamed_file") {
            files.removed.push(path("old_path"));
            files.added.push(path("new_path"));
        } else {
            files.modified.push(path("new_path"));
        }
    }
    files
}
