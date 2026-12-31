//! GitHub as a **workspace connection** (spec 029 / H08 decisions 6, 7, 16 and 17).
//!
//! The `sources` plugin owns the connection and passes its credential per call:
//! - an **installation** reads with a short-lived installation token narrowed to
//!   `contents: read` + `metadata: read` (and `pull_requests: read` for pull requests), cached
//!   per installation; **clones** get a token minted for that one clone, narrowed to the one
//!   repository (plus the submodules of the same installation the checkout names) with
//!   `contents: read`, valid one hour at most, whatever else the App was granted;
//! - a **token** (a personal or fine-grained access token) reads and clones as itself: GitHub
//!   cannot narrow it, so the lease says so (`narrowed: false`);
//! - **none** reads public repositories anonymously.
//!
//! Nothing here stores a credential: providers are stateless for connections (decision 3).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_core::OneError;
use ever_one_vcs_api::source::{CLONE_TTL_MAX, TREE_LIMIT_MAX};
use ever_one_vcs_api::{
    ChangedFiles, CloneAuth, CloneCredential, CommitInfo, Credential, PullRequestInfo, RefInfo,
    RepoPermission, RepoRef, SourceCx, SourceRepo, TreeEntry, TreeKind,
};
use reqwest::Method;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

mod public;
pub(crate) use public::Public;

use crate::GitHub;
use crate::api::{Api, path_segment, upstream};

/// How many pages of 100 a listing walks at most.
const PAGES_MAX: u32 = 10;

pub(crate) fn repo_path(repo: &RepoRef) -> String {
    format!(
        "/repos/{}/{}",
        path_segment(&repo.owner),
        path_segment(&repo.repo)
    )
}

pub(crate) fn text(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn source_repo(v: &Value) -> Option<SourceRepo> {
    Some(SourceRepo {
        owner: text(v, "/owner/login")?,
        name: text(v, "/name")?,
        external_id: v.get("id").map(ToString::to_string),
        default_branch: text(v, "/default_branch").unwrap_or_else(|| "main".into()),
        private: v.get("private").and_then(Value::as_bool).unwrap_or(true),
        html_url: text(v, "/html_url"),
    })
}

fn ref_infos(v: Option<&Value>) -> Vec<RefInfo> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| {
            Some(RefInfo {
                name: text(r, "/name")?,
                sha: text(r, "/commit/sha")?,
            })
        })
        .collect()
}

