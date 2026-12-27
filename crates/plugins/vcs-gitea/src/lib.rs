//! `vcs-gitea` — Gitea, Forgejo and Codeberg as a source (spec 029 / H08 decision 10): one
//! provider, since the three speak the same API.
//!
//! A connection names the **instance** (`base_url`, `https://git.example.com`, or the operator's
//! default `url`) and holds a personal access token. Everything is read with it; clones use it
//! too (the host cannot narrow it, so the lease says so). Webhooks are created by API with a
//! secret `sources` generated: deliveries come back to `/v1/hooks/gitea/<hook>` and are verified
//! by HMAC-SHA256 (`X-Gitea-Signature` or `X-Forgejo-Signature`) through the `SourceHooks` slot,
//! then de-duplicated on the host's delivery id (`p_vcs_gitea.deliveries`).
//!
//! Every address is the customer's: it passes [`ever_one_outbound::public`] unless the operator
//! set `ONE_SOURCES_ALLOW_PRIVATE=1` or the installation answers on a loopback address
//! (decision 25).
//!
//! Not built yet: the OAuth application flow, and deploy keys for clones over SSH.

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
use ever_one_outbound::public;
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration,
};
use ever_one_vcs_api::source::{CLONE_TTL_MAX, TREE_LIMIT_MAX};
use ever_one_vcs_api::{
    ChangedFiles, CloneAuth, CloneCredential, CommitInfo, CommitStatus, Credential, HookEvent,
    HookRef, HookSpec, HostKey, KeyRef, LinkProof, OauthGrant, PULL_REQUEST_EVENT, PUSH_EVENT,
    PullRequestInfo, RefInfo, RepoPermission, RepoRef, SourceCx, SourceHooks, SourceRepo,
    TAG_EVENT, TreeEntry, TreeKind, VcsProvider, VcsProviders, with_marker,
};
use reqwest::Method;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("vcs-gitea"),
    name: "Gitea",
    version: "0.1.0",
    description: "Gitea, Forgejo and Codeberg as a source: tokens, webhooks with a secret, pull requests.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::HttpOutbound,
    ],
    permissions: &[],
    // Customers name their own instances: every call goes through the public-address rules.
    outbound_hosts: &["*"],
    env: &["ONE_SOURCES_ALLOW_PRIVATE"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_112_100_000,
    name: "deliveries",
    sql: include_str!("../migrations/20261112100000_deliveries.sql"),
}];

const TIMEOUT: Duration = Duration::from_secs(20);
/// The largest API answer read.
const ANSWER_MAX: usize = 16 * 1024 * 1024;
/// How many pages a listing walks at most.
const PAGES_MAX: u32 = 10;

struct Inner {
    http: reqwest::Client,
    loopback: bool,
    allow_private: bool,
    /// The operator's default instance, for a connection that names none.
    default_url: Option<String>,
    public_url: PublicUrl,
}

/// The provider.
#[derive(Clone)]
pub struct Gitea(Arc<Inner>);

/// What a connection's OAuth application asks for (decision 10): repositories (webhooks are a
/// repository's settings) and who the person is.
const OAUTH_SCOPES: &str = "write:repository read:user";
/// A grant is renewed this long before its access token lapses.
const RENEW_BEFORE: time::Duration = time::Duration::minutes(2);

/// The SSH host keys codeberg.org publishes (decision 12; the fingerprints `vcs-git` pins, read
/// from the server on 2026-11-14 and matched against them).
const CODEBERG_HOST_KEYS: &[&str] = &[
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIVIC02vnjFyL+I4RHfvIGNtOgJMe769VTF1VR4EB3ZB",
    "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBL2pDxWr18SoiDJCGZ5LmxPygTlPu+cCKSkpqkvCyQzl5xmIMeKNdfdBpfbCGDPoZQghePzFZkKJNR/v9Win3Sc=",
];

/// How `known_hosts` names the server of a repository's SSH address (`git@host:owner/repo.git`
/// or `ssh://git@host:port/owner/repo.git`): `(host, name)`.
fn ssh_server(url: &str) -> Option<(String, String)> {
    if url.contains("://") && !url.starts_with("ssh://") {
        return None;
    }
    if let Some(rest) = url.strip_prefix("ssh://") {
        let (authority, _) = rest.split_once('/')?;
        let at = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let (host, port) = match at.rsplit_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().ok()?),
            None => (at, 22),
        };
        if host.is_empty() {
            return None;
        }
        let name = if port == 22 {
            host.to_owned()
        } else {
            format!("[{host}]:{port}")
        };
        return Some((host.to_owned(), name));
    }
    let (user_host, path) = url.split_once(':')?;
    let host = user_host.rsplit_once('@').map_or(user_host, |(_, h)| h);
    if host.is_empty() || host.contains('/') || path.is_empty() {
        return None;
    }
    Some((host.to_owned(), host.to_owned()))
}

