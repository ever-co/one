//! `vcs-git` — any Git server as a source (spec 029 / H08 decision 11): an `https://` address with
//! no credential (a public repository) or a user and token, or an SSH address with a key the
//! platform generated ([`ssh`]).
//!
//! A connection names the **server** (`base_url`, `https://git.example.com`); a resource's
//! `repo` is the path under it (`team/app.git`). There is no host API to call, so this provider
//! knows only what Git's own wire protocol advertises: branches, tags, the default branch and the
//! commits they point at, read from `info/refs` in Rust ([`pktline`]); the control plane never
//! shells out to `git`. Files, commits' messages and diffs are not known here: watch paths and
//! skip markers of a binding on this host are evaluated by the build (decision 21), and new
//! commits are found by polling or the generic webhook.
//!
//! Every address is the customer's: it passes [`ever_one_outbound::public`] (https only, public
//! addresses only, no redirects, bounded time and size) unless the operator set
//! `ONE_SOURCES_ALLOW_PRIVATE=1` or the installation itself answers on a loopback address
//! (decision 25).
//!
//! Over SSH the server's host key is pinned on first contact (or must match the one a person
//! gave, or the published one for the hosts built in), and a server presenting another key is
//! refused until a person accepts it (decision 12).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

mod pktline;
mod ssh;
#[cfg(any(test, feature = "standin"))]
pub mod ssh_standin;
#[cfg(any(test, feature = "standin"))]
pub mod standin;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_core::{AccountId, OneError};
use ever_one_http_api::PublicUrl;
use ever_one_outbound::public;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_vcs_api::source::CLONE_TTL_MAX;
use ever_one_vcs_api::{
    CloneAuth, CloneCredential, Credential, LinkProof, RefInfo, RepoRef, SourceCx, SourceRepo,
    VcsProvider, VcsProviders, unsupported,
};
use time::OffsetDateTime;

use crate::pktline::Advertised;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("vcs-git"),
    name: "Git",
    version: "0.1.0",
    description: "Any Git server over HTTPS or SSH as a source: branches and tags read from Git's own protocol.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    // Customers name their own servers: every call goes through the public-address rules.
    outbound_hosts: &["*"],
    env: &["ONE_SOURCES_ALLOW_PRIVATE"],
    storage: &[],
};

/// The largest ref advertisement read (a repository with tens of thousands of refs).
const ADVERTISEMENT_MAX: usize = 8 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);

struct Inner {
    http: reqwest::Client,
    /// The installation answers on a loopback URL (development, tests).
    loopback: bool,
    /// Private addresses are allowed: by the operator, or on a loopback installation.
    allow_private: bool,
}

/// The provider.
#[derive(Clone)]
pub struct Git(Arc<Inner>);

fn refused(why: impl std::fmt::Display) -> OneError {
    OneError::invalid(format!(
        "network-refused: the Git address is refused: {why}"
    ))
}

fn upstream(why: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "git".into(),
        message: why.to_string(),
    }
}

/// Orders names so that `v1.10` comes after `v1.9`: digit runs compare as numbers.
fn natural(a: &str, b: &str) -> std::cmp::Ordering {
    let key = |s: &str| -> Vec<(u8, u128, String)> {
        let mut out = Vec::new();
        let mut rest = s;
        while !rest.is_empty() {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 {
                let n = rest[..digits].parse().unwrap_or(u128::MAX);
                out.push((0, n, String::new()));
                rest = &rest[digits..];
            } else {
                let text = rest
                    .find(|c: char| c.is_ascii_digit())
                    .unwrap_or(rest.len());
                out.push((1, 0, rest[..text].to_owned()));
                rest = &rest[text..];
            }
        }
        out
    };
    key(a).cmp(&key(b))
}

/// Where a connection's repositories are.
enum Server {
    /// `https://…` (or `http://` where allowed).
    Https(String),
    /// `ssh://user@host…` or `user@host:…`.
    Ssh(ssh::Address),
}

impl Git {
    /// A provider under the given network rules.
    ///
    /// # Errors
    /// When the TLS backend cannot be set up.
    pub fn new(loopback: bool, allow_private: bool) -> Result<Self, reqwest::Error> {
        let allow_private = allow_private || loopback;
        Ok(Self(Arc::new(Inner {
            http: public::client(allow_private, TIMEOUT)?,
            loopback,
            allow_private,
        })))
    }