fn is_commit_id(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `Authorization: Basic …` for Git over HTTPS.
fn basic(user: &str, secret: &str) -> CloneAuth {
    CloneAuth::Header {
        name: "Authorization".into(),
        value: format!("Basic {}", STANDARD.encode(format!("{user}:{secret}"))),
    }
}

impl Api {
    /// One page of the repositories a token reads: an installation's, or a person's.
    async fn source_repo_page(
        &self,
        token: &str,
        installation: bool,
        page: u32,
    ) -> Result<Vec<SourceRepo>, OneError> {
        let path = if installation {
            format!("/installation/repositories?per_page=100&page={page}")
        } else {
            format!("/user/repos?sort=pushed&per_page=100&page={page}")
        };
        let v = self.json(self.request(Method::GET, &path, token)).await?;
        let items = match &v {
            Some(Value::Array(items)) => items.as_slice(),
            Some(other) => other
                .get("repositories")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice),
            None => &[],
        };
        Ok(items.iter().filter_map(source_repo).collect())
    }

    pub(crate) async fn source_repo(
        &self,
        token: &str,
        repo: &RepoRef,
    ) -> Result<Option<SourceRepo>, OneError> {
        Ok(self
            .json(self.request(Method::GET, &repo_path(repo), token))
            .await?
            .as_ref()
            .and_then(source_repo))
    }

    /// One page of `branches` or `tags` with their commits.
    async fn refs_page(
        &self,
        token: &str,
        repo: &RepoRef,
        what: &str,
        page: u32,
    ) -> Result<Vec<RefInfo>, OneError> {
        let path = format!("{}/{what}?per_page=100&page={page}", repo_path(repo));
        Ok(ref_infos(
            self.json(self.request(Method::GET, &path, token))
                .await?
                .as_ref(),
        ))
    }

    /// A commit by any spelling GitHub takes (`heads/main`, `tags/v1`, a commit id); `None` when
    /// the repository has no such commit.
    async fn commit_json(
        &self,
        token: &str,
        repo: &RepoRef,
        spelled: &str,
    ) -> Result<Option<Value>, OneError> {
        let path = format!("{}/commits/{}", repo_path(repo), path_segment(spelled));
        self.json_or_absent(self.request(Method::GET, &path, token))
            .await
    }

    async fn tree_json(
        &self,
        token: &str,
        repo: &RepoRef,
        sha: &str,
    ) -> Result<Option<Value>, OneError> {
        let path = format!(
            "{}/git/trees/{}?recursive=1",
            repo_path(repo),
            path_segment(sha)
        );
        self.json_or_absent(self.request(Method::GET, &path, token))
            .await
    }

    /// A file's bytes at a commit; `None` when absent (or a directory).
    async fn blob(
        &self,
        token: &str,
        repo: &RepoRef,
        sha: &str,
        file: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        let path = format!(
            "{}/contents/{}?ref={}",
            repo_path(repo),
            path_segment(file),
            path_segment(sha)
        );
        let Some(v) = self.json(self.request(Method::GET, &path, token)).await? else {
            return Ok(None);
        };
        if v.get("type").and_then(Value::as_str) != Some("file") {
            return Ok(None);
        }
        let size = v.get("size").and_then(Value::as_u64).unwrap_or(0);
        if size > max_bytes {
            return Err(ever_one_vcs_api::too_large(Some(size), max_bytes));
        }
        let content: String = v
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if v.get("encoding").and_then(Value::as_str) == Some("base64")
            && (size == 0 || !content.is_empty())
        {
            return STANDARD.decode(content).map(Some).map_err(upstream);
        }
        // Past 1 MB the contents API leaves `content` empty: the raw media type has the bytes.
        let response = self
            .request(Method::GET, &path, token)
            .header("accept", "application/vnd.github.raw+json")
            .send()
            .await
            .map_err(upstream)?;
        if !response.status().is_success() {
            return Err(crate::api::fail(response).await);
        }
        let bytes = response.bytes().await.map_err(upstream)?;
        if bytes.len() as u64 > max_bytes {
            return Err(ever_one_vcs_api::too_large(None, max_bytes));
        }
        Ok(Some(bytes.to_vec()))
    }

    async fn pull_json(
        &self,
        token: &str,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<Value>, OneError> {
        let path = format!("{}/pulls/{number}", repo_path(repo));
        self.json(self.request(Method::GET, &path, token)).await
    }

    /// What `login` may do in `repo`, as GitHub's collaborator permission says.
    async fn permission_of(
        &self,
        token: &str,
        repo: &RepoRef,
        login: &str,
    ) -> Result<RepoPermission, OneError> {
        let path = format!(
            "{}/collaborators/{}/permission",
            repo_path(repo),
            path_segment(login)
        );
        let Some(v) = self.json(self.request(Method::GET, &path, token)).await? else {
            return Ok(RepoPermission::None);
        };
        Ok(
            match v.get("permission").and_then(Value::as_str).unwrap_or("") {
                "admin" => RepoPermission::Admin,
                "write" | "maintain" => RepoPermission::Write,
                "read" | "triage" => RepoPermission::Read,
                "none" => RepoPermission::None,
                _ => RepoPermission::Unknown,
            },
        )
    }

    /// Mints an installation token narrowed to `permissions` and, when given, to `repositories`
    /// (names within the installation's account). With its expiry as GitHub states it.
    pub(crate) async fn narrowed_token(
        &self,
        jwt: &str,
        installation: &str,
        repositories: Option<&[String]>,
        permissions: Value,
    ) -> Result<(String, Option<OffsetDateTime>), OneError> {
        let path = format!(
            "/app/installations/{}/access_tokens",
            path_segment(installation)
        );
        let mut body = json!({ "permissions": permissions });
        if let Some(names) = repositories {
            body["repositories"] = json!(names);
        }
        let v = self
            .json(self.request(Method::POST, &path, jwt).json(&body))
            .await?
            .ok_or_else(|| OneError::forbidden("the GitHub App installation is gone"))?;
        let token =
            text(&v, "/token").ok_or_else(|| upstream("no installation token in the response"))?;
        let expires =
            text(&v, "/expires_at").and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok());
        Ok((token, expires))
    }
}

/// How a call authenticates, and where it goes.
struct Reader {
    token: String,
    installation: bool,
    /// The platform App's API, or the connection's own App's (decision 7).
    api: Api,
}

impl Reader {
    async fn branches(&self, repo: &RepoRef) -> Result<Vec<RefInfo>, OneError> {
        let mut out = Vec::new();
        for page in 1..=PAGES_MAX {
            let batch = self
                .api
                .refs_page(&self.token, repo, "branches", page)
                .await?;
            let full = batch.len() == 100;
            out.extend(batch);
            if !full {
                break;
            }
        }
        Ok(out)
    }