/// A connection's OAuth application: its id, secret and grant.
fn app(cx: &SourceCx) -> Result<(&str, &str, Option<&OauthGrant>), OneError> {
    match &cx.credential {
        Credential::OauthApp {
            client_id,
            client_secret,
            grant,
        } => Ok((client_id, client_secret, grant.as_ref())),
        other => Err(OneError::invalid(format!(
            "unsupported-kind: a `{}` connection has no OAuth application",
            other.kind()
        ))),
    }
}

fn refused(why: impl std::fmt::Display) -> OneError {
    OneError::invalid(format!(
        "network-refused: the instance's address is refused: {why}"
    ))
}

fn upstream(why: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "gitea".into(),
        message: why.to_string(),
    }
}

fn text(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// A path segment, percent-encoded (slashes kept: paths and branch names nest).
fn seg(s: &str) -> String {
    s.split('/')
        .map(|part| {
            part.bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        (b as char).to_string()
                    }
                    other => format!("%{other:02X}"),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn repo_path(repo: &RepoRef) -> String {
    format!("/repos/{}/{}", seg(&repo.owner), seg(&repo.repo))
}

fn is_commit_id(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn source_repo(v: &Value) -> Option<SourceRepo> {
    Some(SourceRepo {
        owner: text(v, "/owner/login").or_else(|| text(v, "/owner/username"))?,
        name: text(v, "/name")?,
        external_id: v.get("id").map(ToString::to_string),
        default_branch: text(v, "/default_branch").unwrap_or_else(|| "main".into()),
        private: v.get("private").and_then(Value::as_bool).unwrap_or(true),
        html_url: text(v, "/html_url"),
    })
}

impl Gitea {
    /// A provider under the given network rules.
    ///
    /// # Errors
    /// When the TLS backend cannot be set up.
    pub fn new(
        loopback: bool,
        allow_private: bool,
        default_url: Option<String>,
        public_url: PublicUrl,
    ) -> Result<Self, reqwest::Error> {
        let allow_private = allow_private || loopback;
        Ok(Self(Arc::new(Inner {
            http: public::client(allow_private, TIMEOUT)?,
            loopback,
            allow_private,
            default_url,
            public_url,
        })))
    }

    /// The instance a connection names, checked against the network rules.
    fn instance(&self, cx: &SourceCx) -> Result<String, OneError> {
        let base = cx
            .base_url
            .as_deref()
            .or(self.0.default_url.as_deref())
            .map(|b| b.trim_end_matches('/'))
            .filter(|b| !b.is_empty())
            .ok_or_else(|| {
                OneError::invalid("a Gitea connection names its instance: give it a `base_url`")
            })?;
        public::check_url(base, self.0.loopback, self.0.allow_private).map_err(refused)?;
        Ok(base.to_owned())
    }

    fn token(cx: &SourceCx) -> Result<&str, OneError> {
        match &cx.credential {
            Credential::Token { value, .. } => Ok(value),
            Credential::OauthApp { grant: Some(g), .. } => Ok(&g.access),
            Credential::OauthApp { grant: None, .. } => Err(OneError::Conflict(
                "needs-reconnect: a person authorizes the connection's OAuth application first (sources.authorize)"
                    .into(),
            )),
            Credential::None => Ok(""),
            other => Err(OneError::invalid(format!(
                "a Gitea connection is a token, an OAuth application or none, not `{}`",
                other.kind()
            ))),
        }
    }

    /// One call to the instance's token endpoint (decision 10): the grant it answers. A refused
    /// code or refresh token is [`OneError::Forbidden`] (the person authorizes again).
    async fn grant(&self, cx: &SourceCx, form: &[(&str, &str)]) -> Result<OauthGrant, OneError> {
        let base = self.instance(cx)?;
        let response = self
            .0
            .http
            .post(format!("{base}/login/oauth/access_token"))
            .header("accept", "application/json")
            .form(form)
            .send()
            .await
            .map_err(|e| match public::reason(&e) {
                public::PublicError::PrivateAddress => refused(public::PublicError::PrivateAddress),
                why => upstream(why),
            })?;
        let status = response.status().as_u16();
        let bytes = public::read_capped(response, ANSWER_MAX)
            .await
            .map_err(|why| match why {
                public::PublicError::Redirected => refused(why),
                other => upstream(other),
            })?;
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if matches!(status, 400 | 401 | 403) {
            let why = text(&body, "/error_description")
                .or_else(|| text(&body, "/error"))
                .unwrap_or_else(|| status.to_string());
            return Err(OneError::forbidden(format!(
                "the instance refused the grant: {why}"
            )));
        }
        if status != 200 {
            return Err(upstream(format!("{status} from the token endpoint")));
        }
        let access = text(&body, "/access_token")
            .filter(|t| !t.is_empty())
            .ok_or_else(|| upstream("the token endpoint answered no access token"))?;
        let expires_at = body
            .get("expires_in")
            .and_then(Value::as_i64)
            .filter(|s| *s > 0)
            .map(|s| OffsetDateTime::now_utc() + time::Duration::seconds(s));
        Ok(OauthGrant {
            access,
            refresh: text(&body, "/refresh_token").filter(|t| !t.is_empty()),
            expires_at,
        })
    }

    /// One API call: the status and the JSON answer (`Null` when there is none).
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

    async fn raw(
        &self,
        cx: &SourceCx,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<(u16, Vec<u8>), OneError> {
        let base = self.instance(cx)?;
        let token = Self::token(cx)?;
        let mut request = self
            .0
            .http
            .request(method, format!("{base}/api/v1{path}"))
            .query(query);
        if !token.is_empty() {
            request = request.header("authorization", format!("token {token}"));
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|e| match public::reason(&e) {
            public::PublicError::PrivateAddress => refused(public::PublicError::PrivateAddress),
            why => upstream(why),
        })?;
        let status = response.status().as_u16();
        if status == 401 {
            return Err(OneError::forbidden(
                "the instance refused the connection's token",
            ));
        }
        let bytes = public::read_capped(response, ANSWER_MAX)
            .await
            .map_err(|why| match why {
                public::PublicError::Redirected => refused(why),
                other => upstream(other),
            })?;
        Ok((status, bytes))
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

    async fn resolve(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        let base = repo_path(repo);
        let branch = |name: &str| format!("{base}/branches/{}", seg(name));
        let tag = |name: &str| format!("{base}/tags/{}", seg(name));
        let of_branch = |v: Option<Value>| v.as_ref().and_then(|v| text(v, "/commit/id"));
        let of_tag = |v: Option<Value>| v.as_ref().and_then(|v| text(v, "/commit/sha"));
        if let Some(name) = git_ref.strip_prefix("refs/heads/") {
            return Ok(of_branch(self.get(cx, &branch(name), &[]).await?));
        }
        if let Some(name) = git_ref.strip_prefix("refs/tags/") {
            return Ok(of_tag(self.get(cx, &tag(name), &[]).await?));
        }
        if is_commit_id(git_ref) {
            let path = format!("{base}/git/commits/{}", seg(git_ref));
            return Ok(self
                .get(cx, &path, &[("stat", "false"), ("files", "false")])
                .await?
                .as_ref()
                .and_then(|c| text(c, "/sha")));
        }
        // A bare name is a branch first, then a tag.
        if let Some(sha) = of_branch(self.get(cx, &branch(git_ref), &[]).await?) {
            return Ok(Some(sha));
        }
        Ok(of_tag(self.get(cx, &tag(git_ref), &[]).await?))
    }

    /// Where a repository is cloned over SSH and the `known_hosts` lines its server must match:
    /// codeberg.org's published keys, or the instance's key the connection was given (decision
    /// 13). `None` when neither is known (clones then stay on HTTPS).
    async fn ssh_target(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<(String, String)>, OneError> {
        let Some(info) = self.get(cx, &repo_path(repo), &[]).await? else {
            return Ok(None);
        };
        let Some(url) = text(&info, "/ssh_url").filter(|u| !u.is_empty()) else {
            return Ok(None);
        };
        let Some((host, name)) = ssh_server(&url) else {
            return Ok(None);
        };
        let keys: Vec<String> = if host.eq_ignore_ascii_case("codeberg.org") {
            CODEBERG_HOST_KEYS.iter().map(|k| (*k).to_owned()).collect()
        } else {
            cx.host_key
                .as_deref()
                .and_then(HostKey::from_openssh)
                .map(|k| k.key)
                .into_iter()
                .collect()
        };
        if keys.is_empty() {
            return Ok(None);
        }
        let known = keys
            .iter()
            .map(|k| format!("{name} {k}"))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(Some((url, known)))
    }

    fn hook_url(&self, id: &str) -> String {
        self.0.public_url.join(&format!("/v1/hooks/gitea/{id}"))
    }
}

#[async_trait]
impl VcsProvider for Gitea {
    fn id(&self) -> &'static str {
        "gitea"
    }

    fn label(&self) -> &'static str {
        "Gitea"
    }

    /// The instance's authorization page for the connection's OAuth application (decision 10;
    /// the workspace registered the application with `redirect_uri` as its callback).
    fn oauth_authorize_url(
        &self,
        cx: &SourceCx,
        redirect_uri: &str,
        state: &str,
        challenge: &str,
    ) -> Result<Option<String>, OneError> {
        let (client_id, _, _) = app(cx)?;
        let base = self.instance(cx)?;
        let mut url = url::Url::parse(&format!("{base}/login/oauth/authorize"))
            .map_err(|e| OneError::invalid(format!("invalid-address: {e}")))?;
        url.query_pairs_mut()
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("state", state)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("scope", OAUTH_SCOPES);
        Ok(Some(url.into()))
    }

    async fn oauth_exchange(
        &self,
        cx: &SourceCx,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> Result<Credential, OneError> {
        let (client_id, client_secret, _) = app(cx)?;
        let grant = self
            .grant(
                cx,
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", client_id),
                    ("client_secret", client_secret),
                    ("code", code),
                    ("redirect_uri", redirect_uri),
                    ("code_verifier", verifier),
                ],
            )
            .await?;
        Ok(Credential::OauthApp {
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            grant: Some(grant),
        })
    }

    /// An OAuth grant whose access token lapses within two minutes is renewed with its refresh
    /// token (the instance may rotate it); other credentials never need it.
    async fn refresh(&self, cx: &SourceCx) -> Result<Option<Credential>, OneError> {
        let Credential::OauthApp {
            client_id,
            client_secret,
            grant: Some(grant),
        } = &cx.credential
        else {
            return Ok(None);
        };
        let (Some(refresh), Some(at)) = (grant.refresh.as_deref(), grant.expires_at) else {
            return Ok(None);
        };
        if at > OffsetDateTime::now_utc() + RENEW_BEFORE {
            return Ok(None);
        }
        let renewed = self
            .grant(
                cx,
                &[
                    ("grant_type", "refresh_token"),
                    ("client_id", client_id),
                    ("client_secret", client_secret),
                    ("refresh_token", refresh),
                ],
            )
            .await?;
        Ok(Some(Credential::OauthApp {
            client_id: client_id.clone(),
            client_secret: client_secret.clone(),
            grant: Some(renewed),
        }))
    }

    /// Decision 4: the token signs in and sees at least one repository.
    async fn verify_link(&self, _account: AccountId, cx: &SourceCx) -> Result<LinkProof, OneError> {
        let base = self.instance(cx)?;
        let host = url::Url::parse(&base)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default();
        // The instance's SSH host key, for clones with deploy keys (decision 13): a full line.
        let host_key = match cx.host_key.as_deref() {
            None => None,
            Some(line) => Some(HostKey::from_openssh(line).ok_or_else(|| {
                OneError::invalid(
                    "invalid-host-key: give the instance's SSH host key as in known_hosts (ssh-ed25519 AAAA…)",
                )
            })?),
        };
        if Self::token(cx)?.is_empty() {
            return Ok(LinkProof {
                label: format!("public repositories on {host}"),
                external_ref: None,
                login: None,
                host_key,
            });
        }
        let me = self
            .get(cx, "/user", &[])
            .await?
            .ok_or_else(|| OneError::forbidden("the token does not sign in"))?;
        let login = text(&me, "/login").or_else(|| text(&me, "/username"));
        let sees = self
            .get(cx, "/user/repos", &[("limit", "1")])
            .await?
            .is_some_and(|list| list.as_array().is_some_and(|l| !l.is_empty()));
        if !sees {
            return Err(OneError::forbidden("the token sees no repository"));
        }
        Ok(LinkProof {
            label: format!("{} on {host}", login.clone().unwrap_or_default()),
            external_ref: None,
            login,
            host_key,
        })
    }

    /// Decision 13: a read-only deploy key on the repository, when its clones can go over SSH
    /// to a server whose host key is known (otherwise "not supported": clones stay on the
    /// connection's token). Needs admin rights on the repository.
    async fn add_deploy_key(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        public_key: &str,
        read_only: bool,
    ) -> Result<KeyRef, OneError> {
        if self.ssh_target(cx, repo).await?.is_none() {
            return Err(ever_one_vcs_api::unsupported(
                "gitea",
                "add_deploy_key (no SSH host key is known for this instance: link it with its `host_key`)",
            ));
        }
        let title = format!("ever-one {}", cx.connection);
        let body = json!({ "title": title, "key": public_key, "read_only": read_only });
        let path = format!("{}/keys", repo_path(repo));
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
        let Some(id) = key.external_id.as_deref() else {
            return Ok(());
        };
        let path = format!("{}/keys/{}", repo_path(repo), seg(id));
        let (status, _) = self.call(cx, Method::DELETE, &path, &[], None).await?;
        match status {
            200 | 204 | 404 => Ok(()),
            403 => Err(OneError::forbidden(
                "removing a deploy key needs admin rights on the repository",
            )),
            s => Err(upstream(format!("{s} removing a deploy key"))),
        }
    }

    async fn source_repos(
        &self,
        cx: &SourceCx,
        query: Option<&str>,
        page: u32,
    ) -> Result<Vec<SourceRepo>, OneError> {
        if Self::token(cx)?.is_empty() {
            return Ok(Vec::new());
        }
        let page = page.max(1).to_string();
        let mut params = vec![
            ("limit", "50"),
            ("page", page.as_str()),
            ("sort", "updated"),
            ("order", "desc"),
        ];
        if let Some(q) = query {
            params.push(("q", q));
        }
        let found = self.get(cx, "/repos/search", &params).await?;
        Ok(found
            .as_ref()
            .and_then(|v| v.get("data"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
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
        let mut out = Vec::new();
        for page in 1..=PAGES_MAX {
            let page = page.to_string();
            let list = self
                .get(
                    cx,
                    &format!("{}/branches", repo_path(repo)),
                    &[("limit", "50"), ("page", page.as_str())],
                )
                .await?
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            let batch: Vec<RefInfo> = list
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| {
                    Some(RefInfo {
                        name: text(b, "/name")?,
                        sha: text(b, "/commit/id")?,
                    })
                })
                .collect();
            let full = batch.len() == 50;
            out.extend(batch);
            if !full {
                break;
            }
        }
        Ok(out)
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
                &format!("{}/tags", repo_path(repo)),
                &[("limit", "50"), ("page", page.as_str())],
            )
            .await?
            .ok_or_else(|| OneError::not_found(repo.full_name()))?;
        Ok(list
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                Some(RefInfo {
                    name: text(t, "/name")?,
                    sha: text(t, "/commit/sha")?,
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
        let prefix = format!("{under}/");
        let mut out = Vec::new();
        for page in 1..=TREE_LIMIT_MAX.div_ceil(1000) {
            let page = page.to_string();
            let Some(tree) = self
                .get(
                    cx,
                    &format!("{}/git/trees/{}", repo_path(repo), seg(&sha)),
                    &[
                        ("recursive", "true"),
                        ("per_page", "1000"),
                        ("page", page.as_str()),
                    ],
                )
                .await?
            else {
                break;
            };
            let entries = tree.get("tree").and_then(Value::as_array);
            let listed = entries.map_or(0, Vec::len);
            out.extend(entries.into_iter().flatten().filter_map(|e| {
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
            }));
            let more = tree.get("truncated").and_then(Value::as_bool) == Some(true);
            if !more || listed == 0 || out.len() >= limit {
                break;
            }
        }
        out.truncate(limit);
        Ok(out)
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
        let file = seg(path.trim_matches('/'));
        let Some(meta) = self
            .get(
                cx,
                &format!("{}/contents/{file}", repo_path(repo)),
                &[("ref", sha.as_str())],
            )
            .await?
        else {
            return Ok(None);
        };
        if meta.get("type").and_then(Value::as_str) != Some("file") {
            return Ok(None);
        }
        let size = meta.get("size").and_then(Value::as_u64).unwrap_or(0);
        if size > max_bytes {
            return Err(ever_one_vcs_api::too_large(Some(size), max_bytes));
        }
        if let Some(content) = meta.get("content").and_then(Value::as_str) {
            let packed: String = content.chars().filter(|c| !c.is_whitespace()).collect();
            return STANDARD.decode(packed).map(Some).map_err(upstream);
        }
        // A large file's content is left out of the listing: the raw endpoint has the bytes.
        let (status, bytes) = self
            .raw(
                cx,
                Method::GET,
                &format!("{}/raw/{file}", repo_path(repo)),
                &[("ref", sha.as_str())],
                None,
            )
            .await?;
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
        let path = format!("{}/git/commits/{}", repo_path(repo), seg(sha));
        let Some(c) = self
            .get(cx, &path, &[("stat", "false"), ("files", "false")])
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(CommitInfo {
            sha: text(&c, "/sha").unwrap_or_else(|| sha.to_owned()),
            message: text(&c, "/commit/message").unwrap_or_default(),
            author_name: text(&c, "/commit/author/name"),
            authored_at: text(&c, "/commit/author/date")
                .and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok()),
            url: text(&c, "/html_url"),
        }))
    }

    /// The files of the commits between two commits; `None` when the instance lists none (an
    /// older version), which the caller reads as "everything may have changed".
    async fn compare(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        let path = format!("{}/compare/{}...{}", repo_path(repo), seg(base), seg(head));
        let Some(compared) = self.get(cx, &path, &[]).await? else {
            return Ok(None);
        };
        let Some(commits) = compared.get("commits").and_then(Value::as_array) else {
            return Ok(None);
        };
        let mut out = ChangedFiles::default();
        for commit in commits {
            let Some(files) = commit.get("files").and_then(Value::as_array) else {
                return Ok(None);
            };
            for f in files {
                let Some(name) = text(f, "/filename") else {
                    continue;
                };
                let list = match f.get("status").and_then(Value::as_str) {
                    Some("added") => &mut out.added,
                    Some("removed" | "deleted") => &mut out.removed,
                    _ => &mut out.modified,
                };
                if !list.contains(&name) {
                    list.push(name);
                }
            }
        }
        // A file added and then removed in the range (or the reverse) is in both lists; a file
        // added and later modified is only added.
        out.modified.retain(|f| !out.added.contains(f));
        Ok(Some(out))
    }

    /// The connection's token over HTTPS (Gitea cannot narrow it); a public repository needs
    /// none. `internal_url` is where builders on a private network clone from.
    async fn clone_credential(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        ttl: time::Duration,
    ) -> Result<CloneCredential, OneError> {
        // The repository's own deploy key, over SSH to the server whose key is known (decision 13).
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
        let base = match cx.internal_url.as_deref() {
            Some(internal) => internal.trim_end_matches('/').to_owned(),
            None => self.instance(cx)?,
        };
        let token = Self::token(cx)?;
        let auth = if token.is_empty() {
            CloneAuth::None
        } else {
            let user = match &cx.credential {
                Credential::Token { user: Some(u), .. } => u.as_str(),
                _ => "oauth2",
            };
            CloneAuth::Header {
                name: "Authorization".into(),
                value: format!("Basic {}", STANDARD.encode(format!("{user}:{token}"))),
            }
        };
        Ok(CloneCredential {
            url: format!("{base}/{}/{}.git", repo.owner, repo.repo),
            repository: repo.full_name(),
            read_only: true,
            expires_at: (auth != CloneAuth::None)
                .then(|| OffsetDateTime::now_utc() + ttl.min(CLONE_TTL_MAX)),
            narrowed: auth == CloneAuth::None,
            auth,
            submodules: Vec::new(),
        })
    }

    /// The connection's token opens what it opens: submodules on the same instance ride along.
    async fn clone_credential_with(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        submodules: &[RepoRef],
        ttl: time::Duration,
    ) -> Result<CloneCredential, OneError> {
        // A deploy key opens its one repository: private submodules need the connection's token.
        let mut lease = if !submodules.is_empty()
            && matches!(cx.repo_credential, Some(Credential::SshKey { .. }))
        {
            let mut token_cx = cx.clone();
            token_cx.repo_credential = None;
            self.clone_credential(&token_cx, repo, ttl).await?
        } else {
            self.clone_credential(cx, repo, ttl).await?
        };
        lease.submodules = submodules.iter().map(RepoRef::full_name).collect();
        Ok(lease)
    }

    async fn pull_request(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<PullRequestInfo>, OneError> {
        let Some(pr) = self
            .get(cx, &format!("{}/pulls/{number}", repo_path(repo)), &[])
            .await?
        else {
            return Ok(None);
        };
        let merged = pr.get("merged").and_then(Value::as_bool).unwrap_or(false);
        let from_fork = match (pr.pointer("/head/repo/id"), pr.pointer("/base/repo/id")) {
            (Some(head), Some(base)) => head != base,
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
            head_repo: text(&pr, "/head/repo/full_name").unwrap_or_default(),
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

    async fn set_commit_status(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        sha: &str,
        status: &CommitStatus,
    ) -> Result<(), OneError> {
        if !is_commit_id(sha) {
            return Err(OneError::not_found(format!("commit {sha}")));
        }
        // Gitea's states are the contract's four names (it adds `warning`, which is not used).
        let body = json!({
            "state": status.state.as_str(),
            "target_url": status.target_url,
            "description": status.description,
            "context": status.context,
        });
        let path = format!("{}/statuses/{sha}", repo_path(repo));
        let (code, _) = self.call(cx, Method::POST, &path, &[], Some(&body)).await?;
        match code {
            200 | 201 => Ok(()),
            404 => Err(OneError::not_found(format!(
                "{} (commit {sha})",
                repo.full_name()
            ))),
            403 => Err(OneError::forbidden(
                "setting a commit status needs write access to the repository",
            )),
            s => Err(upstream(format!("{s} setting the commit status"))),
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
        let body = with_marker(marker, body);
        let comments = format!("{}/issues/{number}/comments", repo_path(repo));
        // Every comment on the pull request, oldest first.
        let mut all: Vec<(u64, String)> = Vec::new();
        for page in 1..=PAGES_MAX {
            let page = page.to_string();
            let (code, list) = self
                .call(
                    cx,
                    Method::GET,
                    &comments,
                    &[("limit", "50"), ("page", page.as_str())],
                    None,
                )
                .await?;
            match code {
                200 => {}
                404 => {
                    return Err(OneError::not_found(format!(
                        "{} (pull request #{number})",
                        repo.full_name()
                    )));
                }
                403 => {
                    return Err(OneError::forbidden(
                        "reading pull request comments needs access to the repository",
                    ));
                }
                s => return Err(upstream(format!("{s} listing comments"))),
            }
            let items = list.as_array().map_or(&[][..], Vec::as_slice);
            all.extend(items.iter().filter_map(|c| {
                Some((
                    c.get("id").and_then(Value::as_u64)?,
                    text(c, "/body").unwrap_or_default(),
                ))
            }));
            if items.len() < 50 {
                break;
            }
        }
        let known = known.and_then(|k| k.parse::<u64>().ok());
        let found = known
            .filter(|k| all.iter().any(|(id, _)| id == k))
            .or_else(|| {
                all.iter()
                    .rev()
                    .find(|(_, text)| !marker.is_empty() && text.contains(marker))
                    .map(|(id, _)| *id)
            });
        let payload = json!({ "body": body });
        if let Some(id) = found {
            let path = format!("{}/issues/comments/{id}", repo_path(repo));
            let (code, _) = self
                .call(cx, Method::PATCH, &path, &[], Some(&payload))
                .await?;
            match code {
                200 => return Ok(id.to_string()),
                // Deleted since it was listed: write a new one.
                404 => {}
                403 => {
                    return Err(OneError::forbidden(
                        "editing a comment needs write access to the repository",
                    ));
                }
                s => return Err(upstream(format!("{s} editing the comment"))),
            }
        }
        let (code, made) = self
            .call(cx, Method::POST, &comments, &[], Some(&payload))
            .await?;
        match code {
            200 | 201 => made
                .get("id")
                .and_then(Value::as_u64)
                .map(|id| id.to_string())
                .ok_or_else(|| upstream("the instance did not answer the comment's id")),
            404 => Err(OneError::not_found(format!(
                "{} (pull request #{number})",
                repo.full_name()
            ))),
            403 => Err(OneError::forbidden(
                "commenting needs write access to the repository",
            )),
            s => Err(upstream(format!("{s} adding the comment"))),
        }
    }

    async fn author_permission(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        login: &str,
    ) -> Result<RepoPermission, OneError> {
        if Self::token(cx)?.is_empty() || login.is_empty() {
            return Ok(RepoPermission::Unknown);
        }
        let path = format!(
            "{}/collaborators/{}/permission",
            repo_path(repo),
            seg(login)
        );
        let (status, v) = self.call(cx, Method::GET, &path, &[], None).await?;
        Ok(match status {
            200 => match v.get("permission").and_then(Value::as_str) {
                Some("admin" | "owner") => RepoPermission::Admin,
                Some("write") => RepoPermission::Write,
                Some("read") => RepoPermission::Read,
                Some("none") => RepoPermission::None,
                _ => RepoPermission::Unknown,
            },
            404 => RepoPermission::None,
            // Asking needs admin rights on some versions: the answer is then not known.
            _ => RepoPermission::Unknown,
        })
    }

    /// Creates the repository webhook (type `gitea`, which Forgejo accepts too) with the caller's
    /// secret, or updates the one already pointing here.
    async fn install_webhook(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        hook: &HookSpec,
    ) -> Result<HookRef, OneError> {
        let hooks = format!("{}/hooks", repo_path(repo));
        let url = self.hook_url(&hook.id);
        let mut events = Vec::new();
        if hook.events.contains(&HookEvent::Push) || hook.events.contains(&HookEvent::Tag) {
            events.push("push");
        }
        if hook.events.contains(&HookEvent::PullRequest) {
            events.extend([
                "pull_request",
                "pull_request_sync",
                "pull_request_label",
                // `/ever …` comments on pull requests (spec H12).
                "pull_request_comment",
            ]);
        }
        let config = json!({ "url": url, "content_type": "json", "secret": hook.secret });
        let (status, list) = self.call(cx, Method::GET, &hooks, &[], None).await?;
        let existing = match status {
            200 => list
                .as_array()
                .into_iter()
                .flatten()
                .find(|h| text(h, "/config/url").as_deref() == Some(url.as_str()))
                .and_then(|h| h.get("id").and_then(Value::as_i64)),
            403 => {
                return Err(OneError::forbidden(
                    "adding a webhook needs admin access to the repository",
                ));
            }
            404 => return Err(OneError::not_found(repo.full_name())),
            s => return Err(upstream(format!("{s} listing webhooks"))),
        };
        let (status, made) = if let Some(id) = existing {
            let body = json!({ "active": true, "events": events, "config": config });
            self.call(
                cx,
                Method::PATCH,
                &format!("{hooks}/{id}"),
                &[],
                Some(&body),
            )
            .await?
        } else {
            let body = json!({ "type": "gitea", "active": true, "events": events,
                               "config": config });
            self.call(cx, Method::POST, &hooks, &[], Some(&body))
                .await?
        };
        match status {
            200 | 201 => Ok(HookRef {
                external_id: made.get("id").map(ToString::to_string).unwrap_or_default(),
                url,
            }),
            403 => Err(OneError::forbidden(
                "adding a webhook needs admin access to the repository",
            )),
            s => Err(upstream(format!("{s} adding the webhook"))),
        }
    }

    async fn remove_webhook(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        hook: &HookRef,
    ) -> Result<(), OneError> {
        let path = format!("{}/hooks/{}", repo_path(repo), seg(&hook.external_id));
        let (status, _) = self.call(cx, Method::DELETE, &path, &[], None).await?;
        match status {
            200..=299 | 404 => Ok(()),
            403 => Err(OneError::forbidden(
                "removing a webhook needs admin access to the repository",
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

/// A verified delivery → `vcs.push`, `vcs.tag` or `vcs.pull_request` for the hook's workspace
/// (an unknown hook or a bad signature 401 alike, anything else 200, a failure 500 → retried).
async fn hook(
    State(state): State<Hooks>,
    Path(hook_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, &'static str) {
    match receive(&state, &hook_id, &headers, &body).await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::warn!(error = %e, "gitea hook failed; the host will retry");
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
    let header = |names: &[&str]| -> String {
        names
            .iter()
            .find_map(|n| headers.get(*n).and_then(|v| v.to_str().ok()))
            .unwrap_or_default()
            .to_owned()
    };
    // An unknown hook and a wrong signature answer alike: which repositories are bound never
    // leaks.
    let Some(installed) = state.hooks.find("gitea", hook_id).await? else {
        return Ok((StatusCode::UNAUTHORIZED, "bad signature"));
    };
    let signature = header(&["x-gitea-signature", "x-forgejo-signature"]);
    let verified = !signature.is_empty()
        && ever_one_crypto::hmac_sha256_verify(installed.secret.as_bytes(), body, &signature);
    state.hooks.delivered("gitea", hook_id, verified).await?;
    if !verified {
        return Ok((StatusCode::UNAUTHORIZED, "bad signature"));
    }
    let Ok(event) = serde_json::from_slice::<Value>(body) else {
        return Ok((StatusCode::BAD_REQUEST, "not JSON"));
    };
    // The hook was installed on one repository: another repository's events are not its.
    if let Some(expected) = &installed.repo_external_id
        && event
            .pointer("/repository/id")
            .map(ToString::to_string)
            .as_ref()
            != Some(expected)
    {
        return Ok((StatusCode::OK, "not this hook's repository"));
    }
    let delivery = header(&["x-gitea-delivery", "x-forgejo-delivery"]);
    let meta = events::Meta {
        installation: format!("hook:{hook_id}"),
        workspace: installed.workspace,
        delivery: &delivery,
    };
    let kind = header(&["x-gitea-event", "x-forgejo-event"]);
    let (event_type, data, answer) = match kind.as_str() {
        "push" => match events::push_of(&event, &meta) {
            Some((push, details, tag)) => (
                if tag { TAG_EVENT } else { PUSH_EVENT },
                ever_one_vcs_api::source::push_payload(&push, &details)?,
                if tag { "tag accepted" } else { "push accepted" },
            ),
            None => return Ok((StatusCode::OK, "not a branch or tag push")),
        },
        "pull_request_comment" | "issue_comment" => match events::comment_of(&event, &meta) {
            Some(pr) => (
                PULL_REQUEST_EVENT,
                serde_json::to_value(&pr).map_err(OneError::internal)?,
                "comment accepted",
            ),
            None => return Ok((StatusCode::OK, "comment ignored")),
        },
        "pull_request" | "pull_request_sync" | "pull_request_label" => {
            match events::pull_request_of(&event, &meta) {
                Some(pr) => (
                    PULL_REQUEST_EVENT,
                    serde_json::to_value(&pr).map_err(OneError::internal)?,
                    "pull request accepted",
                ),
                None => return Ok((StatusCode::OK, "pull request action ignored")),
            }
        }
        _ => return Ok((StatusCode::OK, "ignored")),
    };
    let mut tx = state.pool.begin().await.map_err(pg)?;
    if !delivery.is_empty() {
        let fresh = sqlx::query(
            "INSERT INTO p_vcs_gitea.deliveries (delivery_id) VALUES ($1) ON CONFLICT DO NOTHING",
        )
        .bind(format!("{hook_id}:{delivery}"))
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected()
            == 1;
        if !fresh {
            return Ok((StatusCode::OK, "already received"));
        }
    }
    OutboxWriter::append(&mut tx, &PendingEvent::new("vcs:gitea", event_type, data))
        .await
        .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    // Deliveries only matter within the host's retry window (decision 19: 7 days).
    let _ = sqlx::query(
        "DELETE FROM p_vcs_gitea.deliveries WHERE delivery_id IN (
             SELECT delivery_id FROM p_vcs_gitea.deliveries
              WHERE received_at < now() - interval '7 days' LIMIT 100)",
    )
    .execute(&state.pool)
    .await;
    Ok((StatusCode::OK, answer))
}

// ── the plugin ──────────────────────────────────────────────────────────────

/// The plugin.
#[derive(Default)]
pub struct GiteaPlugin {
    hooks: OnceLock<Hooks>,
}

impl GiteaPlugin {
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

fn default_url(config: &Value) -> PluginResult<Option<String>> {
    match config {
        Value::Null => Ok(None),
        Value::Object(map) if map.keys().all(|k| k == "url") => Ok(map
            .get("url")
            .and_then(Value::as_str)
            .map(|u| u.trim_end_matches('/').to_owned())),
        _ => Err(PluginError::config(
            MANIFEST.id,
            "the Gitea plugin takes `url` (a default instance) and nothing else",
        )),
    }
}

#[async_trait]
impl Plugin for GiteaPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_vcs_gitea",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        default_url(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let public_url = r
            .get::<PublicUrl>()
            .unwrap_or_else(|| PublicUrl("http://localhost:8970".into()));
        let loopback = is_loopback(&public_url.0);
        let allow_private =
            ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_SOURCES_ALLOW_PRIVATE")
                .is_ok_and(|v| v == "1");
        let provider = Gitea::new(
            loopback,
            allow_private,
            default_url(cx.config())?,
            public_url,
        )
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

impl HttpSurface for GiteaPlugin {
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
                .route("/v1/hooks/gitea/{hook}", post(hook))
                .with_state(state),
        )
    }
}

#[cfg(test)]
mod tests {
    /// The installation's own rule of "this machine"
    /// (`PublicUrl::is_loopback`). A user name in front of the host is not loopback; any `127/8`
    /// address and a `.localhost` name are.
    #[test]
    fn a_loopback_installation_is_recognised() {
        assert!(super::is_loopback("http://localhost:8970"));
        assert!(super::is_loopback("http://127.0.0.2:3000"));
        assert!(super::is_loopback("http://one.localhost:8970"));
        assert!(!super::is_loopback("https://gitea.example.com"));
        assert!(!super::is_loopback("http://admin@localhost:8970"));
        assert!(!super::is_loopback("http://localhost:80@evil.example.com"));
        assert!(!super::is_loopback("not a url"));
    }
}
