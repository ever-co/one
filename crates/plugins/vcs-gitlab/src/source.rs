//! GitLab as a **workspace connection** (spec 029 / H08 decisions 6 and 8).
//!
//! The `sources` plugin owns the connection and passes its credential per call: an access token
//! (personal, group or project) or none, for public projects. Nothing here is stored.
//!
//! - **Clones** use the project's **deploy token** (`read_repository`, that project only) when
//!   `sources` holds one for the binding ([`SourceCx::repo_credential`]); it is created with the
//!   connection's token, which needs Maintainer. Without one the clone falls back to the
//!   connection's own token and the lease says so (`narrowed: false`). `internal_url` is the
//!   address builders on a private network clone through, while the API is called on the public
//!   one.
//! - **Webhooks** are installed with a secret `sources` generated; deliveries come back to
//!   `/v1/hooks/gitlab/<hook>` and are verified against it through the `SourceHooks` slot.

use ever_one_core::OneError;
use ever_one_vcs_api::source::{CLONE_TTL_MAX, TREE_LIMIT_MAX};
use ever_one_vcs_api::{
    ChangedFiles, CloneAuth, CloneCredential, CommitInfo, Credential, HookEvent, HookRef, HookSpec,
    PullRequestInfo, RefInfo, RepoCredential, RepoPermission, RepoRef, SourceCx, SourceRepo,
    TreeEntry, TreeKind,
};
use reqwest::Method;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use crate::GitLab;
use crate::api::{Api, enc, project_path, upstream};

/// How many pages of 100 a listing walks at most.
const PAGES_MAX: u32 = 10;
/// A deploy token lives a year (plan §4); `sources` renews it before.
const DEPLOY_TOKEN_DAYS: i64 = 365;

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn source_repo(p: &Value) -> Option<SourceRepo> {
    let path = p.get("path_with_namespace")?.as_str()?;
    let (owner, name) = path.rsplit_once('/')?;
    Some(SourceRepo {
        owner: owner.to_owned(),
        name: name.to_owned(),
        external_id: p.get("id").map(ToString::to_string),
        default_branch: text(p, "default_branch").unwrap_or_else(|| "main".into()),
        private: p.get("visibility").and_then(Value::as_str) != Some("public"),
        html_url: text(p, "web_url"),
    })
}

fn ref_infos(list: &Value) -> Vec<RefInfo> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            Some(RefInfo {
                name: text(r, "name")?,
                sha: r.pointer("/commit/id")?.as_str()?.to_owned(),
            })
        })
        .collect()
}

fn is_commit_id(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn basic(user: &str, secret: &str) -> CloneAuth {
    use base64::Engine as _;
    CloneAuth::Header {
        name: "Authorization".into(),
        value: format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{secret}"))
        ),
    }
}

fn refused(what: &str) -> OneError {
    OneError::forbidden(format!(
        "{what} needs Maintainer access to the GitLab project"
    ))
}

impl Api {
    /// One named ref through its own endpoint (`branches` or `tags`): the commit it points at.
    async fn named_ref(
        &self,
        token: &str,
        key: &str,
        what: &str,
        name: &str,
    ) -> Result<Option<String>, OneError> {
        let (status, v) = self
            .call(
                token,
                Method::GET,
                &format!("/projects/{key}/repository/{what}/{}", enc(name)),
                &[],
                None,
            )
            .await?;
        match status {
            200 => Ok(v
                .pointer("/commit/id")
                .and_then(Value::as_str)
                .map(str::to_owned)),
            403 | 404 => Ok(None),
            s => Err(upstream(format!("{s} reading a ref"))),
        }
    }

    async fn commit_json(
        &self,
        token: &str,
        key: &str,
        sha: &str,
    ) -> Result<Option<Value>, OneError> {
        let (status, v) = self
            .call(
                token,
                Method::GET,
                &format!("/projects/{key}/repository/commits/{}", enc(sha)),
                &[],
                None,
            )
            .await?;
        match status {
            200 => Ok(Some(v)),
            400 | 403 | 404 => Ok(None),
            s => Err(upstream(format!("{s} reading a commit"))),
        }
    }
}