    async fn tree(
        &self,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<TreeEntry>, OneError> {
        let sha = self
            .resolve(repo, git_ref)
            .await?
            .ok_or_else(|| OneError::not_found(format!("the ref `{git_ref}`")))?;
        let Some(tree) = self.api.tree_json(&self.token, repo, &sha).await? else {
            return Ok(Vec::new());
        };
        // The host can truncate its own recursive listing before our limit.
        // Missing paths in that listing cannot establish that an App document is absent.
        if tree["truncated"] == true {
            return Err(OneError::invalid(
                "GitHub returned an incomplete tree. Select a smaller repository before detection.",
            ));
        }
        let under = path.trim_matches('/');
        let prefix = format!("{under}/");
        let limit = limit.min(TREE_LIMIT_MAX);
        Ok(tree
            .get("tree")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|e| {
                let path = text(e, "/path")?;
                if !under.is_empty() && !path.starts_with(&prefix) {
                    return None;
                }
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
                    path,
                    kind,
                    size: e.get("size").and_then(Value::as_u64),
                })
            })
            .take(limit)
            .collect())
    }

    async fn blob(
        &self,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        let Some(sha) = self.resolve(repo, git_ref).await? else {
            return Ok(None);
        };
        self.api
            .blob(&self.token, repo, &sha, path.trim_matches('/'), max_bytes)
            .await
    }

    async fn resolve(&self, repo: &RepoRef, git_ref: &str) -> Result<Option<String>, OneError> {
        let token = self.token.as_str();
        let sha_of = |v: Option<Value>| v.as_ref().and_then(|v| text(v, "/sha"));
        let spelled = if let Some(branch) = git_ref.strip_prefix("refs/heads/") {
            format!("heads/{branch}")
        } else if let Some(tag) = git_ref.strip_prefix("refs/tags/") {
            format!("tags/{tag}")
        } else if is_commit_id(git_ref) {
            git_ref.to_owned()
        } else {
            // A bare name is a branch first, then a tag.
            let branch = self
                .api
                .commit_json(token, repo, &format!("heads/{git_ref}"))
                .await?;
            if branch.is_some() {
                return Ok(sha_of(branch));
            }
            format!("tags/{git_ref}")
        };
        Ok(sha_of(self.api.commit_json(token, repo, &spelled).await?))
    }
}

impl GitHub {
    /// A connection on another GitHub instance than this plugin's is refused: per-workspace Apps
    /// with their own addresses are not supported.
    pub(crate) fn same_instance(&self, cx: &SourceCx) -> Result<(), OneError> {
        // A workspace App's connection lives on that App's instance.
        if cx.app.is_some() {
            return Ok(());
        }
        match cx.base_url.as_deref().map(|u| u.trim_end_matches('/')) {
            Some(url) if !url.eq_ignore_ascii_case(&self.0.web_base) => {
                Err(OneError::invalid(format!(
                    "this connection names another GitHub instance ({url}); this installation serves {}",
                    self.0.web_base
                )))
            }
            _ => Ok(()),
        }
    }

    /// The App a connection's installation belongs to signs its JWT: the workspace's own App
    /// (decision 7), or the platform's.
    pub(crate) fn jwt_for(&self, cx: &SourceCx) -> Result<String, OneError> {
        let Some(app) = &cx.app else {
            return self.jwt();
        };
        let now = OffsetDateTime::now_utc().unix_timestamp();
        ever_one_crypto::rs256_jwt(
            &app.private_key,
            &json!({ "iat": now - 60, "exp": now + 540, "iss": app.app_id }),
        )
        .map_err(|e| OneError::Forbidden(format!("the App's private key is unusable: {e}")))
    }

    /// The API a connection's installation is read through: its own App's (a GitHub Enterprise
    /// Server's, under the public address rules), or the platform's.
    pub(crate) fn api_for(&self, cx: &SourceCx) -> Api {
        match &cx.app {
            Some(app) => Api {
                http: self.0.public_http.clone(),
                base: app.api_base.trim_end_matches('/').to_owned(),
            },
            None => self.0.api.clone(),
        }
    }

    /// The web address a connection's repositories are cloned from.
    fn web_for<'a>(&'a self, cx: &'a SourceCx) -> &'a str {
        cx.app.as_ref().map_or(self.0.web_base.as_str(), |a| {
            a.web_base.trim_end_matches('/')
        })
    }

    fn jwt(&self) -> Result<String, OneError> {
        self.app_jwt()?.ok_or_else(|| {
            OneError::NotConfigured(
                "the GitHub App (app id and private key) is not configured here".into(),
            )
        })
    }