    /// The connection's server.
    fn server(cx: &SourceCx) -> Result<Server, OneError> {
        let base = cx
            .base_url
            .as_deref()
            .map(|b| b.trim_end_matches('/'))
            .filter(|b| !b.is_empty())
            .ok_or_else(|| {
                OneError::invalid("a Git connection names its server: give it a `base_url`")
            })?;
        if base.starts_with("ssh://") || (!base.contains("://") && base.contains('@')) {
            return ssh::Address::parse(base).map(Server::Ssh).ok_or_else(|| {
                OneError::invalid(
                    "invalid-address: an SSH server is `ssh://user@host[:port][/path]` or `user@host[:path]`",
                )
            });
        }
        Ok(Server::Https(base.to_owned()))
    }

    /// The repository's address over HTTPS: the connection's server and the repository's path
    /// under it.
    fn repo_url(&self, base: &str, repo: &RepoRef) -> Result<String, OneError> {
        let url = format!("{base}/{}/{}", repo.owner, repo.repo);
        public::check_url(&url, self.0.loopback, self.0.allow_private).map_err(refused)?;
        Ok(url)
    }

    /// The connection's SSH key.
    fn ssh_key(cx: &SourceCx) -> Result<&str, OneError> {
        match &cx.credential {
            Credential::SshKey { private, .. } => Ok(private),
            other => Err(OneError::invalid(format!(
                "an SSH server needs an `ssh_key` connection, not `{}`",
                other.kind()
            ))),
        }
    }

    /// What the repository advertises over SSH.
    async fn advertised_over_ssh(
        &self,
        cx: &SourceCx,
        addr: &ssh::Address,
        repo: &RepoRef,
    ) -> Result<Option<Advertised>, OneError> {
        let key = Self::ssh_key(cx)?;
        let expect = ssh::Expect::of(addr, cx.host_key.as_deref())?;
        let mut session = ssh::connect(addr, expect, self.0.allow_private).await?;
        let read = session
            .advertisement(&addr.user, key, &addr.repo_path(repo), ADVERTISEMENT_MAX)
            .await;
        session.end().await;
        match read? {
            None => Ok(None),
            Some(bytes) => pktline::parse(&bytes)
                .map(Some)
                .map_err(|why| OneError::invalid(format!("not-a-git-repository: {why}"))),
        }
    }

    fn authenticated(cx: &SourceCx, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &cx.credential {
            Credential::Basic { user, password } => request.basic_auth(user, Some(password)),
            Credential::Token { value, user, .. } => {
                request.basic_auth(user.as_deref().unwrap_or("git"), Some(value))
            }
            _ => request,
        }
    }

    /// What the repository advertises; `None` when the server has no such repository.
    async fn advertised(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<Advertised>, OneError> {
        let base = match Self::server(cx)? {
            Server::Https(base) => base,
            Server::Ssh(addr) => return self.advertised_over_ssh(cx, &addr, repo).await,
        };
        let url = format!(
            "{}/info/refs?service=git-upload-pack",
            self.repo_url(&base, repo)?
        );
        let response = Self::authenticated(cx, self.0.http.get(&url))
            .send()
            .await
            .map_err(|e| match public::reason(&e) {
                public::PublicError::PrivateAddress => refused(public::PublicError::PrivateAddress),
                why => upstream(why),
            })?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 => {
                return Err(OneError::forbidden(if cx.credential == Credential::None {
                    "needs-credential: the repository is private; link a connection with a user and a token for it"
                } else {
                    "the Git server refused the connection's credential"
                }));
            }
            404 | 410 => return Ok(None),
            300..=399 => return Err(refused(public::PublicError::Redirected)),
            s => return Err(upstream(format!("{s} listing refs"))),
        }
        let smart = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| t.starts_with("application/x-git-upload-pack-advertisement"));
        if !smart {
            return Err(OneError::invalid(
                "not-a-git-repository: the address does not speak Git's smart HTTP protocol",
            ));
        }
        let body = public::read_capped(response, ADVERTISEMENT_MAX)
            .await
            .map_err(upstream)?;
        pktline::parse(&body)
            .map(Some)
            .map_err(|why| OneError::invalid(format!("not-a-git-repository: {why}")))
    }

    async fn must_advertise(&self, cx: &SourceCx, repo: &RepoRef) -> Result<Advertised, OneError> {
        self.advertised(cx, repo)
            .await?
            .ok_or_else(|| OneError::not_found(repo.full_name()))
    }
}