impl GitLab {
    /// The token a connection reads with (`""`: anonymously).
    fn source_token(&self, cx: &SourceCx) -> Result<String, OneError> {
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
            Credential::None => Ok(String::new()),
            other => Err(OneError::invalid(format!(
                "a GitLab connection is a token or none, not `{}`",
                other.kind()
            ))),
        }
    }

    pub(crate) async fn src_repos(
        &self,
        cx: &SourceCx,
        query: Option<&str>,
        page: u32,
    ) -> Result<Vec<SourceRepo>, OneError> {
        let token = self.source_token(cx)?;
        if token.is_empty() {
            // A public connection has no list: projects are named by URL.
            return Ok(Vec::new());
        }
        let page = page.max(1).to_string();
        let mut params = vec![
            ("membership", "true"),
            ("order_by", "last_activity_at"),
            ("per_page", "100"),
            ("page", page.as_str()),
        ];
        if let Some(q) = query {
            params.push(("search", q));
        }
        let (status, list) = self
            .0
            .api
            .call(&token, Method::GET, "/projects", &params, None)
            .await?;
        if status != 200 {
            return Err(upstream(format!("{status} listing projects")));
        }
        Ok(list
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(source_repo)
            .collect())
    }

    pub(crate) async fn src_repo_info(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<SourceRepo>, OneError> {
        let token = self.source_token(cx)?;
        let (status, p) = self
            .0
            .api
            .call(
                &token,
                Method::GET,
                &format!("/projects/{}", project_path(repo)),
                &[],
                None,
            )
            .await?;
        match status {
            200 => Ok(source_repo(&p)),
            403 | 404 => Ok(None),
            s => Err(upstream(format!("{s} reading the project"))),
        }
    }

    async fn refs(
        &self,
        token: &str,
        repo: &RepoRef,
        what: &str,
        pages: std::ops::RangeInclusive<u32>,
    ) -> Result<Vec<RefInfo>, OneError> {
        let mut out = Vec::new();
        for page in pages {
            let page = page.to_string();
            let (status, list) = self
                .0
                .api
                .call(
                    token,
                    Method::GET,
                    &format!("/projects/{}/repository/{what}", project_path(repo)),
                    &[("per_page", "100"), ("page", page.as_str())],
                    None,
                )
                .await?;
            if status != 200 {
                return Err(upstream(format!("{status} listing {what}")));
            }
            let batch = ref_infos(&list);
            let full = batch.len() == 100;
            out.extend(batch);
            if !full {
                break;
            }
        }
        Ok(out)
    }

    pub(crate) async fn src_branches(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Vec<RefInfo>, OneError> {
        let token = self.source_token(cx)?;
        self.refs(&token, repo, "branches", 1..=PAGES_MAX).await
    }

    pub(crate) async fn src_tags(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        page: u32,
    ) -> Result<Vec<RefInfo>, OneError> {
        let token = self.source_token(cx)?;
        let page = page.max(1);
        self.refs(&token, repo, "tags", page..=page).await
    }

    async fn resolve_with(
        &self,
        token: &str,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        let key = project_path(repo);
        let api = &self.0.api;
        if let Some(branch) = git_ref.strip_prefix("refs/heads/") {
            return api.named_ref(token, &key, "branches", branch).await;
        }
        if let Some(tag) = git_ref.strip_prefix("refs/tags/") {
            return api.named_ref(token, &key, "tags", tag).await;
        }
        if is_commit_id(git_ref) {
            return Ok(api
                .commit_json(token, &key, git_ref)
                .await?
                .as_ref()
                .and_then(|c| text(c, "id")));
        }
        // A bare name is a branch first, then a tag.
        if let Some(sha) = api.named_ref(token, &key, "branches", git_ref).await? {
            return Ok(Some(sha));
        }
        api.named_ref(token, &key, "tags", git_ref).await
    }

    pub(crate) async fn src_resolve(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        let token = self.source_token(cx)?;
        self.resolve_with(&token, repo, git_ref).await
    }

    pub(crate) async fn src_commit(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        sha: &str,
    ) -> Result<Option<CommitInfo>, OneError> {
        if !is_commit_id(sha) {
            return Ok(None);
        }
        let token = self.source_token(cx)?;
        let Some(c) = self
            .0
            .api
            .commit_json(&token, &project_path(repo), sha)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(CommitInfo {
            sha: text(&c, "id").unwrap_or_else(|| sha.to_owned()),
            message: text(&c, "message").unwrap_or_default(),
            author_name: text(&c, "author_name"),
            authored_at: text(&c, "authored_date")
                .and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok()),
            url: text(&c, "web_url"),
        }))
    }

    pub(crate) async fn src_tree(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<TreeEntry>, OneError> {
        let token = self.source_token(cx)?;
        let sha = self
            .resolve_with(&token, repo, git_ref)
            .await?
            .ok_or_else(|| OneError::not_found(format!("the ref `{git_ref}`")))?;
        let limit = limit.min(TREE_LIMIT_MAX);
        let under = path.trim_matches('/');
        let mut out = Vec::new();
        let pages = u32::try_from(limit.div_ceil(100))
            .unwrap_or(u32::MAX)
            .max(1);
        for page in 1..=pages {
            let page = page.to_string();
            let (status, list) = self
                .0
                .api
                .call(
                    &token,
                    Method::GET,
                    &format!("/projects/{}/repository/tree", project_path(repo)),
                    &[
                        ("ref", sha.as_str()),
                        ("path", under),
                        ("recursive", "true"),
                        ("per_page", "100"),
                        ("page", page.as_str()),
                    ],
                    None,
                )
                .await?;
            let entries = match status {
                200 => list.as_array().cloned().unwrap_or_default(),
                404 => break,
                s => return Err(upstream(format!("{s} listing the tree"))),
            };
            let full = entries.len() == 100;
            out.extend(entries.iter().filter_map(|e| {
                let kind = match (
                    e.get("type").and_then(Value::as_str)?,
                    e.get("mode").and_then(Value::as_str),
                ) {
                    ("tree", _) => TreeKind::Dir,
                    ("commit", _) => TreeKind::Submodule,
                    (_, Some("120000")) => TreeKind::Symlink,
                    _ => TreeKind::File,
                };
                Some(TreeEntry {
                    path: text(e, "path")?,
                    kind,
                    // GitLab's tree lists no sizes.
                    size: None,
                })
            }));
            if !full || out.len() >= limit {
                break;
            }
        }
        out.truncate(limit);
        Ok(out)
    }

    pub(crate) async fn src_blob(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        let token = self.source_token(cx)?;
        let Some(sha) = self.resolve_with(&token, repo, git_ref).await? else {
            return Ok(None);
        };
        let file = format!(
            "/projects/{}/repository/files/{}",
            project_path(repo),
            enc(path.trim_matches('/'))
        );
        // The size first (a header), so a large file is refused without being fetched.
        let head = self
            .0
            .api
            .raw(&token, Method::HEAD, &file, &[("ref", sha.as_str())])
            .await?;
        match head.status().as_u16() {
            200 => {}
            400 | 403 | 404 => return Ok(None),
            s => return Err(upstream(format!("{s} reading a file"))),
        }
        let size = head
            .headers()
            .get("x-gitlab-size")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        if size > max_bytes {
            return Err(ever_one_vcs_api::too_large(Some(size), max_bytes));
        }
        let raw = self
            .0
            .api
            .raw(
                &token,
                Method::GET,
                &format!("{file}/raw"),
                &[("ref", sha.as_str())],
            )
            .await?;
        if !raw.status().is_success() {
            return Err(upstream(format!("{} reading a file", raw.status())));
        }
        let bytes = raw
            .bytes()
            .await
            .map_err(|e| upstream(e.without_url().to_string()))?;
        if bytes.len() as u64 > max_bytes {
            return Err(ever_one_vcs_api::too_large(None, max_bytes));
        }
        Ok(Some(bytes.to_vec()))
    }

    pub(crate) async fn src_compare(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        let token = self.source_token(cx)?;
        self.0
            .api
            .compare_at(&token, &project_path(repo), base, head)
            .await
    }

    /// Decision 8: the binding's deploy token when there is one (that project, read-only), else
    /// the connection's own token, said so. A deploy token opens no other project, so a checkout
    /// with submodules clones with the connection's token.
    pub(crate) fn src_clone(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        submodules: &[RepoRef],
        ttl: Duration,
    ) -> Result<CloneCredential, OneError> {
        let token = self.source_token(cx)?;
        let base = cx
            .internal_url
            .as_deref()
            .unwrap_or(&self.0.api.base)
            .trim_end_matches('/');
        let expires = Some(OffsetDateTime::now_utc() + ttl.min(CLONE_TTL_MAX));
        let lease = |auth, narrowed, expires_at| CloneCredential {
            url: format!("{base}/{}/{}.git", repo.owner, repo.repo),
            repository: repo.full_name(),
            read_only: true,
            auth,
            expires_at,
            narrowed,
            submodules: submodules.iter().map(RepoRef::full_name).collect(),
        };
        match (&cx.repo_credential, &cx.credential) {
            (Some(Credential::Basic { user, password }), _) if submodules.is_empty() => {
                Ok(lease(basic(user, password), true, expires))
            }
            (_, Credential::Token { user, .. }) => Ok(lease(
                basic(user.as_deref().unwrap_or("oauth2"), &token),
                false,
                expires,
            )),
            _ => Ok(lease(CloneAuth::None, true, None)),
        }
    }

    pub(crate) async fn src_pull(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<PullRequestInfo>, OneError> {
        let token = self.source_token(cx)?;
        let (status, mr) = self
            .0
            .api
            .call(
                &token,
                Method::GET,
                &format!("/projects/{}/merge_requests/{number}", project_path(repo)),
                &[],
                None,
            )
            .await?;
        match status {
            200 => {}
            403 | 404 => return Ok(None),
            s => return Err(upstream(format!("{s} reading a merge request"))),
        }
        let source = mr.get("source_project_id").and_then(Value::as_i64);
        let target = mr.get("target_project_id").and_then(Value::as_i64);
        let from_fork = source != target;
        let head_repo = if from_fork {
            // The fork's path, when the connection can see it.
            match source {
                Some(id) => self
                    .0
                    .api
                    .project(&token, &id.to_string())
                    .await
                    .ok()
                    .flatten()
                    .map(|(s, _)| format!("{}/{}", s.owner, s.name))
                    .unwrap_or_default(),
                None => String::new(),
            }
        } else {
            repo.full_name()
        };
        Ok(Some(PullRequestInfo {
            number,
            title: text(&mr, "title").unwrap_or_default(),
            state: match mr.get("state").and_then(Value::as_str) {
                Some("merged") => "merged",
                Some("closed") => "closed",
                _ => "open",
            }
            .into(),
            head_sha: text(&mr, "sha").unwrap_or_default(),
            head_ref: text(&mr, "source_branch").unwrap_or_default(),
            head_repo,
            base_ref: text(&mr, "target_branch").unwrap_or_default(),
            from_fork,
            author_login: mr
                .pointer("/author/username")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            draft: ["draft", "work_in_progress"]
                .iter()
                .any(|k| mr.get(*k).and_then(Value::as_bool).unwrap_or(false)),
            labels: mr
                .get("labels")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|l| l.as_str().map(str::to_owned))
                .collect(),
        }))
    }

    pub(crate) async fn src_permission(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        login: &str,
    ) -> Result<RepoPermission, OneError> {
        let token = self.source_token(cx)?;
        if token.is_empty() || login.is_empty() {
            return Ok(RepoPermission::Unknown);
        }
        let (status, users) = self
            .0
            .api
            .call(&token, Method::GET, "/users", &[("username", login)], None)
            .await?;
        if status != 200 {
            return Ok(RepoPermission::Unknown);
        }
        let Some(id) = users
            .as_array()
            .and_then(|u| u.first())
            .and_then(|u| u.get("id"))
            .and_then(Value::as_i64)
        else {
            return Ok(RepoPermission::None);
        };
        let (status, member) = self
            .0
            .api
            .call(
                &token,
                Method::GET,
                &format!("/projects/{}/members/all/{id}", project_path(repo)),
                &[],
                None,
            )
            .await?;
        Ok(match status {
            200 => match member.get("access_level").and_then(Value::as_i64) {
                Some(40..) => RepoPermission::Admin,
                Some(30..) => RepoPermission::Write,
                Some(10..) => RepoPermission::Read,
                _ => RepoPermission::None,
            },
            404 => RepoPermission::None,
            _ => RepoPermission::Unknown,
        })
    }

    /// Installs or updates the project hook that delivers to `/v1/hooks/gitlab/<hook id>`.
    pub(crate) async fn src_install_hook(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        hook: &HookSpec,
    ) -> Result<HookRef, OneError> {
        let token = self.source_token(cx)?;
        if token.is_empty() {
            return Err(refused("adding a webhook"));
        }
        let key = project_path(repo);
        let url = self
            .0
            .public_url
            .join(&format!("/v1/hooks/gitlab/{}", hook.id));
        let has = |event| hook.events.contains(&event);
        let body = json!({
            "url": url,
            "token": hook.secret,
            "push_events": has(HookEvent::Push),
            "tag_push_events": has(HookEvent::Tag),
            "merge_requests_events": has(HookEvent::PullRequest),
            // `/ever …` notes on merge requests (spec H12).
            "note_events": has(HookEvent::PullRequest),
            "enable_ssl_verification": url.starts_with("https://"),
        });
        let (status, list) = self
            .0
            .api
            .call(
                &token,
                Method::GET,
                &format!("/projects/{key}/hooks"),
                &[("per_page", "100")],
                None,
            )
            .await?;
        let existing = match status {
            200 => list
                .as_array()
                .into_iter()
                .flatten()
                .find(|h| h.get("url").and_then(Value::as_str) == Some(url.as_str()))
                .and_then(|h| h.get("id").and_then(Value::as_i64)),
            403 => return Err(refused("adding a webhook")),
            404 => return Err(OneError::not_found(repo.full_name())),
            s => return Err(upstream(format!("{s} listing webhooks"))),
        };
        let (method, path) = match existing {
            Some(id) => (Method::PUT, format!("/projects/{key}/hooks/{id}")),
            None => (Method::POST, format!("/projects/{key}/hooks")),
        };
        let (status, h) = self
            .0
            .api
            .call(&token, method, &path, &[], Some(&body))
            .await?;
        match status {
            200 | 201 => Ok(HookRef {
                external_id: h.get("id").map(ToString::to_string).unwrap_or_default(),
                url,
            }),
            403 => Err(refused("adding a webhook")),
            s => Err(upstream(format!("{s} adding the webhook"))),
        }
    }

    pub(crate) async fn src_remove_hook(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        hook: &HookRef,
    ) -> Result<(), OneError> {
        let token = self.source_token(cx)?;
        let (status, _) = self
            .0
            .api
            .call(
                &token,
                Method::DELETE,
                &format!(
                    "/projects/{}/hooks/{}",
                    project_path(repo),
                    enc(&hook.external_id)
                ),
                &[],
                None,
            )
            .await?;
        match status {
            200..=299 | 404 => Ok(()),
            403 => Err(refused("removing a webhook")),
            s => Err(upstream(format!("{s} removing the webhook"))),
        }
    }

    /// Decision 8: a project deploy token, `read_repository` only, for clones of that project.
    pub(crate) async fn src_provision_token(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        name: &str,
    ) -> Result<Option<RepoCredential>, OneError> {
        let token = self.source_token(cx)?;
        if token.is_empty() {
            return Ok(None);
        }
        let expires = OffsetDateTime::now_utc() + Duration::days(DEPLOY_TOKEN_DAYS);
        let body = json!({
            "name": name,
            "scopes": ["read_repository"],
            "expires_at": expires.format(&Rfc3339).unwrap_or_default(),
        });
        let (status, t) = self
            .0
            .api
            .call(
                &token,
                Method::POST,
                &format!("/projects/{}/deploy_tokens", project_path(repo)),
                &[],
                Some(&body),
            )
            .await?;
        match status {
            201 => {
                let (Some(user), Some(password)) = (text(&t, "username"), text(&t, "token")) else {
                    return Err(upstream("a deploy token without a user or a token"));
                };
                Ok(Some(RepoCredential {
                    credential: Credential::Basic { user, password },
                    external_id: t.get("id").map(ToString::to_string),
                    expires_at: text(&t, "expires_at")
                        .and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok())
                        .or(Some(expires)),
                }))
            }
            403 => Err(refused("creating a deploy token")),
            404 => Err(OneError::not_found(repo.full_name())),
            s => Err(upstream(format!("{s} creating a deploy token"))),
        }
    }

    pub(crate) async fn src_revoke_token(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        external_id: &str,
    ) -> Result<(), OneError> {
        let token = self.source_token(cx)?;
        let (status, _) = self
            .0
            .api
            .call(
                &token,
                Method::DELETE,
                &format!(
                    "/projects/{}/deploy_tokens/{}",
                    project_path(repo),
                    enc(external_id)
                ),
                &[],
                None,
            )
            .await?;
        match status {
            200..=299 | 404 => Ok(()),
            403 => Err(refused("revoking a deploy token")),
            s => Err(upstream(format!("{s} revoking a deploy token"))),
        }
    }
}