    /// A read token for an installation: `contents` and `metadata`, read-only, and
    /// `pull_requests: read` when `pulls`. Cached per installation for 50 minutes.
    async fn installation_read_token(
        &self,
        cx: &SourceCx,
        installation: &str,
        pulls: bool,
    ) -> Result<String, OneError> {
        let app = cx.app.as_ref().map_or("", |a| a.id.as_str());
        let key = if pulls {
            format!("{app}/{installation}#pulls")
        } else {
            format!("{app}/{installation}")
        };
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
        let permissions = if pulls {
            json!({ "contents": "read", "metadata": "read", "pull_requests": "read" })
        } else {
            json!({ "contents": "read", "metadata": "read" })
        };
        let (token, _) = self
            .api_for(cx)
            .narrowed_token(&jwt, installation, None, permissions)
            .await?;
        self.0
            .install_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, (token.clone(), now + Duration::minutes(50)));
        Ok(token)
    }

    async fn reader(&self, cx: &SourceCx, pulls: bool) -> Result<Reader, OneError> {
        self.same_instance(cx)?;
        match &cx.credential {
            Credential::Installation { id } => Ok(Reader {
                token: self.installation_read_token(cx, id, pulls).await?,
                installation: true,
                api: self.api_for(cx),
            }),
            Credential::Token { value, .. } => Ok(Reader {
                token: value.clone(),
                installation: false,
                api: self.0.api.clone(),
            }),
            Credential::None => Ok(Reader {
                token: String::new(),
                installation: false,
                api: self.0.api.clone(),
            }),
            other => Err(OneError::invalid(format!(
                "a GitHub connection is an installation, a token or none, not `{}`",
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
        if cx.credential == Credential::None {
            // A public connection has no list: repositories are named by URL.
            return Ok(Vec::new());
        }
        let r = self.reader(cx, false).await?;
        let Some(query) = query.map(str::to_lowercase) else {
            return r
                .api
                .source_repo_page(&r.token, r.installation, page.max(1))
                .await;
        };
        // GitHub's listings do not search: walk them and keep the matches.
        let mut out = Vec::new();
        for p in 1..=PAGES_MAX {
            let batch = r.api.source_repo_page(&r.token, r.installation, p).await?;
            let full = batch.len() == 100;
            out.extend(
                batch
                    .into_iter()
                    .filter(|repo| repo.name.to_lowercase().contains(&query)),
            );
            if !full || out.len() >= 100 {
                break;
            }
        }
        let skip = (page.max(1) as usize - 1) * 100;
        Ok(out.into_iter().skip(skip).take(100).collect())
    }

    pub(crate) async fn src_repo_info(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<SourceRepo>, OneError> {
        let r = self.reader(cx, false).await?;
        r.api.source_repo(&r.token, repo).await
    }

    pub(crate) async fn src_branches(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Vec<RefInfo>, OneError> {
        self.reader(cx, false).await?.branches(repo).await
    }

    pub(crate) async fn src_tags(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        page: u32,
    ) -> Result<Vec<RefInfo>, OneError> {
        let r = self.reader(cx, false).await?;
        r.api.refs_page(&r.token, repo, "tags", page.max(1)).await
    }

    pub(crate) async fn src_resolve(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        let r = self.reader(cx, false).await?;
        r.resolve(repo, git_ref).await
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
        let r = self.reader(cx, false).await?;
        let Some(v) = r.api.commit_json(&r.token, repo, sha).await? else {
            return Ok(None);
        };
        Ok(Some(CommitInfo {
            sha: text(&v, "/sha").unwrap_or_else(|| sha.to_owned()),
            message: text(&v, "/commit/message").unwrap_or_default(),
            author_name: text(&v, "/commit/author/name"),
            authored_at: text(&v, "/commit/author/date")
                .and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok()),
            url: text(&v, "/html_url"),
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
        self.reader(cx, false)
            .await?
            .tree(repo, git_ref, path, limit)
            .await
    }

    pub(crate) async fn src_blob(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        self.reader(cx, false)
            .await?
            .blob(repo, git_ref, path, max_bytes)
            .await
    }

    pub(crate) async fn src_compare(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        let r = self.reader(cx, false).await?;
        r.api.compare(&r.token, repo, base, head).await
    }

    /// Decisions 7, 16 and 17: an installation's clone token is minted for this clone, for the
    /// one repository (and the submodules named, all of the same account) with `contents: read`.
    pub(crate) async fn src_clone(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        submodules: &[RepoRef],
        ttl: Duration,
    ) -> Result<CloneCredential, OneError> {
        self.same_instance(cx)?;
        let ttl = ttl.min(CLONE_TTL_MAX);
        let now = OffsetDateTime::now_utc();
        let url = format!("{}/{}/{}.git", self.web_for(cx), repo.owner, repo.repo);
        let listed: Vec<String> = submodules.iter().map(RepoRef::full_name).collect();
        match &cx.credential {
            Credential::Installation { id } => {
                // An installation is one account's: a submodule of another owner is outside it.
                if let Some(outside) = submodules
                    .iter()
                    .find(|s| !s.owner.eq_ignore_ascii_case(&repo.owner))
                {
                    return Err(OneError::invalid(format!(
                        "submodule-outside-connection: `{}` is not in this installation ({}); give it its own connection",
                        outside.full_name(),
                        repo.owner
                    )));
                }
                let mut names = vec![repo.repo.clone()];
                names.extend(submodules.iter().map(|s| s.repo.clone()));
                let jwt = self.jwt_for(cx)?;
                let minted = self
                    .api_for(cx)
                    .narrowed_token(&jwt, id, Some(&names), json!({ "contents": "read" }))
                    .await;
                let (token, expires) = match minted {
                    Ok(minted) => minted,
                    // GitHub answers 422 when a named repository is not the installation's.
                    Err(OneError::Conflict(_)) if !submodules.is_empty() => {
                        return Err(OneError::invalid(format!(
                            "submodule-outside-connection: the installation cannot open every submodule ({})",
                            listed.join(", ")
                        )));
                    }
                    Err(OneError::Conflict(why)) => {
                        return Err(OneError::forbidden(format!(
                            "the installation cannot read {}: {why}",
                            repo.full_name()
                        )));
                    }
                    Err(e) => return Err(e),
                };
                Ok(CloneCredential {
                    url,
                    repository: repo.full_name(),
                    read_only: true,
                    auth: basic("x-access-token", &token),
                    // GitHub's installation tokens last one hour; a shorter lease ends sooner.
                    expires_at: Some(
                        expires
                            .unwrap_or(now + CLONE_TTL_MAX)
                            .min(now + ttl.max(Duration::minutes(1))),
                    ),
                    narrowed: true,
                    submodules: listed,
                })
            }
            Credential::Token { value, user, .. } => Ok(CloneCredential {
                url,
                repository: repo.full_name(),
                read_only: true,
                auth: basic(user.as_deref().unwrap_or("x-access-token"), value),
                expires_at: Some(now + ttl),
                narrowed: false,
                submodules: listed,
            }),
            Credential::None => Ok(CloneCredential {
                url,
                repository: repo.full_name(),
                read_only: true,
                auth: CloneAuth::None,
                expires_at: None,
                narrowed: true,
                submodules: listed,
            }),
            other => Err(OneError::invalid(format!(
                "a GitHub connection is an installation, a token or none, not `{}`",
                other.kind()
            ))),
        }
    }

    pub(crate) async fn src_pull(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<PullRequestInfo>, OneError> {
        let r = self.reader(cx, true).await?;
        let Some(pr) = r.api.pull_json(&r.token, repo, number).await? else {
            return Ok(None);
        };
        let merged = pr.get("merged").and_then(Value::as_bool).unwrap_or(false);
        let head_repo = text(&pr, "/head/repo/full_name").unwrap_or_default();
        let from_fork = match (pr.pointer("/head/repo/id"), pr.pointer("/base/repo/id")) {
            (Some(h), Some(b)) => h != b,
            // A deleted fork has no head repository: it was a fork.
            _ => true,
        };
        Ok(Some(PullRequestInfo {
            number,
            title: text(&pr, "/title").unwrap_or_default(),
            state: if merged {
                "merged".into()
            } else {
                text(&pr, "/state").unwrap_or_else(|| "open".into())
            },
            head_sha: text(&pr, "/head/sha").unwrap_or_default(),
            head_ref: text(&pr, "/head/ref").unwrap_or_default(),
            head_repo,
            base_ref: text(&pr, "/base/ref").unwrap_or_default(),
            from_fork,
            author_login: text(&pr, "/user/login").unwrap_or_default(),
            draft: pr.get("draft").and_then(Value::as_bool).unwrap_or(false),
            labels: pr
                .get("labels")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|l| text(l, "/name"))
                .collect(),
        }))
    }

    pub(crate) async fn src_permission(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        login: &str,
    ) -> Result<RepoPermission, OneError> {
        if cx.credential == Credential::None || login.is_empty() {
            return Ok(RepoPermission::Unknown);
        }
        let r = self.reader(cx, false).await?;
        r.api.permission_of(&r.token, repo, login).await
    }
}
