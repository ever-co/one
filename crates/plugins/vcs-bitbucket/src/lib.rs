//! `vcs-bitbucket` — Bitbucket Cloud as a source (spec 029 / H08 decision 9).
//!
//! A connection holds a workspace, project or repository **access token** (sent as a bearer
//! token), a user and an app password (`basic`), or nothing (public repositories). Everything is
//! read with it through the REST API 2.0; clones use it too over HTTPS (Bitbucket cannot narrow
//! it, so the lease says so). Webhooks are created by API with a secret `sources` generated:
//! deliveries come back to `/v1/hooks/bitbucket/<hook>`, are verified by HMAC-SHA256
//! (`X-Hub-Signature`) through the `SourceHooks` slot, and are de-duplicated on the request's id
//! (`X-Request-UUID`) and the change's place in it (`p_vcs_bitbucket.deliveries`): one push
//! delivery carries several ref changes, and each becomes an event of its own.
//!
//! What Bitbucket does not say, and how the provider answers:
//! - A push lists no files: every push says its list is cut short, so routing compares.
//! - A pull request's payload names its head by a short hash; `pull_request` resolves the full
//!   one through the API.
//! - An author's permission has no simple call: it is `unknown`.
//!
//! Bitbucket Cloud has one address (`https://api.bitbucket.org/2.0`, operator-set for tests): a
//! connection naming another is refused. Bitbucket Data Center is not this provider's (spec §8).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

mod events;
#[cfg(any(test, feature = "standin"))]
#[allow(
    clippy::result_large_err,
    reason = "a stand-in's refusals are whole responses; it is test support"
)]
pub mod standin;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_core::{AccountId, OneError, PendingEvent};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{HttpSurface, PublicUrl};
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration,
};
use ever_one_vcs_api::source::{CLONE_TTL_MAX, TREE_LIMIT_MAX};
use ever_one_vcs_api::{
    ChangedFiles, CloneAuth, CloneCredential, CommitInfo, CommitState, CommitStatus, Credential,
    HookEvent, HookRef, HookSpec, HostKey, KeyRef, LinkProof, PULL_REQUEST_EVENT, PUSH_EVENT,
    PullRequestInfo, RefInfo, RepoPermission, RepoRef, SourceCx, SourceHooks, SourceRepo,
    TAG_EVENT, TreeEntry, TreeKind, VcsProvider, VcsProviders, with_marker,
};
use reqwest::Method;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("vcs-bitbucket"),
    name: "Bitbucket",
    version: "0.1.0",
    description: "Bitbucket Cloud as a source: access tokens, webhooks with a secret, pull requests.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::HttpOutbound,
    ],
    permissions: &[],
    outbound_hosts: &["api.bitbucket.org", "bitbucket.org"],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_113_120_000,
    name: "deliveries",
    sql: include_str!("../migrations/20261113120000_deliveries.sql"),
}];

/// The API's address.
pub const API_URL: &str = "https://api.bitbucket.org/2.0";
/// Where repositories are cloned from.
pub const WEB_URL: &str = "https://bitbucket.org";

const TIMEOUT: Duration = Duration::from_secs(20);
/// How many pages a listing walks at most.
const PAGES_MAX: u32 = 10;
/// The user a repository, project or workspace access token clones as.
const TOKEN_USER: &str = "x-token-auth";
/// The events a hook subscribes to.
const PR_EVENTS: [&str; 5] = [
    "pullrequest:created",
    "pullrequest:updated",
    "pullrequest:fulfilled",
    "pullrequest:rejected",
    // `/ever …` comments (spec H12).
    "pullrequest:comment_created",
];

struct Inner {
    http: reqwest::Client,
    api: String,
    web: String,
    public_url: PublicUrl,
}

/// The provider.
#[derive(Clone)]
pub struct Bitbucket(Arc<Inner>);

fn upstream(why: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "bitbucket".into(),
        message: why.to_string(),
    }
}