#[async_trait]
impl VcsProvider for Git {
    fn id(&self) -> &'static str {
        "git"
    }

    fn label(&self) -> &'static str {
        "Git"
    }

    /// Decision 4 for a server with no accounts API: the address must be one the network rules
    /// allow; a private repository proves its credential when it is bound (`repo_info`). Over
    /// SSH the server is contacted and its host key handed back to be pinned (decision 12): the
    /// key may not be on the server yet, so no repository is read.
    async fn verify_link(&self, _account: AccountId, cx: &SourceCx) -> Result<LinkProof, OneError> {
        let base = match Self::server(cx)? {
            Server::Https(base) => base,
            Server::Ssh(addr) => {
                Self::ssh_key(cx)?;
                let expect = ssh::Expect::of(&addr, cx.host_key.as_deref())?;
                let session = ssh::connect(&addr, expect, self.0.allow_private).await?;
                let host_key = session.host_key.clone();
                session.end().await;
                return Ok(LinkProof {
                    label: addr.host.clone(),
                    external_ref: None,
                    login: Some(addr.user.clone()),
                    host_key: Some(host_key),
                });
            }
        };
        let probe = RepoRef {
            host: "git".into(),
            owner: "x".into(),
            repo: "y".into(),
        };
        self.repo_url(&base, &probe)?;
        let host = cx
            .base_url
            .as_deref()
            .and_then(|b| url::Url::parse(b).ok())
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default();
        let login = match &cx.credential {
            Credential::Basic { user, .. } => Some(user.clone()),
            Credential::Token { user, .. } => user.clone(),
            Credential::None => None,
            other => {
                return Err(OneError::invalid(format!(
                    "a Git connection is a user and token (basic), a token or none, not `{}`",
                    other.kind()
                )));
            }
        };
        Ok(LinkProof {
            label: host,
            external_ref: None,
            login,
            host_key: None,
        })
    }

    /// A Git server lists nothing: repositories are named by their path.
    async fn source_repos(
        &self,
        _cx: &SourceCx,
        _query: Option<&str>,
        _page: u32,
    ) -> Result<Vec<SourceRepo>, OneError> {
        Ok(Vec::new())
    }

    async fn repo_info(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<SourceRepo>, OneError> {
        let Some(ad) = self.advertised(cx, repo).await? else {
            return Ok(None);
        };
        let default_branch = ad
            .default_branch
            .clone()
            .or_else(|| ad.branches.contains_key("main").then(|| "main".to_owned()))
            .or_else(|| ad.branches.keys().next().cloned())
            .unwrap_or_else(|| "main".into());
        Ok(Some(SourceRepo {
            owner: repo.owner.clone(),
            name: repo.repo.clone(),
            // Git's protocol has no stable repository id: a moved repository is a new address.
            external_id: None,
            default_branch,
            private: cx.credential != Credential::None,
            html_url: None,
        }))
    }

    async fn source_branches(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Vec<RefInfo>, OneError> {
        Ok(self
            .must_advertise(cx, repo)
            .await?
            .branches
            .into_iter()
            .map(|(name, sha)| RefInfo { name, sha })
            .collect())
    }

    /// Every tag on the first page, highest name first (`v1.10` before `v1.9`): the protocol
    /// tells no dates.
    async fn tags(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        page: u32,
    ) -> Result<Vec<RefInfo>, OneError> {
        if page > 1 {
            return Ok(Vec::new());
        }
        let mut tags = self.must_advertise(cx, repo).await?.tags;
        tags.sort_by(|a, b| natural(&b.0, &a.0));
        Ok(tags
            .into_iter()
            .map(|(name, sha)| RefInfo { name, sha })
            .collect())
    }

    async fn resolve_ref(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        Ok(self
            .advertised(cx, repo)
            .await?
            .and_then(|ad| ad.resolve(git_ref)))
    }

    /// The connection's own credential over HTTPS (a Git server mints nothing narrower); a public
    /// repository needs none. Over SSH, the connection's key with the pinned host key as
    /// `known_hosts`, so the builder checks the same server.
    async fn clone_credential(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        ttl: time::Duration,
    ) -> Result<CloneCredential, OneError> {
        let base = match Self::server(cx)? {
            Server::Https(base) => base,
            Server::Ssh(addr) => {
                let private = Self::ssh_key(cx)?.to_owned();
                let known_hosts = cx
                    .host_key
                    .as_deref()
                    .filter(|k| !k.starts_with("SHA256:"))
                    .map(|line| {
                        let key: Vec<&str> = line.split_whitespace().take(2).collect();
                        format!("{} {}", addr.known_hosts_name(), key.join(" "))
                    });
                return Ok(CloneCredential {
                    url: addr.clone_url(repo),
                    repository: repo.full_name(),
                    read_only: true,
                    auth: CloneAuth::SshKey {
                        private,
                        known_hosts,
                    },
                    expires_at: Some(OffsetDateTime::now_utc() + ttl.min(CLONE_TTL_MAX)),
                    narrowed: false,
                    submodules: Vec::new(),
                });
            }
        };
        let url = self.repo_url(&base, repo)?;
        let basic = |user: &str, secret: &str| CloneAuth::Header {
            name: "Authorization".into(),
            value: format!("Basic {}", STANDARD.encode(format!("{user}:{secret}"))),
        };
        let (auth, narrowed) = match &cx.credential {
            Credential::Basic { user, password } => (basic(user, password), false),
            Credential::Token { value, user, .. } => {
                (basic(user.as_deref().unwrap_or("git"), value), false)
            }
            Credential::None => (CloneAuth::None, true),
            other => {
                return Err(OneError::invalid(format!(
                    "a Git connection is a user and token (basic), a token or none, not `{}`",
                    other.kind()
                )));
            }
        };
        let expires_at =
            (auth != CloneAuth::None).then(|| OffsetDateTime::now_utc() + ttl.min(CLONE_TTL_MAX));
        Ok(CloneCredential {
            url,
            repository: repo.full_name(),
            read_only: true,
            auth,
            expires_at,
            narrowed,
            submodules: Vec::new(),
        })
    }

    /// The connection's credential opens what it opens: submodules on the same server ride along.
    async fn clone_credential_with(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        submodules: &[RepoRef],
        ttl: time::Duration,
    ) -> Result<CloneCredential, OneError> {
        let mut lease = self.clone_credential(cx, repo, ttl).await?;
        lease.submodules = submodules.iter().map(RepoRef::full_name).collect();
        Ok(lease)
    }

    /// Decision 13: an Ed25519 key the person adds to the server as a read-only deploy key.
    async fn new_ssh_key(&self, comment: &str) -> Result<Credential, OneError> {
        ssh::new_key(comment)
    }

    async fn install_webhook(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _hook: &ever_one_vcs_api::HookSpec,
    ) -> Result<ever_one_vcs_api::HookRef, OneError> {
        // No API to install one through: the binding is polled, or its generic webhook is called.
        Err(unsupported("git", "install_webhook"))
    }
}

/// The plugin.
#[derive(Default)]
pub struct GitPlugin {
    provider: OnceLock<Git>,
}

impl GitPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Whether the installation answers on a loopback address (development, tests).
/// By the installation's own rule (`PublicUrl::is_loopback`): a user name in front of the host is
/// not loopback; any `127/8` address and a `.localhost` name are.
fn is_loopback(public_url: &str) -> bool {
    ever_one_http_api::PublicUrl(public_url.to_owned()).is_loopback()
}

#[async_trait]
impl Plugin for GitPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &serde_json::Value) -> PluginResult<()> {
        if config.is_null() || config.as_object().is_some_and(serde_json::Map::is_empty) {
            Ok(())
        } else {
            Err(PluginError::config(
                MANIFEST.id,
                "the Git plugin takes no configuration (ONE_SOURCES_ALLOW_PRIVATE=1 allows private addresses)",
            ))
        }
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let loopback = r.get::<PublicUrl>().is_some_and(|u| is_loopback(&u.0));
        let allow_private =
            ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_SOURCES_ALLOW_PRIVATE")
                .is_ok_and(|v| v == "1");
        let provider =
            Git::new(loopback, allow_private).map_err(|e| PluginError::init(MANIFEST.id, e))?;
        r.require::<VcsProviders>(MANIFEST.id)?
            .register(Arc::new(provider.clone()));
        let _ = self.provider.set(provider);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::{is_loopback, natural};

    #[test]
    fn tags_sort_by_their_numbers() {
        assert_eq!(natural("v1.9", "v1.10"), Ordering::Less);
        assert_eq!(natural("v2.0.0", "v10.0.0"), Ordering::Less);
        assert_eq!(natural("v1.0", "v1.0"), Ordering::Equal);
        assert_eq!(natural("release-2", "release-10"), Ordering::Less);
        assert_eq!(natural("a", "b"), Ordering::Less);
    }

    #[test]
    fn a_loopback_installation_is_recognised() {
        assert!(is_loopback("http://localhost:8970"));
        assert!(is_loopback("http://127.0.0.1:3000"));
        assert!(!is_loopback("https://app.example.com"));
        assert!(!is_loopback("not a url"));
        // The installation's own rule.
        assert!(!is_loopback("http://admin@localhost:8970"));
        assert!(!is_loopback("http://localhost:80@evil.example.com"));
        assert!(is_loopback("http://127.0.0.2:3000"));
        assert!(is_loopback("http://one.localhost:8970"));
    }
}