fn text(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// A path segment, percent-encoded; `keep_slash` keeps a path's slashes (a file path), else a
/// slash is encoded too (a branch name in one segment).
fn seg(s: &str, keep_slash: bool) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b'/' if keep_slash => "/".to_owned(),
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The SSH host keys bitbucket.org publishes (decision 12; the fingerprints `vcs-git` pins, read
/// from the server on 2026-11-14 and matched against them).
const BITBUCKET_HOST_KEYS: &[&str] = &[
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIazEu89wgQZ4bqs3d63QSMzYVa0MuJ2e2gKTKqu+UUO",
    "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBPIQmuzMBuKdWeF4+a2sjSSpBK0iqitSQ+5BM9KhpexuGt20JpTVM7u5BDZngncgrqDMbWdxMWWOGtZ9UgbqgZE=",
];

fn repo_path(repo: &RepoRef) -> String {
    format!(
        "/repositories/{}/{}",
        seg(&repo.owner, false),
        seg(&repo.repo, false)
    )
}

/// The longest build-status key Bitbucket accepts.
const KEY_MAX: usize = 40;

/// A build-status key for `context`: the context itself when it fits, else its first 31
/// characters, `-` and 8 hex characters of a stable hash of the whole context.
fn status_key(context: &str) -> String {
    if context.chars().count() <= KEY_MAX {
        return context.to_owned();
    }
    // FNV-1a, folded to 32 bits: stable across runs and releases.
    let hash = context.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    let head: String = context.chars().take(31).collect();
    format!("{head}-{:08x}", (hash ^ (hash >> 32)) & 0xffff_ffff)
}

/// Bitbucket's build state for the contract's.
fn build_state(state: CommitState) -> &'static str {
    match state {
        CommitState::Pending => "INPROGRESS",
        CommitState::Success => "SUCCESSFUL",
        CommitState::Failure => "FAILED",
        CommitState::Error => "STOPPED",
    }
}

fn is_commit_id(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A repository as the API answers it → the contract's (the stable id is its UUID).
fn source_repo(v: &Value) -> Option<SourceRepo> {
    let full = text(v, "/full_name")?;
    let (owner, name) = full.split_once('/')?;
    Some(SourceRepo {
        owner: owner.to_owned(),
        name: name.to_owned(),
        external_id: text(v, "/uuid"),
        default_branch: text(v, "/mainbranch/name").unwrap_or_else(|| "main".into()),
        private: v.get("is_private").and_then(Value::as_bool).unwrap_or(true),
        html_url: text(v, "/links/html/href"),
    })
}

/// The values of one page of a listing.
fn values(page: &Value) -> impl Iterator<Item = &Value> {
    page.get("values")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

impl Bitbucket {
    /// A provider calling the API at `api` and cloning from `web`.
    ///
    /// # Errors
    /// When the HTTP client cannot be set up.
    pub fn new(api: &str, web: &str, public_url: PublicUrl) -> Result<Self, String> {
        let api = api.trim_end_matches('/').to_owned();
        let web = web.trim_end_matches('/').to_owned();
        // R14: only the hosts the manifest declares, and the addresses the operator set.
        let http = ever_one_outbound::builder(&MANIFEST, [api.as_str(), web.as_str()])
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self(Arc::new(Inner {
            http,
            api,
            web,
            public_url,
        })))
    }

    /// Bitbucket Cloud has one address: a connection naming another is refused.
    fn check_cx(&self, cx: &SourceCx) -> Result<(), OneError> {
        match cx.base_url.as_deref().map(|b| b.trim_end_matches('/')) {
            None => Ok(()),
            Some(b) if b == self.0.api || b == self.0.web => Ok(()),
            Some(other) => Err(OneError::invalid(format!(
                "a Bitbucket Cloud connection names no other address than {} (got {other})",
                self.0.web
            ))),
        }
    }

    /// The `Authorization` header of the connection's credential, `None` for public reads.
    fn authorization(cx: &SourceCx) -> Result<Option<String>, OneError> {
        match &cx.credential {
            Credential::Token { value, .. } => Ok(Some(format!("Bearer {value}"))),
            Credential::Basic { user, password } => Ok(Some(format!(
                "Basic {}",
                STANDARD.encode(format!("{user}:{password}"))
            ))),
            Credential::None => Ok(None),
            other => Err(OneError::invalid(format!(
                "a Bitbucket connection is a token, a user and app password, or none, not `{}`",
                other.kind()
            ))),
        }
    }

    /// One API call to `url` (absolute, within the API) or `path` (under it): the status and
    /// the body.
    async fn raw(
        &self,
        cx: &SourceCx,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<(u16, Vec<u8>), OneError> {
        self.check_cx(cx)?;
        let url = if path.starts_with(&self.0.api) {
            path.to_owned()
        } else {
            format!("{}{path}", self.0.api)
        };
        let mut request = self.0.http.request(method, url).query(query);
        if let Some(auth) = Self::authorization(cx)? {
            request = request.header("authorization", auth);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        if status == 401 {
            return Err(OneError::forbidden(
                "Bitbucket refused the connection's credential",
            ));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| upstream(e.without_url().to_string()))?;
        Ok((status, bytes.to_vec()))
    }

    async fn call(
        &self,
        cx: &SourceCx,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<(u16, Value), OneError> {
        let (status, bytes) = self.raw(cx, method, path, query, body).await?;
        Ok((
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        ))
    }

    /// Where a repository is cloned over SSH (its `ssh` clone link) and the `known_hosts` lines
    /// of bitbucket.org's published keys; `None` when the link is not on bitbucket.org.
    async fn ssh_target(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<(String, String)>, OneError> {
        let Some(info) = self.get(cx, &repo_path(repo), &[]).await? else {
            return Ok(None);
        };
        let url = info
            .pointer("/links/clone")
            .and_then(Value::as_array)
            .and_then(|links| links.iter().find(|l| l["name"] == "ssh"))
            .and_then(|l| l["href"].as_str())
            .map(str::to_owned);
        let Some(url) = url else {
            return Ok(None);
        };
        let host = url
            .strip_prefix("ssh://")
            .unwrap_or(&url)
            .split_once('@')
            .and_then(|(_, rest)| rest.split([':', '/']).next())
            .unwrap_or_default();
        if !host.eq_ignore_ascii_case("bitbucket.org") {
            return Ok(None);
        }
        let known = BITBUCKET_HOST_KEYS
            .iter()
            .map(|k| format!("bitbucket.org {k}"))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(Some((url, known)))
    }

    /// A `GET` that answers a value, `None` when absent or invisible.
    async fn get(
        &self,
        cx: &SourceCx,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Option<Value>, OneError> {
        let (status, value) = self.call(cx, Method::GET, path, query, None).await?;
        match status {
            200 => Ok(Some(value)),
            403 | 404 => Ok(None),
            s => Err(upstream(format!("{s} on {path}"))),
        }
    }

    /// A paginated listing, following `next` only within the API's own address, at most
    /// `PAGES_MAX` pages and `limit` values.
    async fn walk(
        &self,
        cx: &SourceCx,
        path: &str,
        query: &[(&str, &str)],
        limit: usize,
    ) -> Result<Option<Vec<Value>>, OneError> {
        let Some(mut page) = self.get(cx, path, query).await? else {
            return Ok(None);
        };
        let mut out: Vec<Value> = values(&page).cloned().collect();
        for _ in 1..PAGES_MAX {
            if out.len() >= limit {
                break;
            }
            let Some(next) = text(&page, "/next").filter(|n| n.starts_with(&self.0.api)) else {
                break;
            };
            let Some(more) = self.get(cx, &next, &[]).await? else {
                break;
            };
            out.extend(values(&more).cloned());
            page = more;
        }
        out.truncate(limit);
        Ok(Some(out))
    }

    async fn resolve(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        let base = repo_path(repo);
        let of = |v: Option<Value>| v.as_ref().and_then(|v| text(v, "/target/hash"));
        let branch = |name: &str| format!("{base}/refs/branches/{}", seg(name, false));
        let tag = |name: &str| format!("{base}/refs/tags/{}", seg(name, false));
        if let Some(name) = git_ref.strip_prefix("refs/heads/") {
            return Ok(of(self.get(cx, &branch(name), &[]).await?));
        }
        if let Some(name) = git_ref.strip_prefix("refs/tags/") {
            return Ok(of(self.get(cx, &tag(name), &[]).await?));
        }
        if is_commit_id(git_ref)
            || (git_ref.len() >= 7 && git_ref.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            let found = self
                .get(cx, &format!("{base}/commit/{}", seg(git_ref, false)), &[])
                .await?
                .as_ref()
                .and_then(|c| text(c, "/hash"));
            if found.is_some() || is_commit_id(git_ref) {
                return Ok(found);
            }
        }
        // A bare name is a branch first, then a tag.
        if let Some(sha) = of(self.get(cx, &branch(git_ref), &[]).await?) {
            return Ok(Some(sha));
        }
        Ok(of(self.get(cx, &tag(git_ref), &[]).await?))
    }

    fn hook_url(&self, id: &str) -> String {
        self.0.public_url.join(&format!("/v1/hooks/bitbucket/{id}"))
    }

    /// The repositories the credential sees: as a member, or, for a workspace access token (no
    /// user behind it), the workspaces it reaches.
    async fn repositories(
        &self,
        cx: &SourceCx,
        query: Option<&str>,
        page: u32,
        pagelen: &str,
    ) -> Result<Vec<Value>, OneError> {
        let page = page.max(1).to_string();
        let filter = query.map(|q| format!("name ~ \"{}\"", q.replace(['"', '\\'], "")));
        let mut params = vec![
            ("pagelen", pagelen),
            ("page", page.as_str()),
            ("sort", "-updated_on"),
        ];
        if let Some(f) = &filter {
            params.push(("q", f.as_str()));
        }
        let mut member = params.clone();
        member.push(("role", "member"));
        let found: Vec<Value> = self
            .get(cx, "/repositories", &member)
            .await?
            .as_ref()
            .map(|v| values(v).cloned().collect())
            .unwrap_or_default();
        if !found.is_empty() {
            return Ok(found);
        }
        let mut out = Vec::new();
        let workspaces = self
            .walk(cx, "/workspaces", &[("pagelen", "50")], 50)
            .await?
            .unwrap_or_default();
        for ws in workspaces {
            let Some(slug) = text(&ws, "/slug") else {
                continue;
            };
            if let Some(list) = self
                .get(cx, &format!("/repositories/{}", seg(&slug, false)), &params)
                .await?
            {
                out.extend(values(&list).cloned());
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl VcsProvider for Bitbucket {
    fn id(&self) -> &'static str {
        "bitbucket"
    }

    fn label(&self) -> &'static str {
        "Bitbucket"
    }

    /// Decision 4: the credential signs in and sees at least one repository.
    async fn verify_link(&self, _account: AccountId, cx: &SourceCx) -> Result<LinkProof, OneError> {
        if Self::authorization(cx)?.is_none() {
            self.check_cx(cx)?;
            return Ok(LinkProof {
                label: "public repositories on Bitbucket".into(),
                external_ref: None,
                login: None,
                host_key: None,
            });
        }
        let me = self.get(cx, "/user", &[]).await?;
        let login = me
            .as_ref()
            .and_then(|m| text(m, "/username").or_else(|| text(m, "/nickname")));
        let sees = !self.repositories(cx, None, 1, "1").await?.is_empty();
        if !sees {
            return Err(OneError::forbidden(
                "the credential sees no Bitbucket repository",
            ));
        }
        Ok(LinkProof {
            label: format!(
                "{} on Bitbucket",
                login.clone().unwrap_or_else(|| "an access token".into())
            ),
            external_ref: None,
            login,
            host_key: None,
        })
    }

    async fn source_repos(
        &self,
        cx: &SourceCx,
        query: Option<&str>,
        page: u32,
    ) -> Result<Vec<SourceRepo>, OneError> {
        if Self::authorization(cx)?.is_none() {
            return Ok(Vec::new());
        }
        Ok(self
            .repositories(cx, query, page, "50")
            .await?
            .iter()
            .filter_map(source_repo)
            .collect())
    }

    async fn repo_info(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<SourceRepo>, OneError> {
        Ok(self
            .get(cx, &repo_path(repo), &[])
            .await?
            .as_ref()
            .and_then(source_repo))
    }

    async fn source_branches(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Vec<RefInfo>, OneError> {
        let list = self
            .walk(
                cx,
                &format!("{}/refs/branches", repo_path(repo)),
                &[("pagelen", "100")],
                1000,
            )
            .await?
            .ok_or_else(|| OneError::not_found(repo.full_name()))?;
        Ok(list
            .iter()
            .filter_map(|b| {
                Some(RefInfo {
                    name: text(b, "/name")?,
                    sha: text(b, "/target/hash")?,
                })
            })
            .collect())
    }

    async fn tags(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        page: u32,
    ) -> Result<Vec<RefInfo>, OneError> {
        let page = page.max(1).to_string();
        let list = self
            .get(
                cx,
                &format!("{}/refs/tags", repo_path(repo)),
                &[
                    ("pagelen", "50"),
                    ("page", page.as_str()),
                    ("sort", "-target.date"),
                ],
            )
            .await?
            .ok_or_else(|| OneError::not_found(repo.full_name()))?;
        Ok(values(&list)
            .filter_map(|t| {
                Some(RefInfo {
                    name: text(t, "/name")?,
                    sha: text(t, "/target/hash")?,
                })
            })
            .collect())
    }

    async fn resolve_ref(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        self.resolve(cx, repo, git_ref).await
    }

    async fn list_tree(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<TreeEntry>, OneError> {
        let sha = self
            .resolve(cx, repo, git_ref)
            .await?
            .ok_or_else(|| OneError::not_found(format!("the ref `{git_ref}`")))?;
        let limit = limit.min(TREE_LIMIT_MAX);
        let under = path.trim_matches('/');
        let at = if under.is_empty() {
            format!("{}/src/{}/", repo_path(repo), seg(&sha, false))
        } else {
            format!(
                "{}/src/{}/{}/",
                repo_path(repo),
                seg(&sha, false),
                seg(under, true)
            )
        };
        let Some(listed) = self
            .walk(cx, &at, &[("max_depth", "20"), ("pagelen", "100")], limit)
            .await?
        else {
            return Ok(Vec::new());
        };
        Ok(listed
            .iter()
            .filter_map(|e| {
                let path = text(e, "/path")?;
                let attributes: Vec<&str> = e
                    .get("attributes")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let kind = match e.get("type").and_then(Value::as_str)? {
                    "commit_directory" => TreeKind::Dir,
                    _ if attributes.contains(&"subrepository") => TreeKind::Submodule,
                    _ if attributes.contains(&"link") => TreeKind::Symlink,
                    _ => TreeKind::File,
                };
                Some(TreeEntry {
                    path,
                    kind,
                    size: e.get("size").and_then(Value::as_u64),
                })
            })
            .collect())
    }

    async fn read_blob(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        let Some(sha) = self.resolve(cx, repo, git_ref).await? else {
            return Ok(None);
        };
        let file = format!(
            "{}/src/{}/{}",
            repo_path(repo),
            seg(&sha, false),
            seg(path.trim_matches('/'), true)
        );
        let Some(meta) = self.get(cx, &file, &[("format", "meta")]).await? else {
            return Ok(None);
        };
        if meta.get("type").and_then(Value::as_str) != Some("commit_file") {
            return Ok(None);
        }
        let size = meta.get("size").and_then(Value::as_u64).unwrap_or(0);
        if size > max_bytes {
            return Err(ever_one_vcs_api::too_large(Some(size), max_bytes));
        }
        let (status, bytes) = self.raw(cx, Method::GET, &file, &[], None).await?;
        match status {
            200 if bytes.len() as u64 <= max_bytes => Ok(Some(bytes)),
            200 => Err(ever_one_vcs_api::too_large(None, max_bytes)),
            404 => Ok(None),
            s => Err(upstream(format!("{s} reading a file"))),
        }
    }

    async fn commit(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        sha: &str,
    ) -> Result<Option<CommitInfo>, OneError> {
        if !is_commit_id(sha) {
            return Ok(None);
        }
        let Some(c) = self
            .get(
                cx,
                &format!("{}/commit/{}", repo_path(repo), seg(sha, false)),
                &[],
            )
            .await?
        else {
            return Ok(None);
        };
        let author = text(&c, "/author/user/display_name").or_else(|| {
            text(&c, "/author/raw").map(|raw| {
                raw.split_once('<')
                    .map_or(raw.as_str(), |(name, _)| name)
                    .trim()
                    .to_owned()
            })
        });
        Ok(Some(CommitInfo {
            sha: text(&c, "/hash").unwrap_or_else(|| sha.to_owned()),
            message: text(&c, "/message").unwrap_or_default(),
            author_name: author,
            authored_at: text(&c, "/date").and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok()),
            url: text(&c, "/links/html/href"),
        }))
    }

    /// The files `head` changed since it left `base` (`diffstat/{head}..{base}`).
    async fn compare(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        let path = format!(
            "{}/diffstat/{}..{}",
            repo_path(repo),
            seg(head, false),
            seg(base, false)
        );
        let Some(stats) = self.walk(cx, &path, &[("pagelen", "500")], 5000).await? else {
            return Ok(None);
        };
        let mut out = ChangedFiles::default();
        let push = |list: &mut Vec<String>, name: Option<String>| {
            if let Some(name) = name
                && !list.contains(&name)
            {
                list.push(name);
            }
        };
        for s in &stats {
            let old = text(s, "/old/path");
            let new = text(s, "/new/path");
            match s.get("status").and_then(Value::as_str) {
                Some("added") => push(&mut out.added, new),
                Some("removed") => push(&mut out.removed, old),
                Some("renamed") => {
                    push(&mut out.removed, old);
                    push(&mut out.added, new);
                }
                _ => push(&mut out.modified, new.or(old)),
            }
        }
        Ok(Some(out))
    }

    /// The connection's credential over HTTPS (Bitbucket cannot narrow it); a public repository
    /// needs none.
    async fn clone_credential(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        ttl: time::Duration,
    ) -> Result<CloneCredential, OneError> {
        self.check_cx(cx)?;
        // The repository's own deploy key, over SSH to bitbucket.org (decision 13).
        if let Some(Credential::SshKey { private, .. }) = &cx.repo_credential
            && let Some((url, known)) = self.ssh_target(cx, repo).await?
        {
            return Ok(CloneCredential {
                url,
                repository: repo.full_name(),
                read_only: true,
                auth: CloneAuth::SshKey {
                    private: private.clone(),
                    known_hosts: Some(known),
                },
                expires_at: Some(OffsetDateTime::now_utc() + ttl.min(CLONE_TTL_MAX)),
                narrowed: true,
                submodules: Vec::new(),
            });
        }
        let basic = match &cx.credential {
            Credential::Token { value, .. } => Some(format!("{TOKEN_USER}:{value}")),
            Credential::Basic { user, password } => Some(format!("{user}:{password}")),
            Credential::None => None,
            other => {
                return Err(OneError::invalid(format!(
                    "a Bitbucket connection cannot clone with `{}`",
                    other.kind()
                )));
            }
        };
        let auth = basic.map_or(CloneAuth::None, |pair| CloneAuth::Header {
            name: "Authorization".into(),
            value: format!("Basic {}", STANDARD.encode(pair)),
        });
        Ok(CloneCredential {
            url: format!("{}/{}/{}.git", self.0.web, repo.owner, repo.repo),
            repository: repo.full_name(),
            read_only: true,
            expires_at: (auth != CloneAuth::None)
                .then(|| OffsetDateTime::now_utc() + ttl.min(CLONE_TTL_MAX)),
            narrowed: auth == CloneAuth::None,
            auth,
            submodules: Vec::new(),
        })
    }

    /// The connection's credential opens what it opens: submodules in the same workspace ride
    /// along.
    async fn clone_credential_with(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        submodules: &[RepoRef],
        ttl: time::Duration,
    ) -> Result<CloneCredential, OneError> {
        // A deploy key opens its one repository: submodules need the connection's credential.
        let mut lease = if !submodules.is_empty()
            && matches!(cx.repo_credential, Some(Credential::SshKey { .. }))
        {
            let mut own = cx.clone();
            own.repo_credential = None;
            self.clone_credential(&own, repo, ttl).await?
        } else {
            self.clone_credential(cx, repo, ttl).await?
        };
        lease.submodules = submodules.iter().map(RepoRef::full_name).collect();
        Ok(lease)
    }

    /// Decision 13: an access key on the repository (Bitbucket's deploy keys only read), for
    /// clones over SSH to bitbucket.org. Needs admin rights on the repository.
    async fn add_deploy_key(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        public_key: &str,
        read_only: bool,
    ) -> Result<KeyRef, OneError> {
        self.check_cx(cx)?;
        if !read_only {
            return Err(OneError::invalid(
                "Bitbucket deploy keys only read repositories",
            ));
        }
        if self.ssh_target(cx, repo).await?.is_none() {
            return Err(ever_one_vcs_api::unsupported(
                "bitbucket",
                "add_deploy_key (the repository has no SSH clone address on bitbucket.org)",
            ));
        }
        let body = json!({ "key": public_key, "label": format!("ever-one {}", cx.connection) });
        let path = format!("{}/deploy-keys", repo_path(repo));
        let (status, answer) = self.call(cx, Method::POST, &path, &[], Some(&body)).await?;
        match status {
            200 | 201 => {}
            403 | 404 => {
                return Err(OneError::forbidden(
                    "adding a deploy key needs admin rights on the repository",
                ));
            }
            s => return Err(upstream(format!("{s} adding a deploy key"))),
        }
        Ok(KeyRef {
            external_id: answer.get("id").map(ToString::to_string),
            fingerprint: HostKey::from_openssh(public_key)
                .map(|k| k.fingerprint)
                .unwrap_or_default(),
        })
    }

    async fn remove_deploy_key(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        key: &KeyRef,
    ) -> Result<(), OneError> {
        self.check_cx(cx)?;
        let Some(id) = key.external_id.as_deref() else {
            return Ok(());
        };
        let path = format!("{}/deploy-keys/{}", repo_path(repo), seg(id, false));
        let (status, _) = self.call(cx, Method::DELETE, &path, &[], None).await?;
        match status {
            200 | 204 | 404 => Ok(()),
            403 => Err(OneError::forbidden(
                "removing a deploy key needs admin rights on the repository",
            )),
            s => Err(upstream(format!("{s} removing a deploy key"))),
        }
    }

    async fn pull_request(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<PullRequestInfo>, OneError> {
        let Some(pr) = self
            .get(
                cx,
                &format!("{}/pullrequests/{number}", repo_path(repo)),
                &[],
            )
            .await?
        else {
            return Ok(None);
        };
        // The answer names the head by a short hash: the full one is the commit's.
        let short = text(&pr, "/source/commit/hash").unwrap_or_default();
        let head_sha = if is_commit_id(&short) || short.is_empty() {
            short
        } else {
            self.resolve(cx, repo, &short).await?.unwrap_or(short)
        };
        let state = match text(&pr, "/state").as_deref() {
            Some("MERGED") => "merged",
            Some("DECLINED" | "SUPERSEDED") => "closed",
            _ => "open",
        };
        Ok(Some(PullRequestInfo {
            number,
            title: text(&pr, "/title").unwrap_or_default(),
            state: state.into(),
            head_sha,
            head_ref: text(&pr, "/source/branch/name").unwrap_or_default(),
            head_repo: text(&pr, "/source/repository/full_name").unwrap_or_default(),
            base_ref: text(&pr, "/destination/branch/name").unwrap_or_default(),
            from_fork: events::from_fork(&pr),
            author_login: text(&pr, "/author/nickname").unwrap_or_default(),
            draft: pr.get("draft").and_then(Value::as_bool).unwrap_or(false),
            labels: Vec::new(),
        }))
    }

    /// Bitbucket has no simple call for a user's permission on a repository.
    async fn author_permission(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _login: &str,
    ) -> Result<RepoPermission, OneError> {
        Ok(RepoPermission::Unknown)
    }

    async fn set_commit_status(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        sha: &str,
        status: &CommitStatus,
    ) -> Result<(), OneError> {
        // Bitbucket requires an address: the commit's page stands in for a missing one.
        let url = status.target_url.clone().unwrap_or_else(|| {
            format!(
                "{}/{}/{}/commits/{sha}",
                self.0.web,
                seg(&repo.owner, false),
                seg(&repo.repo, false)
            )
        });
        let body = json!({
            "key": status_key(&status.context),
            "state": build_state(status.state),
            "name": status.context,
            "url": url,
            "description": status.description,
        });
        let path = format!(
            "{}/commit/{}/statuses/build",
            repo_path(repo),
            seg(sha, false)
        );
        let (code, _) = self.call(cx, Method::POST, &path, &[], Some(&body)).await?;
        match code {
            200 | 201 => Ok(()),
            403 => Err(OneError::forbidden(
                "posting a build status needs write access to the repository",
            )),
            404 => Err(OneError::not_found(format!(
                "commit {sha} in {}",
                repo.full_name()
            ))),
            s => Err(upstream(format!("{s} posting a build status"))),
        }
    }

    async fn upsert_pr_comment(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
        marker: &str,
        body: &str,
        known: Option<&str>,
    ) -> Result<String, OneError> {
        let body = json!({ "content": { "raw": with_marker(marker, body) } });
        let comments = format!("{}/pullrequests/{number}/comments", repo_path(repo));
        let forbidden = || {
            OneError::forbidden("commenting needs write access to the pull request's repository")
        };
        let unknown = || OneError::not_found(format!("pull request #{number}"));
        // Edits comment `id`: its ref, or `None` when it is gone.
        let edit = |id: u64| {
            let path = format!("{comments}/{id}");
            let body = body.clone();
            async move {
                let (code, _) = self.call(cx, Method::PUT, &path, &[], Some(&body)).await?;
                match code {
                    200 => Ok(Some(id.to_string())),
                    404 => Ok(None),
                    403 => Err(forbidden()),
                    s => Err(upstream(format!("{s} editing a comment"))),
                }
            }
        };
        // The known comment first.
        if let Some(id) = known.and_then(|k| k.parse::<u64>().ok())
            && let Some(done) = edit(id).await?
        {
            return Ok(done);
        }
        // Else the newest comment carrying the marker.
        let listed = self
            .walk(cx, &comments, &[("pagelen", "100")], usize::MAX)
            .await?
            .ok_or_else(unknown)?;
        let found = if marker.is_empty() {
            None
        } else {
            listed
                .iter()
                .filter(|c| c.get("deleted").and_then(Value::as_bool) != Some(true))
                .filter(|c| text(c, "/content/raw").is_some_and(|t| t.contains(marker)))
                .filter_map(|c| c.get("id").and_then(Value::as_u64))
                .max()
        };
        if let Some(id) = found
            && let Some(done) = edit(id).await?
        {
            return Ok(done);
        }
        let (code, made) = self
            .call(cx, Method::POST, &comments, &[], Some(&body))
            .await?;
        match code {
            200 | 201 => made
                .get("id")
                .and_then(Value::as_u64)
                .map(|id| id.to_string())
                .ok_or_else(|| upstream("a created comment without an id")),
            403 => Err(forbidden()),
            404 => Err(unknown()),
            s => Err(upstream(format!("{s} adding a comment"))),
        }
    }

    /// Creates the repository webhook with the caller's secret, or updates the one already
    /// pointing here.
    async fn install_webhook(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        hook: &HookSpec,
    ) -> Result<HookRef, OneError> {
        let hooks = format!("{}/hooks", repo_path(repo));
        let url = self.hook_url(&hook.id);
        let mut events: Vec<&str> = Vec::new();
        if hook.events.contains(&HookEvent::Push) || hook.events.contains(&HookEvent::Tag) {
            events.push("repo:push");
        }
        if hook.events.contains(&HookEvent::PullRequest) {
            events.extend(PR_EVENTS);
        }
        let body = json!({ "description": "Ever One", "url": url, "active": true,
                           "secret": hook.secret, "events": events });
        let forbidden = || {
            OneError::forbidden(
                "adding a webhook needs the credential's webhook permission (repository admin)",
            )
        };
        let (status, list) = self
            .call(cx, Method::GET, &hooks, &[("pagelen", "100")], None)
            .await?;
        let existing = match status {
            200 => values(&list)
                .find(|h| text(h, "/url").as_deref() == Some(url.as_str()))
                .and_then(|h| text(h, "/uuid")),
            403 => return Err(forbidden()),
            404 => return Err(OneError::not_found(repo.full_name())),
            s => return Err(upstream(format!("{s} listing webhooks"))),
        };
        let (status, made) = match &existing {
            Some(uuid) => {
                self.call(
                    cx,
                    Method::PUT,
                    &format!("{hooks}/{}", seg(uuid, false)),
                    &[],
                    Some(&body),
                )
                .await?
            }
            None => {
                self.call(cx, Method::POST, &hooks, &[], Some(&body))
                    .await?
            }
        };
        match status {
            200 | 201 => Ok(HookRef {
                external_id: text(&made, "/uuid").or(existing).unwrap_or_default(),
                url,
            }),
            403 => Err(forbidden()),
            s => Err(upstream(format!("{s} adding the webhook"))),
        }
    }

    async fn remove_webhook(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        hook: &HookRef,
    ) -> Result<(), OneError> {
        let path = format!(
            "{}/hooks/{}",
            repo_path(repo),
            seg(&hook.external_id, false)
        );
        let (status, _) = self.call(cx, Method::DELETE, &path, &[], None).await?;
        match status {
            200..=299 | 404 => Ok(()),
            403 => Err(OneError::forbidden(
                "removing a webhook needs the credential's webhook permission",
            )),
            s => Err(upstream(format!("{s} removing the webhook"))),
        }
    }
}

// ── the webhook route ───────────────────────────────────────────────────────

#[derive(Clone)]
struct Hooks {
    pool: PgPool,
    hooks: SourceHooks,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// A verified delivery → `vcs.push` / `vcs.tag` per ref change, or `vcs.pull_request`, for the
/// hook's workspace (an unknown hook or a bad signature 401 alike, anything else 200, a failure
/// 500 → retried).
async fn hook(
    State(state): State<Hooks>,
    Path(hook_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, &'static str) {
    match receive(&state, &hook_id, &headers, &body).await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::warn!(error = %e, "bitbucket hook failed; the host will retry");
            (StatusCode::INTERNAL_SERVER_ERROR, "not processed")
        }
    }
}

async fn receive(
    state: &Hooks,
    hook_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(StatusCode, &'static str), OneError> {
    let header = |name: &str| -> String {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    // An unknown hook and a wrong signature answer alike: which repositories are bound never
    // leaks.
    let Some(installed) = state.hooks.find("bitbucket", hook_id).await? else {
        return Ok((StatusCode::UNAUTHORIZED, "bad signature"));
    };
    let signature = header("x-hub-signature");
    let verified = signature.starts_with("sha256=")
        && ever_one_crypto::hmac_sha256_verify(installed.secret.as_bytes(), body, &signature);
    state
        .hooks
        .delivered("bitbucket", hook_id, verified)
        .await?;
    if !verified {
        return Ok((StatusCode::UNAUTHORIZED, "bad signature"));
    }
    let Ok(event) = serde_json::from_slice::<Value>(body) else {
        return Ok((StatusCode::BAD_REQUEST, "not JSON"));
    };
    // The hook was installed on one repository: another repository's events are not its.
    if let Some(expected) = &installed.repo_external_id
        && text(&event, "/repository/uuid").as_ref() != Some(expected)
    {
        return Ok((StatusCode::OK, "not this hook's repository"));
    }
    let request = header("x-request-uuid");
    let meta = events::Meta {
        installation: format!("hook:{hook_id}"),
        workspace: installed.workspace,
        delivery: &request,
    };
    let (out, answer) = match normalised(&header("x-event-key"), &event, &meta)? {
        Ok(found) => found,
        Err(ignored) => return Ok((StatusCode::OK, ignored)),
    };
    let mut tx = state.pool.begin().await.map_err(pg)?;
    let mut appended = 0;
    for (delivery, event_type, data) in out {
        if !request.is_empty() {
            let fresh = sqlx::query(
                "INSERT INTO p_vcs_bitbucket.deliveries (delivery_id) VALUES ($1) \
                 ON CONFLICT DO NOTHING",
            )
            .bind(format!("{hook_id}:{delivery}"))
            .execute(&mut *tx)
            .await
            .map_err(pg)?
            .rows_affected()
                == 1;
            if !fresh {
                continue;
            }
        }
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new("vcs:bitbucket", event_type, data),
        )
        .await
        .map_err(OneError::from)?;
        appended += 1;
    }
    tx.commit().await.map_err(pg)?;
    // Deliveries only matter within the host's retry window (decision 19: 7 days).
    let _ = sqlx::query(
        "DELETE FROM p_vcs_bitbucket.deliveries WHERE delivery_id IN (
             SELECT delivery_id FROM p_vcs_bitbucket.deliveries
              WHERE received_at < now() - interval '7 days' LIMIT 100)",
    )
    .execute(&state.pool)
    .await;
    if appended == 0 {
        return Ok((StatusCode::OK, "already received"));
    }
    Ok((StatusCode::OK, answer))
}

/// The events of one verified delivery, each with its delivery id (`<request>:<index>` for a
/// push's ref changes, `<request>:pr` for a pull request) and the answer; `Err` names why there
/// are none.
type Normalised = Result<(Vec<(String, &'static str, Value)>, &'static str), &'static str>;

fn normalised(kind: &str, event: &Value, meta: &events::Meta<'_>) -> Result<Normalised, OneError> {
    let request = meta.delivery;
    if kind == "repo:push" {
        let mut out = Vec::new();
        for (index, (push, details, tag)) in events::pushes_of(event, meta).into_iter().enumerate()
        {
            out.push((
                format!("{request}:{index}"),
                if tag { TAG_EVENT } else { PUSH_EVENT },
                ever_one_vcs_api::source::push_payload(&push, &details)?,
            ));
        }
        return Ok(if out.is_empty() {
            Err("not a branch or tag push")
        } else {
            Ok((out, "push accepted"))
        });
    }
    if kind.starts_with("pullrequest:") {
        return Ok(match events::pull_request_of(event, kind, meta) {
            Some(pr) => Ok((
                vec![(
                    format!("{request}:pr"),
                    PULL_REQUEST_EVENT,
                    serde_json::to_value(&pr).map_err(OneError::internal)?,
                )],
                "pull request accepted",
            )),
            None => Err("pull request action ignored"),
        });
    }
    Ok(Err("ignored"))
}

// ── the plugin ──────────────────────────────────────────────────────────────

/// The plugin.
#[derive(Default)]
pub struct BitbucketPlugin {
    hooks: OnceLock<Hooks>,
}

impl BitbucketPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// `(api_url, web_url)` from the plugin's configuration (the real addresses by default).
fn addresses(config: &Value) -> PluginResult<(String, String)> {
    let pick = |key: &str, default: &str| {
        config
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or(default)
            .trim_end_matches('/')
            .to_owned()
    };
    match config {
        Value::Null => {}
        Value::Object(map) if map.keys().all(|k| k == "api_url" || k == "web_url") => {}
        _ => {
            return Err(PluginError::config(
                MANIFEST.id,
                "the Bitbucket plugin takes `api_url` and `web_url` (tests only) and nothing else",
            ));
        }
    }
    Ok((pick("api_url", API_URL), pick("web_url", WEB_URL)))
}

#[async_trait]
impl Plugin for BitbucketPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_vcs_bitbucket",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        addresses(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let public_url = r
            .get::<PublicUrl>()
            .unwrap_or_else(|| PublicUrl("http://localhost:8970".into()));
        let (api, web) = addresses(cx.config())?;
        let provider = Bitbucket::new(&api, &web, public_url)
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        r.require::<VcsProviders>(MANIFEST.id)?
            .register(Arc::new(provider));
        let _ = self.hooks.set(Hooks {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            hooks: r.get::<SourceHooks>().unwrap_or_default(),
        });
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for BitbucketPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        Router::new()
    }

    /// The webhook at the platform's hook path (the plugin prefix's one exception).
    fn root_router(&self) -> Option<Router> {
        let state = self.hooks.get().cloned()?;
        Some(
            Router::new()
                .route("/v1/hooks/bitbucket/{hook}", post(hook))
                .with_state(state),
        )
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{addresses, build_state, seg, source_repo, status_key};

    #[test]
    fn a_long_context_becomes_a_short_stable_key() {
        assert_eq!(status_key("ever/preview/web"), "ever/preview/web");
        let long = "ever/preview/a-very-long-project-slug-that-overflows";
        let key = status_key(long);
        assert_eq!(key.chars().count(), 40);
        assert_eq!(key, status_key(long));
        assert!(key.starts_with(&long[..31]));
        assert_eq!(&key[31..32], "-");
        assert!(key[32..].chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(key, status_key(&format!("{long}2")));
    }

    #[test]
    fn states_map_to_bitbucket_build_states() {
        use ever_one_vcs_api::CommitState;
        assert_eq!(build_state(CommitState::Pending), "INPROGRESS");
        assert_eq!(build_state(CommitState::Success), "SUCCESSFUL");
        assert_eq!(build_state(CommitState::Failure), "FAILED");
        assert_eq!(build_state(CommitState::Error), "STOPPED");
    }

    #[test]
    fn repositories_are_named_by_workspace_and_slug_and_kept_by_uuid() {
        let r = source_repo(&json!({
            "uuid": "{6f8b2c1e-0000-4000-8000-000000000001}", "full_name": "acme/shop",
            "is_private": true, "mainbranch": { "name": "develop" },
            "links": { "html": { "href": "https://bitbucket.org/acme/shop" } }
        }))
        .unwrap();
        assert_eq!((r.owner.as_str(), r.name.as_str()), ("acme", "shop"));
        assert_eq!(
            r.external_id.as_deref(),
            Some("{6f8b2c1e-0000-4000-8000-000000000001}")
        );
        assert_eq!(r.default_branch, "develop");
        assert!(source_repo(&json!({ "name": "x" })).is_none());
    }

    #[test]
    fn names_are_encoded_for_one_segment_and_paths_keep_their_slashes() {
        assert_eq!(seg("feature/x y", false), "feature%2Fx%20y");
        assert_eq!(seg("apps/web/a b.ts", true), "apps/web/a%20b.ts");
        assert_eq!(seg("{uuid}", false), "%7Buuid%7D");
    }

    #[test]
    fn the_addresses_are_the_real_ones_unless_a_test_sets_them() {
        assert_eq!(
            addresses(&serde_json::Value::Null).unwrap(),
            (super::API_URL.to_owned(), super::WEB_URL.to_owned())
        );
        assert_eq!(
            addresses(&json!({ "api_url": "http://127.0.0.1:9/2.0/" }))
                .unwrap()
                .0,
            "http://127.0.0.1:9/2.0"
        );
        assert!(addresses(&json!({ "token": "x" })).is_err());
    }
}
