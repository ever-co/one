//! `vcs-github` — GitHub as a [`VcsProvider`] (spec 001 D15: GitHub App, OAuth App as the
//! fallback).
//!
//! **As the person** (R56): `GET /v1/vcs-github/connect` runs the user-to-server OAuth flow (PKCE)
//! against the GitHub App's client id (or an OAuth App's, as the fallback). The access token — and
//! the refresh token when the App issues expiring tokens — is stored **sealed**, bound to the
//! account, and refreshed transparently. Repos and registry commits are made with it.
//!
//! **As the watch** (R50–R57): with the App id + private key configured, HEAD and diffs are read
//! with short-lived installation tokens (contents: read). `POST /v1/vcs-github/webhooks` verifies
//! `X-Hub-Signature-256` over the raw body, de-duplicates on `X-GitHub-Delivery`, and appends
//! `vcs.push` / `vcs.installation` to the outbox: 400 unverifiable, 200 for ack / ping /
//! not-configured, 500 when the append fails so GitHub retries (R53).
//!
//! Config (or env): `client_id` / `ONE_GITHUB_CLIENT_ID`, `client_secret` /
//! `ONE_GITHUB_CLIENT_SECRET`, `app_id` / `ONE_GITHUB_APP_ID`, `private_key` /
//! `ONE_GITHUB_APP_PRIVATE_KEY` (PEM, PKCS#1 or PKCS#8), `webhook_secret` /
//! `ONE_GITHUB_WEBHOOK_SECRET`, `app_slug` / `ONE_GITHUB_APP_SLUG`, `api_base`, `web_base`.
//! Without a client id the plugin is dormant unless the operator explicitly enables
//! `public_read` for anonymous source inspection on github.com.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod api;
mod change;
mod events;
mod feedback;
mod source;
#[cfg(test)]
#[allow(
    clippy::result_large_err,
    reason = "a stand-in's refusals are whole responses; it is test support"
)]
mod standin;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::header::{LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ever_one_core::{AccountId, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal, HttpSurface, PublicUrl, SignedIn};
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration,
};
use ever_one_vcs_api::{
    ChangedFiles, CommitState, CommitStatus, FileAt, HostAccount, INSTALLATION_EVENT,
    InstallationChange, Owner, PUSH_EVENT, RepoRef, RepoSummary, SourceHooks, UserGrant, UserLink,
    VcsProvider, VcsProviders,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::{Duration, OffsetDateTime};

use crate::api::Api;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("vcs-github"),
    name: "GitHub",
    version: "0.1.0",
    description: "GitHub repos as the person (App user tokens, sealed) and the data-repo watch.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::HttpOutbound,
        Capability::SecretsRead,
        Capability::VcsWrite,
        Capability::JobsEnqueue,
    ],
    permissions: &[],
    outbound_hosts: &["github.com", "api.github.com"],
    env: &[
        "ONE_GITHUB_CLIENT_ID",
        "ONE_GITHUB_CLIENT_SECRET",
        "ONE_GITHUB_APP_ID",
        "ONE_GITHUB_APP_PRIVATE_KEY",
        "ONE_GITHUB_WEBHOOK_SECRET",
        "ONE_GITHUB_APP_SLUG",
        "ONE_SOURCES_ALLOW_PRIVATE",
    ],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_020_140_000,
    name: "connections",
    sql: include_str!("../migrations/20261020140000_connections.sql"),
}];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    public_read: bool,
    client_id: Option<String>,
    client_secret: Option<String>,
    app_id: Option<String>,
    private_key: Option<String>,
    webhook_secret: Option<String>,
    app_slug: Option<String>,
    api_base: Option<String>,
    web_base: Option<String>,
}

fn env_or(value: Option<String>, key: &str) -> Option<String> {
    value
        .or_else(|| ever_one_plugin_api::env::var(&crate::MANIFEST, key).ok())
        .filter(|v| !v.trim().is_empty())
}

fn settings(config: &Value) -> PluginResult<Settings> {
    let s: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if s.public_read
        && (s.api_base.is_some()
            || s.web_base.is_some()
            || s.client_id.is_some()
            || s.client_secret.is_some()
            || s.app_id.is_some()
            || s.private_key.is_some()
            || s.app_slug.is_some()
            || s.webhook_secret.is_some())
    {
        return Err(PluginError::config(
            MANIFEST.id,
            "public_read cannot be combined with GitHub connection settings",
        ));
    }
    if s.public_read {
        return Ok(s);
    }
    Ok(Settings {
        public_read: false,
        client_id: env_or(s.client_id, "ONE_GITHUB_CLIENT_ID"),
        client_secret: env_or(s.client_secret, "ONE_GITHUB_CLIENT_SECRET"),
        app_id: env_or(s.app_id, "ONE_GITHUB_APP_ID"),
        private_key: env_or(s.private_key, "ONE_GITHUB_APP_PRIVATE_KEY"),
        webhook_secret: env_or(s.webhook_secret, "ONE_GITHUB_WEBHOOK_SECRET"),
        app_slug: env_or(s.app_slug, "ONE_GITHUB_APP_SLUG"),
        api_base: s.api_base,
        web_base: s.web_base,
    })
}

struct Inner {
    pool: PgPool,
    sealer: Arc<Sealer>,
    api: Api,
    web_base: String,
    client_id: String,
    client_secret: String,
    app: Option<(String, String)>,
    webhook_secret: Option<String>,
    app_slug: Option<String>,
    public_url: PublicUrl,
    /// Whether `public_url` names this machine ([`on_loopback`]), decided once when the provider
    /// is built.
    loopback: bool,
    /// Installation tokens by installation id, with expiry.
    install_tokens: Mutex<HashMap<String, (String, OffsetDateTime)>>,
    /// One refresh per account at a time in this process.
    refreshing: RefreshLocks,
    /// At most [`REFRESH_SLOTS`] refreshes at once in this process.
    refresh_slots: tokio::sync::Semaphore,
    /// Where a workspace App's webhooks are verified (spec 029 / H08 decision 7).
    hooks: SourceHooks,
    /// For the addresses a workspace gives (a GitHub Enterprise Server's), under the public
    /// address rules; the instance's own hosts go through `api`.
    public_http: reqwest::Client,
}

/// Refreshes in flight at once in one process. Each holds one pooled database connection (the
/// account's advisory lock) across its two GitHub calls, so a slow GitHub ties up at most this
/// many connections, never the shared pool every team's requests use.
const REFRESH_SLOTS: usize = 4;
/// How long a caller waits for its turn to refresh before giving up (GitHub is slow or down).
const REFRESH_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long a refresh waits for another replica's refresh of the same account (a `lock_timeout`).
const REFRESH_LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '5s'";

/// One refresh per account at a time in this process: whoever waits for it holds no database
/// connection. Only refreshes in flight are kept, so the map never grows with accounts.
#[derive(Default)]
struct RefreshLocks(Mutex<HashMap<AccountId, Arc<tokio::sync::Mutex<()>>>>);

impl RefreshLocks {
    /// The account's lock (the same one for every caller while anyone holds or waits for it).
    fn of(&self, account: AccountId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(locks.entry(account).or_default())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

/// A refresh that could not get its turn in time: GitHub is slow, or another refresh of the same
/// account is still running. Callers read it as the host being unavailable, and retry later.
fn refresh_busy() -> OneError {
    OneError::Upstream {
        service: "github".into(),
        message: "a GitHub token refresh is still running; try again shortly".into(),
    }
}

/// What the stored row says, read without keeping a connection.
enum Read {
    /// Nothing to refresh: not connected, lapsed with nothing to renew it, or usable as is.
    Done(Option<Connection>),
    /// Stale, with a refresh token to renew it.
    Stale,
}

/// The provider (shared by the plugin's routes and the registry).
#[derive(Clone)]
pub struct GitHub(Arc<Inner>);

/// The plugin.
#[derive(Default)]
pub struct GitHubPlugin {
    provider: OnceLock<Option<GitHub>>,
}

impl GitHubPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The provider this plugin started (`None` before `init`, or dormant). For the live tier
    /// (rule R144), which starts the plugin on its own to reach [`GitHub::watch_token_of`].
    #[doc(hidden)]
    #[cfg(feature = "live-tests")]
    #[must_use]
    pub fn provider(&self) -> Option<GitHub> {
        self.provider.get().cloned().flatten()
    }
}

#[async_trait]
impl Plugin for GitHubPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// The connect flow's OAuth round trip (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::OAuthStates]
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[
            ever_one_plugin_api::SealedColumn {
                table: "p_vcs_github.connections",
                column: "access_token",
                key: &["account_id"],
                aad: "vcs-github:access:{account_id}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_vcs_github.connections",
                column: "refresh_token",
                key: &["account_id"],
                aad: "vcs-github:refresh:{account_id}",
                seals_plain: false,
            },
        ]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_vcs_github",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s = settings(cx.config())?;
        if s.public_read {
            let http = ever_one_outbound::builder(&MANIFEST, std::iter::empty::<&String>())
                .user_agent(concat!("ever-one/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
            cx.resources()
                .require::<VcsProviders>(MANIFEST.id)?
                .register(Arc::new(source::Public::new(http)));
            let _ = self.provider.set(None);
            return Ok(());
        }
        let (Some(client_id), Some(client_secret)) = (s.client_id, s.client_secret) else {
            tracing::info!("vcs-github: no client id/secret; dormant");
            let _ = self.provider.set(None);
            return Ok(());
        };
        let r = cx.resources();
        // R14: only the hosts the manifest declares, and a configured GitHub Enterprise.
        let http =
            ever_one_outbound::builder(&MANIFEST, s.api_base.iter().chain(s.web_base.iter()))
                .user_agent(concat!("ever-one/", env!("CARGO_PKG_VERSION")))
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let app = match (s.app_id, s.private_key) {
            (Some(id), Some(key)) => {
                // Fail at boot, not on the first push, when the key is unusable.
                ever_one_crypto::rs256_jwt(&key, &json!({ "iss": id, "iat": 0, "exp": 1 }))
                    .map_err(|e| PluginError::config(MANIFEST.id, format!("private_key: {e}")))?;
                Some((id, key))
            }
            _ => None,
        };
        let public_url = r
            .get::<PublicUrl>()
            .unwrap_or_else(|| PublicUrl("http://localhost:8970".into()));
        let provider = GitHub(Arc::new(Inner {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            api: Api {
                http,
                base: s
                    .api_base
                    .unwrap_or_else(|| "https://api.github.com".into())
                    .trim_end_matches('/')
                    .to_owned(),
            },
            web_base: s
                .web_base
                .unwrap_or_else(|| "https://github.com".into())
                .trim_end_matches('/')
                .to_owned(),
            client_id,
            client_secret,
            app,
            webhook_secret: s.webhook_secret,
            app_slug: s.app_slug,
            loopback: on_loopback(&public_url),
            public_url,
            install_tokens: Mutex::new(HashMap::new()),
            refreshing: RefreshLocks::default(),
            refresh_slots: tokio::sync::Semaphore::new(REFRESH_SLOTS),
            hooks: r.get::<SourceHooks>().unwrap_or_default(),
            public_http: ever_one_outbound::public::client(
                ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_SOURCES_ALLOW_PRIVATE")
                    .is_ok_and(|v| v == "1"),
                std::time::Duration::from_secs(20),
            )
            .map_err(|e| PluginError::init(MANIFEST.id, e))?,
        }));
        r.require::<VcsProviders>(MANIFEST.id)?
            .register(Arc::new(provider.clone()));
        let _ = self.provider.set(Some(provider));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for GitHubPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(Some(gh)) = self.provider.get().cloned() else {
            return Router::new().route("/status", get(dormant_status));
        };
        Router::new()
            .route("/status", get(status))
            .route("/connect", get(connect))
            .route("/callback", get(callback))
            .route("/connection", delete(disconnect))
            .route("/owners", get(owners))
            .route("/repos", get(repos))
            .route("/branches", get(branches))
            .route("/webhooks", post(webhook))
            .with_state(gh)
    }

    /// The App's webhook at the platform's hook path, and at the alias `/api/webhooks/data-repo`
    /// so an existing App is repointed in place with its existing secret (R53, R140).
    fn root_router(&self) -> Option<Router> {
        let Some(Some(gh)) = self.provider.get().cloned() else {
            return None;
        };
        Some(
            Router::new()
                .route("/v1/hooks/github", post(webhook))
                .route("/v1/hooks/github/{app}", post(app_webhook))
                .route("/api/webhooks/data-repo", post(webhook))
                .with_state(gh),
        )
    }
}

// ── connections (sealed tokens) ─────────────────────────────────────────────

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// Postgres gave up waiting for a lock (`lock_timeout`, SQLSTATE 55P03).
fn lock_not_available(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code == "55P03")
}

fn aad(account: AccountId, which: &str) -> String {
    format!("vcs-github:{which}:{account}")
}

/// A connection row as stored (tokens sealed).
struct Stored {
    login: String,
    access: String,
    refresh: Option<String>,
    expires_at: Option<OffsetDateTime>,
}

/// A usable connection: the login, the opened access token and its expiry.
struct Connection {
    login: String,
    token: String,
    expires_at: Option<OffsetDateTime>,
}

impl Connection {
    fn grant(self) -> UserGrant {
        UserGrant {
            token: self.token,
            login: Some(self.login).filter(|l| !l.is_empty()),
            expires_at: self.expires_at,
        }
    }
}

/// Whether a token expiring at `expires_at` is still good for `min_valid` from `now` (a token
/// that never expires always is).
fn usable(expires_at: Option<OffsetDateTime>, now: OffsetDateTime, min_valid: Duration) -> bool {
    expires_at.is_none_or(|e| e > now + min_valid)
}

#[derive(Debug, Deserialize)]
struct TokenGrant {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    refresh_token_expires_in: Option<i64>,
    error: Option<String>,
    error_description: Option<String>,
}

impl GitHub {
    async fn grant(&self, form: &[(&str, &str)]) -> Result<TokenGrant, OneError> {
        let response = self
            .0
            .api
            .http
            .post(format!("{}/login/oauth/access_token", self.0.web_base))
            .header("accept", "application/json")
            .form(form)
            .send()
            .await
            .map_err(|e| OneError::Upstream {
                service: "github".into(),
                message: e.to_string(),
            })?;
        let grant: TokenGrant = response.json().await.map_err(|e| OneError::Upstream {
            service: "github".into(),
            message: e.to_string(),
        })?;
        if let Some(error) = &grant.error {
            return Err(OneError::invalid(format!(
                "GitHub: {error} {}",
                grant.error_description.as_deref().unwrap_or_default()
            )));
        }
        Ok(grant)
    }

    /// Stores (or replaces) the person's connection, sealed, on `conn` (the refresh path passes
    /// the transaction that holds the account's refresh lock).
    async fn store(
        &self,
        conn: &mut sqlx::PgConnection,
        account: AccountId,
        grant: &TokenGrant,
        who: &HostAccount,
    ) -> Result<(), OneError> {
        let access = grant
            .access_token
            .as_deref()
            .ok_or_else(|| OneError::invalid("GitHub returned no access token"))?;
        let now = OffsetDateTime::now_utc();
        let seal = |v: &str, which: &str| {
            self.0
                .sealer
                .seal_str(v, &aad(account, which))
                .map_err(OneError::internal)
        };
        let refresh = grant
            .refresh_token
            .as_deref()
            .map(|r| seal(r, "refresh"))
            .transpose()?;
        sqlx::query(
            "INSERT INTO p_vcs_github.connections
                 (account_id, github_user_id, login, avatar_url, access_token, refresh_token,
                  expires_at, refresh_expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (account_id) DO UPDATE SET
                 github_user_id = EXCLUDED.github_user_id, login = EXCLUDED.login,
                 avatar_url = EXCLUDED.avatar_url, access_token = EXCLUDED.access_token,
                 refresh_token = COALESCE(EXCLUDED.refresh_token, p_vcs_github.connections.refresh_token),
                 expires_at = EXCLUDED.expires_at, refresh_expires_at = EXCLUDED.refresh_expires_at,
                 updated_at = now()",
        )
        .bind(account.to_string())
        .bind(&who.id)
        .bind(&who.login)
        .bind(&who.avatar_url)
        .bind(seal(access, "access")?)
        .bind(refresh)
        .bind(grant.expires_in.map(|s| now + Duration::seconds(s)))
        .bind(grant.refresh_token_expires_in.map(|s| now + Duration::seconds(s)))
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
        Ok(())
    }

    /// The person's connection, its token valid for at least `min_valid`; `None` when they have
    /// not connected, or the token lapsed with no refresh token to renew it.
    ///
    /// A stale token is refreshed once, however many ask (spec 009 decision 8): GitHub rotates
    /// refresh tokens, so a second concurrent refresh would be refused (`bad_refresh_token`) and
    /// force the person to reconnect. In this process, callers for the same account take turns
    /// on an in-memory lock and the ones after the first find its fresh token; across replicas,
    /// a per-account advisory lock does the same. Waiting holds no database connection: only a
    /// refresh does, at most [`REFRESH_SLOTS`] at once, so a slow GitHub cannot drain the pool.
    async fn connection(
        &self,
        account: AccountId,
        min_valid: Duration,
    ) -> Result<Option<Connection>, OneError> {
        if let Read::Done(found) = self.read(account, min_valid).await? {
            return Ok(found);
        }
        let deadline = tokio::time::Instant::now() + REFRESH_WAIT;
        let lock = self.0.refreshing.of(account);
        let _turn = tokio::time::timeout_at(deadline, lock.lock())
            .await
            .map_err(|_| refresh_busy())?;
        // Refreshed by the caller this one waited for.
        if let Read::Done(found) = self.read(account, min_valid).await? {
            return Ok(found);
        }
        let _slot = tokio::time::timeout_at(deadline, self.0.refresh_slots.acquire())
            .await
            .map_err(|_| refresh_busy())?
            .map_err(|_| refresh_busy())?;
        self.refresh(account, min_valid).await
    }

    /// The stored row through the pool, the connection released at once.
    async fn read(&self, account: AccountId, min_valid: Duration) -> Result<Read, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        let stored = Self::stored(&mut conn, account).await?;
        drop(conn);
        match stored {
            None => Ok(Read::Done(None)),
            Some(s) if usable(s.expires_at, OffsetDateTime::now_utc(), min_valid) => {
                self.opened(account, s).map(|c| Read::Done(Some(c)))
            }
            Some(s) if s.refresh.is_none() => Ok(Read::Done(None)),
            Some(_) => Ok(Read::Stale),
        }
    }

    /// Refreshes under the account's advisory lock, re-reading the row once it is held (another
    /// replica may have refreshed meanwhile), and stores the new tokens in the same transaction.
    async fn refresh(
        &self,
        account: AccountId,
        min_valid: Duration,
    ) -> Result<Option<Connection>, OneError> {
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        // Another replica's refresh of this account is waited for briefly, not for a whole
        // GitHub round trip.
        sqlx::query(REFRESH_LOCK_TIMEOUT)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("vcs-github:refresh:{account}"))
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                if lock_not_available(&e) {
                    refresh_busy()
                } else {
                    pg(e)
                }
            })?;
        // Disconnected, or refreshed by someone else, while this one waited for the lock.
        let Some(stored) = Self::stored(&mut tx, account).await? else {
            return Ok(None);
        };
        if usable(stored.expires_at, OffsetDateTime::now_utc(), min_valid) {
            return self.opened(account, stored).map(Some);
        }
        let Some(refresh) = stored.refresh else {
            return Ok(None);
        };
        let refresh_token = self
            .0
            .sealer
            .open_str(&refresh, &aad(account, "refresh"))
            .map_err(|_| OneError::forbidden("reconnect GitHub (stored token unreadable)"))?;
        let now = OffsetDateTime::now_utc();
        let grant = self
            .grant(&[
                ("client_id", self.0.client_id.as_str()),
                ("client_secret", self.0.client_secret.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
            ])
            .await
            // The host refused the stored refresh token (`bad_refresh_token`, `invalid_grant`):
            // this person must reconnect, which is a conclusion, not an outage.
            .map_err(|e| match e {
                OneError::Invalid(why) => OneError::forbidden(format!("reconnect GitHub ({why})")),
                other => other,
            })?;
        let token = grant
            .access_token
            .clone()
            .ok_or_else(|| OneError::forbidden("GitHub refused to refresh; reconnect GitHub"))?;
        let who = self.0.api.whoami(&token).await?;
        // Disconnected (or connected again) while the host answered: the refresh must not bring the
        // old connection back. Locked only now, after the calls, so the transaction has no id
        // while it waits on them.
        let still: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM p_vcs_github.connections
              WHERE account_id = $1 AND refresh_token = $2 FOR UPDATE",
        )
        .bind(account.to_string())
        .bind(&refresh)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        if still.is_none() {
            return Ok(None);
        }
        self.store(&mut tx, account, &grant, &who).await?;
        tx.commit().await.map_err(pg)?;
        Ok(Some(Connection {
            login: who.login,
            token,
            expires_at: grant.expires_in.map(|s| now + Duration::seconds(s)),
        }))
    }

    /// The stored row, sealed.
    async fn stored(
        conn: &mut sqlx::PgConnection,
        account: AccountId,
    ) -> Result<Option<Stored>, OneError> {
        let row = sqlx::query(
            "SELECT login, access_token, refresh_token, expires_at
             FROM p_vcs_github.connections WHERE account_id = $1",
        )
        .bind(account.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
        row.map(|row| {
            Ok(Stored {
                login: row.try_get("login").map_err(pg)?,
                access: row.try_get("access_token").map_err(pg)?,
                refresh: row.try_get("refresh_token").map_err(pg)?,
                expires_at: row.try_get("expires_at").map_err(pg)?,
            })
        })
        .transpose()
    }

    /// Unseals a usable row's access token.
    fn opened(&self, account: AccountId, stored: Stored) -> Result<Connection, OneError> {
        let token = self
            .0
            .sealer
            .open_str(&stored.access, &aad(account, "access"))
            .map_err(|_| OneError::forbidden("reconnect GitHub (stored token unreadable)"))?;
        Ok(Connection {
            login: stored.login,
            token,
            expires_at: stored.expires_at,
        })
    }

    fn app_jwt(&self) -> Result<Option<String>, OneError> {
        let Some((app_id, key)) = &self.0.app else {
            return Ok(None);
        };
        let now = OffsetDateTime::now_utc().unix_timestamp();
        ever_one_crypto::rs256_jwt(
            key,
            &json!({ "iat": now - 60, "exp": now + 540, "iss": app_id }),
        )
        .map(Some)
        .map_err(OneError::internal)
    }

    /// The installation token the watch reads `repo` with, minted and narrowed exactly as every
    /// watch read mints it (R56). Only the live tier (rule R144) calls this, to prove against
    /// GitHub that the token cannot write; it is never handed out.
    ///
    /// # Errors
    /// GitHub failures, or an unusable App key.
    #[doc(hidden)]
    #[cfg(feature = "live-tests")]
    pub async fn watch_token_of(&self, repo: &RepoRef) -> Result<Option<String>, OneError> {
        self.watch_token(repo).await
    }

    async fn watch_token(&self, repo: &RepoRef) -> Result<Option<String>, OneError> {
        let Some(jwt) = self.app_jwt()? else {
            return Ok(None);
        };
        let Some(installation) = self.0.api.installation_for(&jwt, repo).await? else {
            return Ok(None);
        };
        let now = OffsetDateTime::now_utc();
        if let Some((token, until)) = self
            .0
            .install_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&installation)
            && *until > now
        {
            return Ok(Some(token.clone()));
        }
        let token = self.0.api.installation_token(&jwt, &installation).await?;
        self.0
            .install_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(installation, (token.clone(), now + Duration::minutes(50)));
        Ok(Some(token))
    }
}

/// A workspace App's web and API addresses: github.com's, or a GitHub Enterprise Server's (its
/// API at `<web>/api/v3`).
fn app_bases(web_base: Option<&str>) -> Result<(String, String), OneError> {
    let Some(web) = web_base
        .map(|w| w.trim().trim_end_matches('/'))
        .filter(|w| !w.is_empty())
    else {
        return Ok(("https://github.com".into(), "https://api.github.com".into()));
    };
    let parsed = url::Url::parse(web)
        .map_err(|_| OneError::invalid("invalid-address: `web_base` is an http(s) URL"))?;
    if !matches!(parsed.scheme(), "https" | "http") || parsed.host_str().is_none() {
        return Err(OneError::invalid(
            "invalid-address: `web_base` is an http(s) URL",
        ));
    }
    if parsed
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
    {
        return Ok(("https://github.com".into(), "https://api.github.com".into()));
    }
    Ok((web.to_owned(), format!("{web}/api/v3")))
}

/// Whether this installation answers on a loopback address (development): plain `http` to this
/// machine is allowed then. By the installation's own rule (`PublicUrl::is_loopback`): a user name
/// in front of the host is not loopback; any `127/8` address and a `.localhost` name are.
fn on_loopback(public_url: &PublicUrl) -> bool {
    public_url.is_loopback()
}

impl GitHub {
    /// Whether this installation answers on a loopback address, as decided when it was built.
    fn loopback(&self) -> bool {
        self.0.loopback
    }

    /// Whether a workspace-supplied address may be private (a loopback installation, or allowed).
    fn allows_private(&self) -> bool {
        self.loopback()
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_SOURCES_ALLOW_PRIVATE")
                .is_ok_and(|v| v == "1")
    }
}

#[cfg(test)]
impl GitHub {
    /// The provider against a stand-in API at `base` with the App key `key` (tests only): no
    /// database is reached by the connection plane, so the pool is never connected.
    pub(crate) fn for_standin(base: &str, key: String) -> Self {
        Self::for_standin_at(base, key, PublicUrl("http://localhost:8970".into()))
    }

    /// [`Self::for_standin`] on an installation whose public URL is `public_url`.
    pub(crate) fn for_standin_at(base: &str, key: String, public_url: PublicUrl) -> Self {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://standin@127.0.0.1:9/standin")
            .expect("a lazy pool");
        Self(Arc::new(Inner {
            pool,
            sealer: Arc::new(Sealer::ephemeral().expect("a sealer")),
            api: Api {
                http: reqwest::Client::new(),
                base: base.to_owned(),
            },
            web_base: "https://github.example".into(),
            client_id: "client".into(),
            client_secret: "secret".into(),
            app: Some(("1".into(), key)),
            webhook_secret: None,
            app_slug: None,
            loopback: on_loopback(&public_url),
            public_url,
            install_tokens: Mutex::new(HashMap::new()),
            refreshing: RefreshLocks::default(),
            refresh_slots: tokio::sync::Semaphore::new(REFRESH_SLOTS),
            hooks: SourceHooks::default(),
            public_http: reqwest::Client::new(),
        }))
    }
}

#[async_trait]
impl VcsProvider for GitHub {
    fn id(&self) -> &'static str {
        "github"
    }

    fn label(&self) -> &'static str {
        "GitHub"
    }

    async fn user_token(&self, account: AccountId) -> Result<Option<String>, OneError> {
        Ok(self
            .user_grant(account, Duration::minutes(5))
            .await?
            .map(|g| g.token))
    }

    async fn user_grant(
        &self,
        account: AccountId,
        min_valid: Duration,
    ) -> Result<Option<UserGrant>, OneError> {
        Ok(self
            .connection(account, min_valid)
            .await?
            .map(Connection::grant))
    }

    async fn user_link(&self, account: AccountId) -> Result<Option<UserLink>, OneError> {
        let row = sqlx::query(
            "SELECT login, expires_at,
                    refresh_token IS NOT NULL
                        AND (refresh_expires_at IS NULL OR refresh_expires_at > now()) AS renewable
               FROM p_vcs_github.connections WHERE account_id = $1",
        )
        .bind(account.to_string())
        .fetch_optional(&self.0.pool)
        .await
        .map_err(pg)?;
        row.map(|row| {
            Ok(UserLink {
                login: row.try_get("login").map_err(pg)?,
                expires_at: row.try_get("expires_at").map_err(pg)?,
                renewable: row.try_get("renewable").map_err(pg)?,
            })
        })
        .transpose()
    }

    async fn whoami(&self, token: &str) -> Result<HostAccount, OneError> {
        self.0.api.whoami(token).await
    }

    async fn owners(&self, token: &str) -> Result<Vec<Owner>, OneError> {
        self.0.api.owners(token).await
    }

    async fn repos(&self, token: &str, owner: &str) -> Result<Vec<RepoSummary>, OneError> {
        self.0.api.repos(token, owner).await
    }

    async fn repo(&self, token: &str, repo: &RepoRef) -> Result<Option<RepoSummary>, OneError> {
        self.0.api.repo(token, repo).await
    }

    async fn branches(&self, token: &str, repo: &RepoRef) -> Result<Vec<String>, OneError> {
        self.0.api.branches(token, repo).await
    }

    async fn create_repo(
        &self,
        token: &str,
        owner: &str,
        name: &str,
        private: bool,
    ) -> Result<RepoSummary, OneError> {
        self.0.api.create_repo(token, owner, name, private).await
    }

    async fn read_file(
        &self,
        token: &str,
        repo: &RepoRef,
        path: &str,
        git_ref: &str,
    ) -> Result<Option<FileAt>, OneError> {
        self.0.api.read_file(token, repo, path, git_ref).await
    }

    async fn write_file(
        &self,
        token: &str,
        repo: &RepoRef,
        path: &str,
        content: &str,
        message: &str,
        branch: &str,
        prior_sha: Option<&str>,
    ) -> Result<String, OneError> {
        self.0
            .api
            .write_file(token, repo, path, content, message, branch, prior_sha)
            .await
    }

    async fn delete_file(
        &self,
        token: &str,
        repo: &RepoRef,
        path: &str,
        message: &str,
        branch: &str,
        sha: &str,
    ) -> Result<(), OneError> {
        self.0
            .api
            .delete_file(token, repo, path, message, branch, sha)
            .await
    }

    async fn readme(&self, token: &str, repo: &RepoRef) -> Result<Option<String>, OneError> {
        self.0.api.readme(token, repo).await
    }

    async fn watch_head(
        &self,
        _workspace: WorkspaceId,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<Option<String>, OneError> {
        // The app installation serves every team watching the repo.
        match self.watch_token(repo).await? {
            Some(token) => self.0.api.head(&token, repo, branch).await,
            None => Ok(None),
        }
    }

    async fn watch_list(
        &self,
        _workspace: WorkspaceId,
        repo: &RepoRef,
        dir: &str,
        git_ref: &str,
    ) -> Result<Option<Vec<String>>, OneError> {
        match self.watch_token(repo).await? {
            Some(token) => Ok(Some(
                self.0
                    .api
                    .list_dir(&token, repo, dir, git_ref)
                    .await?
                    .unwrap_or_default(),
            )),
            None => Ok(None),
        }
    }

    async fn watch_file(
        &self,
        _workspace: WorkspaceId,
        repo: &RepoRef,
        path: &str,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        match self.watch_token(repo).await? {
            Some(token) => Ok(self
                .0
                .api
                .read_file(&token, repo, path, git_ref)
                .await?
                .map(|f| f.content)),
            None => Ok(None),
        }
    }

    async fn watch_compare(
        &self,
        _workspace: WorkspaceId,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        match self.watch_token(repo).await? {
            Some(token) => self.0.api.compare(&token, repo, base, head).await,
            None => Ok(None),
        }
    }

    fn install_url(&self) -> Option<String> {
        self.0
            .app_slug
            .as_ref()
            .map(|slug| format!("{}/apps/{slug}/installations/new", self.0.web_base))
    }

    /// Spec 029 / H08 decision 7: a workspace's own App through GitHub's manifest flow, on
    /// github.com or a GitHub Enterprise Server (its API at `<web>/api/v3`). The App asks what
    /// the platform's App holds (§7) and receives pushes, pull requests and packages.
    fn app_manifest(
        &self,
        request: &ever_one_vcs_api::AppManifestRequest,
    ) -> Result<Option<ever_one_vcs_api::AppManifestForm>, OneError> {
        let (web_base, api_base) = app_bases(request.web_base.as_deref())?;
        let mut post = url::Url::parse(&match &request.organization {
            Some(org) => format!(
                "{web_base}/organizations/{}/settings/apps/new",
                api::path_segment(org)
            ),
            None => format!("{web_base}/settings/apps/new"),
        })
        .map_err(|e| OneError::invalid(format!("invalid-address: {e}")))?;
        post.query_pairs_mut().append_pair("state", &request.state);
        let manifest = json!({
            "name": request.name,
            "url": request.public_url,
            "hook_attributes": { "url": request.hook_url, "active": true },
            "redirect_url": request.redirect_url,
            "public": false,
            "default_permissions": {
                "contents": "write",
                "metadata": "read",
                "pull_requests": "write",
                "packages": "read",
                "statuses": "write",
                "deployments": "write",
            },
            "default_events": ["push", "pull_request", "issue_comment", "registry_package"],
        });
        Ok(Some(ever_one_vcs_api::AppManifestForm {
            post_url: post.into(),
            manifest,
            web_base,
            api_base,
        }))
    }

    /// `POST <api>/app-manifests/<code>/conversions`: the App's identity and secrets, once.
    async fn convert_app_manifest(
        &self,
        api_base: &str,
        code: &str,
    ) -> Result<ever_one_vcs_api::RegisteredApp, OneError> {
        ever_one_outbound::public::check_url(api_base, self.loopback(), self.allows_private())
            .map_err(|e| OneError::invalid(format!("network-refused: {e}")))?;
        let response = self
            .0
            .public_http
            .post(format!(
                "{}/app-manifests/{}/conversions",
                api_base.trim_end_matches('/'),
                api::path_segment(code)
            ))
            .header("accept", "application/vnd.github+json")
            .header(
                "user-agent",
                concat!("ever-one/", env!("CARGO_PKG_VERSION")),
            )
            .send()
            .await
            .map_err(|e| api::upstream(e.without_url()))?;
        let status = response.status().as_u16();
        let body: Value = response
            .json()
            .await
            .map_err(|e| api::upstream(e.without_url()))?;
        match status {
            200 | 201 => {}
            404 | 422 => {
                return Err(OneError::forbidden(
                    "GitHub refused the code (it is single use and lives one hour): start again",
                ));
            }
            s => return Err(api::upstream(format!("{s} converting the App manifest"))),
        }
        let text = |pointer: &str| {
            body.pointer(pointer).and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
        };
        let need = |pointer: &str| {
            text(pointer).ok_or_else(|| api::upstream(format!("the conversion has no {pointer}")))
        };
        Ok(ever_one_vcs_api::RegisteredApp {
            app_id: need("/id")?,
            slug: need("/slug")?,
            name: need("/name")?,
            owner: text("/owner/login"),
            html_url: text("/html_url"),
            client_id: need("/client_id")?,
            client_secret: need("/client_secret")?,
            webhook_secret: need("/webhook_secret")?,
            private_key: need("/pem")?,
        })
    }

    /// Spec 029 / H08 decision 4: an installation is linked only when the person's own token
    /// lists it (`GET /user/installations`); a token must pass `whoami` and see a repository.
    async fn verify_link(
        &self,
        account: AccountId,
        cx: &ever_one_vcs_api::SourceCx,
    ) -> Result<ever_one_vcs_api::LinkProof, OneError> {
        use ever_one_vcs_api::{Credential, LinkProof};
        match &cx.credential {
            // Decision 7: an installation of the workspace's own App is proved by that App (it
            // is the workspace's: no other workspace's installation can be linked through it).
            Credential::Installation { id } if cx.app.is_some() => {
                let app = cx.app.as_ref().map_or("", |a| a.id.as_str());
                let jwt = self.jwt_for(cx)?;
                let api = self.api_for(cx);
                let found = api
                    .json(api.request(
                        reqwest::Method::GET,
                        &format!("/app/installations/{}", api::path_segment(id)),
                        &jwt,
                    ))
                    .await?;
                let owner = found
                    .as_ref()
                    .and_then(|v| v.pointer("/account/login"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        OneError::forbidden(format!("installation {id} is not one of this App's"))
                    })?;
                Ok(LinkProof {
                    label: format!("{owner} (installation {id})"),
                    external_ref: Some(format!("{app}:{id}")),
                    login: None,
                    host_key: None,
                })
            }
            Credential::Installation { id } => {
                let token = self.user_token(account).await?.ok_or_else(|| {
                    OneError::forbidden(
                        "connect your GitHub account first: linking an installation needs your own token to list it",
                    )
                })?;
                let listed = self.0.api.user_installations(&token).await?;
                let (_, owner) = listed
                    .into_iter()
                    .find(|(listed, _)| listed == id)
                    .ok_or_else(|| {
                        OneError::forbidden(format!(
                            "installation {id} is not one your GitHub account can see"
                        ))
                    })?;
                let login = self.0.api.whoami(&token).await.ok().map(|me| me.login);
                Ok(LinkProof {
                    label: format!("{owner} (installation {id})"),
                    external_ref: Some(id.clone()),
                    login,
                    host_key: None,
                })
            }
            Credential::Token { value, .. } => {
                let me = self.0.api.whoami(value).await?;
                if !self.0.api.sees_a_repo(value).await? {
                    return Err(OneError::forbidden("the token sees no repository"));
                }
                Ok(LinkProof {
                    label: me.login.clone(),
                    external_ref: None,
                    login: Some(me.login),
                    host_key: None,
                })
            }
            Credential::None => Ok(LinkProof {
                label: "public repositories".into(),
                external_ref: None,
                login: None,
                host_key: None,
            }),
            _ => Err(ever_one_vcs_api::unsupported("github", "verify_link")),
        }
    }

    async fn source_repos(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        query: Option<&str>,
        page: u32,
    ) -> Result<Vec<ever_one_vcs_api::SourceRepo>, OneError> {
        self.src_repos(cx, query, page).await
    }

    async fn repo_info(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<ever_one_vcs_api::SourceRepo>, OneError> {
        self.src_repo_info(cx, repo).await
    }

    async fn source_branches(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
    ) -> Result<Vec<ever_one_vcs_api::RefInfo>, OneError> {
        self.src_branches(cx, repo).await
    }

    async fn tags(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        page: u32,
    ) -> Result<Vec<ever_one_vcs_api::RefInfo>, OneError> {
        self.src_tags(cx, repo, page).await
    }

    async fn resolve_ref(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        self.src_resolve(cx, repo, git_ref).await
    }

    async fn list_tree(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<ever_one_vcs_api::TreeEntry>, OneError> {
        self.src_tree(cx, repo, git_ref, path, limit).await
    }

    async fn read_blob(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        self.src_blob(cx, repo, git_ref, path, max_bytes).await
    }

    async fn commit(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        sha: &str,
    ) -> Result<Option<ever_one_vcs_api::CommitInfo>, OneError> {
        self.src_commit(cx, repo, sha).await
    }

    /// With the connection's own credential, never another team's watch.
    async fn compare(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        self.src_compare(cx, repo, base, head).await
    }

    async fn clone_credential(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        ttl: Duration,
    ) -> Result<ever_one_vcs_api::CloneCredential, OneError> {
        self.src_clone(cx, repo, &[], ttl).await
    }

    async fn clone_credential_with(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        submodules: &[RepoRef],
        ttl: Duration,
    ) -> Result<ever_one_vcs_api::CloneCredential, OneError> {
        self.src_clone(cx, repo, submodules, ttl).await
    }

    async fn pull_request(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<ever_one_vcs_api::PullRequestInfo>, OneError> {
        self.src_pull(cx, repo, number).await
    }

    async fn author_permission(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        login: &str,
    ) -> Result<ever_one_vcs_api::RepoPermission, OneError> {
        self.src_permission(cx, repo, login).await
    }

    async fn create_branch(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        name: &str,
        from_sha: &str,
    ) -> Result<(), OneError> {
        self.chg_create_branch(cx, repo, name, from_sha).await
    }

    async fn commit_files(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        branch: &str,
        parent_sha: &str,
        files: &[ever_one_vcs_api::FileChange],
        message: &str,
    ) -> Result<String, OneError> {
        self.chg_commit_files(cx, repo, branch, parent_sha, files, message)
            .await
    }

    async fn open_change_request(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<ever_one_vcs_api::ChangeRequest, OneError> {
        self.chg_open(cx, repo, head, base, title, body).await
    }

    async fn change_request(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<ever_one_vcs_api::ChangeRequestState>, OneError> {
        self.chg_state(cx, repo, number).await
    }

    async fn close_change_request(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        number: u64,
        comment: &str,
    ) -> Result<(), OneError> {
        self.chg_close(cx, repo, number, comment).await
    }

    async fn merge_change_request(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<String, OneError> {
        self.chg_merge(cx, repo, number).await
    }

    async fn set_commit_status(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        sha: &str,
        status: &CommitStatus,
    ) -> Result<(), OneError> {
        self.fb_set_status(cx, repo, sha, status).await
    }

    async fn upsert_pr_comment(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        number: u64,
        marker: &str,
        body: &str,
        known: Option<&str>,
    ) -> Result<String, OneError> {
        self.fb_upsert_comment(cx, repo, number, marker, body, known)
            .await
    }

    async fn report_deployment(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        sha: &str,
        environment: &str,
        state: CommitState,
        url: Option<&str>,
    ) -> Result<(), OneError> {
        self.fb_report_deployment(cx, repo, sha, environment, state, url)
            .await
    }
}

// ── HTTP: connect / status ──────────────────────────────────────────────────

#[derive(Serialize)]
struct StatusView {
    configured: bool,
    watch: bool,
    connected: Option<Connected>,
    install_url: Option<String>,
}

#[derive(Serialize)]
struct Connected {
    login: String,
}

async fn dormant_status() -> Json<StatusView> {
    Json(StatusView {
        configured: false,
        watch: false,
        connected: None,
        install_url: None,
    })
}

/// The Git connection is a browser concern: an API key can neither read the person's private repo
/// list nor connect or disconnect GitHub, whatever its scopes.
fn browser_only(signed_in: &SignedIn) -> ApiResult<()> {
    match signed_in.principal {
        Principal::Account { .. } => Ok(()),
        // A person's Git connections stay out of reach of a team's SSO session (spec 011 T-b).
        Principal::WorkspaceSession { .. } => Err(ApiError::forbidden(
            "connect Git from your full sign-in, not a team's single sign-on",
        )),
        _ => Err(ApiError::forbidden(
            "the GitHub connection needs a browser session, not an API key",
        )),
    }
}

/// Where the flow cookie is sent back: only to the callback.
const FLOW_PATH: &str = "/v1/vcs-github/callback";

async fn status(State(gh): State<GitHub>, signed_in: SignedIn) -> ApiResult<Json<StatusView>> {
    browser_only(&signed_in)?;
    let connected = gh
        .connection(signed_in.account, Duration::minutes(5))
        .await
        .ok()
        .flatten()
        .map(|c| Connected { login: c.login });
    Ok(Json(StatusView {
        configured: true,
        watch: gh.0.app.is_some(),
        connected,
        install_url: gh.install_url(),
    }))
}

fn found(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        response.headers_mut().insert(LOCATION, v);
    }
    response
}

#[derive(Deserialize)]
struct ConnectQuery {
    redirect: Option<String>,
}

fn callback_uri(gh: &GitHub) -> String {
    gh.0.public_url.join("/v1/vcs-github/callback")
}

async fn connect(
    State(gh): State<GitHub>,
    signed_in: SignedIn,
    Query(q): Query<ConnectQuery>,
) -> ApiResult<Response> {
    browser_only(&signed_in)?;
    let mut conn =
        gh.0.pool
            .acquire()
            .await
            .map_err(|e| ApiError::from(pg(e)))?;
    let (state, verifier) = ever_one_auth::oauth_state::put(
        &mut conn,
        "vcs-github",
        ever_one_auth::login::safe_redirect(q.redirect.as_deref()).as_deref(),
        Some(signed_in.account),
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    let mut url = url::Url::parse(&format!("{}/login/oauth/authorize", gh.0.web_base))
        .map_err(|e| ApiError::from(OneError::internal(e)))?;
    url.query_pairs_mut()
        .append_pair("client_id", &gh.0.client_id)
        .append_pair("redirect_uri", &callback_uri(&gh))
        .append_pair("state", &state)
        .append_pair(
            "code_challenge",
            &ever_one_auth::tokens::pkce_challenge(&verifier),
        )
        .append_pair("code_challenge_method", "S256")
        .append_pair("scope", "repo read:org");
    // Bind the flow to this browser: the callback must come back to the browser (and the
    // account) that started it, or a forwarded authorize link would attach the victim's GitHub
    // to the sender's account.
    let mut response = found(url.as_str());
    if let Ok(v) = HeaderValue::from_str(&ever_one_auth::cookies::flow(
        &state,
        FLOW_PATH,
        gh.0.public_url.0.starts_with("https://"),
    )) {
        response.headers_mut().append(SET_COOKIE, v);
    }
    Ok(response)
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn callback(
    State(gh): State<GitHub>,
    CurrentPrincipal(principal): CurrentPrincipal,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let fallback = "/settings/account?tab=git";
    let result: Result<String, String> = async {
        if let Some(error) = q.error {
            return Err(format!("GitHub declined: {error}"));
        }
        let (Some(code), Some(state)) = (q.code, q.state) else {
            return Err("the GitHub response was incomplete".into());
        };
        let bound = ever_one_auth::cookies::read(&headers, ever_one_auth::cookies::FLOW)
            .is_some_and(|c| ever_one_auth::tokens::constant_time_eq(&c, &state));
        if !bound {
            return Err("start connecting GitHub again from this browser".into());
        }
        let mut conn = gh.0.pool.acquire().await.map_err(|e| e.to_string())?;
        let taken = ever_one_auth::oauth_state::take(&mut conn, &state, OffsetDateTime::now_utc())
            .await
            .map_err(|e| e.to_string())?
            .filter(|t| t.provider == "vcs-github")
            .ok_or("this GitHub connection attempt expired — try again")?;
        drop(conn);
        let account = taken
            .link_account
            .ok_or("sign in before connecting GitHub")?;
        if !matches!(principal, Principal::Account { account: a, .. } if a == account) {
            return Err("sign in to the account you are connecting, then try again".into());
        }
        let grant = gh
            .grant(&[
                ("client_id", gh.0.client_id.as_str()),
                ("client_secret", gh.0.client_secret.as_str()),
                ("code", code.as_str()),
                ("redirect_uri", callback_uri(&gh).as_str()),
                ("code_verifier", taken.verifier.as_str()),
            ])
            .await
            .map_err(|e| e.to_string())?;
        let access = grant
            .access_token
            .clone()
            .ok_or("GitHub returned no token")?;
        let who = gh.0.api.whoami(&access).await.map_err(|e| e.to_string())?;
        let mut conn = gh.0.pool.acquire().await.map_err(|e| e.to_string())?;
        gh.store(&mut conn, account, &grant, &who)
            .await
            .map_err(|e| e.to_string())?;
        Ok(taken.redirect.unwrap_or_else(|| fallback.to_owned()))
    }
    .await;
    let mut response = match result {
        Ok(to) => found(&to),
        Err(message) => found(&format!(
            "{fallback}&error={}",
            url::form_urlencoded::byte_serialize(message.as_bytes()).collect::<String>()
        )),
    };
    if let Ok(v) = HeaderValue::from_str(&ever_one_auth::cookies::clear_flow(FLOW_PATH)) {
        response.headers_mut().append(SET_COOKIE, v);
    }
    response
}

async fn disconnect(State(gh): State<GitHub>, signed_in: SignedIn) -> ApiResult<StatusCode> {
    browser_only(&signed_in)?;
    sqlx::query("DELETE FROM p_vcs_github.connections WHERE account_id = $1")
        .bind(signed_in.account.to_string())
        .execute(&gh.0.pool)
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn token_of(gh: &GitHub, account: AccountId) -> ApiResult<String> {
    gh.user_token(account).await?.ok_or_else(|| {
        ApiError::from(OneError::invalid(
            "github-not-connected: connect GitHub first",
        ))
    })
}

async fn owners(State(gh): State<GitHub>, signed_in: SignedIn) -> ApiResult<Json<Vec<Owner>>> {
    browser_only(&signed_in)?;
    let token = token_of(&gh, signed_in.account).await?;
    Ok(Json(gh.0.api.owners(&token).await?))
}

#[derive(Deserialize)]
struct ReposQuery {
    owner: String,
}

async fn repos(
    State(gh): State<GitHub>,
    signed_in: SignedIn,
    Query(q): Query<ReposQuery>,
) -> ApiResult<Json<Vec<RepoSummary>>> {
    browser_only(&signed_in)?;
    let token = token_of(&gh, signed_in.account).await?;
    Ok(Json(gh.0.api.repos(&token, &q.owner).await?))
}

#[derive(Deserialize)]
struct BranchesQuery {
    owner: String,
    repo: String,
}

async fn branches(
    State(gh): State<GitHub>,
    signed_in: SignedIn,
    Query(q): Query<BranchesQuery>,
) -> ApiResult<Json<Vec<String>>> {
    browser_only(&signed_in)?;
    let token = token_of(&gh, signed_in.account).await?;
    let repo = RepoRef {
        host: "github".into(),
        owner: q.owner,
        repo: q.repo,
    };
    Ok(Json(gh.0.api.branches(&token, &repo).await?))
}

// ── HTTP: webhooks (R53) ────────────────────────────────────────────────────

fn plain(status: StatusCode, message: &str) -> Response {
    (status, message.to_owned()).into_response()
}

/// A workspace App's webhook (spec 029 / H08 decision 7): verified with that App's own secret
/// through the `SourceHooks` registry (an unknown App and a wrong signature answer alike), then
/// dispatched as the instance App's are, scoped to the App's workspace.
async fn app_webhook(
    State(gh): State<GitHub>,
    axum::extract::Path(app): axum::extract::Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    };
    let installed = match gh.0.hooks.find("github", &app).await {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!(%error, "github: a workspace App's webhook could not be looked up");
            return plain(StatusCode::INTERNAL_SERVER_ERROR, "not processed");
        }
    };
    let Some(installed) = installed.filter(|h| {
        ever_one_crypto::hmac_sha256_verify(
            h.secret.as_bytes(),
            &body,
            header("x-hub-signature-256"),
        )
    }) else {
        return plain(StatusCode::BAD_REQUEST, "signature does not verify");
    };
    let event = header("x-github-event").to_owned();
    let delivery = header("x-github-delivery").to_owned();
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return plain(StatusCode::BAD_REQUEST, "malformed payload");
    };
    let scope = Scope {
        app: &app,
        workspace: installed.workspace,
    };
    match accept(&gh, &event, &delivery, &payload, Some(scope)).await {
        Ok(message) => plain(StatusCode::OK, message),
        Err(error) => {
            tracing::error!(%event, %delivery, %error, "github App webhook dispatch failed");
            plain(StatusCode::INTERNAL_SERVER_ERROR, "dispatch failed")
        }
    }
}

/// Where a workspace App's delivery belongs: its installations are named `<app>:<id>` (a GitHub
/// Enterprise Server numbers its own), and its pushes reach that workspace's bindings only.
#[derive(Clone, Copy)]
struct Scope<'a> {
    app: &'a str,
    workspace: WorkspaceId,
}

impl Scope<'_> {
    fn installation(&self, data: &mut Value) {
        if let Some(id) = data.get("installation").and_then(Value::as_str) {
            data["installation"] = json!(format!("{}:{id}", self.app));
        }
    }
}

async fn webhook(State(gh): State<GitHub>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(secret) = gh.0.webhook_secret.as_deref() else {
        return plain(StatusCode::OK, "not configured");
    };
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    };
    if !ever_one_crypto::hmac_sha256_verify(secret.as_bytes(), &body, header("x-hub-signature-256"))
    {
        return plain(StatusCode::BAD_REQUEST, "signature does not verify");
    }
    let event = header("x-github-event").to_owned();
    let delivery = header("x-github-delivery").to_owned();
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return plain(StatusCode::BAD_REQUEST, "malformed payload");
    };
    match accept(&gh, &event, &delivery, &payload, None).await {
        Ok(message) => plain(StatusCode::OK, message),
        Err(error) => {
            tracing::error!(%event, %delivery, %error, "github webhook dispatch failed");
            plain(StatusCode::INTERNAL_SERVER_ERROR, "dispatch failed")
        }
    }
}

/// Parses a branch push payload as the Zero watch always has (`None` for a tag or a malformed
/// payload): the tests' known-good control beside [`events::parse_any_push`].
#[cfg(test)]
fn parse_push(payload: &Value, delivery: &str) -> Option<ever_one_vcs_api::Push> {
    let git_ref = payload.get("ref")?.as_str()?;
    if !git_ref.starts_with("refs/heads/") {
        return None;
    }
    Some(ever_one_vcs_api::Push {
        host: "github".into(),
        installation: payload
            .pointer("/installation/id")
            .map(ToString::to_string)
            .unwrap_or_default(),
        owner: payload
            .pointer("/repository/owner/login")
            .or_else(|| payload.pointer("/repository/owner/name"))?
            .as_str()?
            .to_owned(),
        repo: payload.pointer("/repository/name")?.as_str()?.to_owned(),
        git_ref: git_ref.to_owned(),
        before: payload
            .get("before")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        head_sha: payload.get("after")?.as_str()?.to_owned(),
        files: api::push_files(payload),
        delivery: delivery.to_owned(),
        workspace: None,
    })
}

fn parse_installation(payload: &Value) -> Option<InstallationChange> {
    let repos = payload
        .get("repositories")
        .or_else(|| payload.get("repositories_added"))
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|r| {
                    let full = r.get("full_name")?.as_str()?;
                    let (owner, repo) = full.split_once('/')?;
                    Some((owner.to_owned(), repo.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    Some(InstallationChange {
        host: "github".into(),
        installation: payload.pointer("/installation/id")?.to_string(),
        action: payload.get("action")?.as_str()?.to_owned(),
        repos,
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "one arm per GitHub event, in the order the platform names them"
)]
async fn accept(
    gh: &GitHub,
    event: &str,
    delivery: &str,
    payload: &Value,
    scope: Option<Scope<'_>>,
) -> Result<&'static str, OneError> {
    let mut tx = gh.0.pool.begin().await.map_err(pg)?;
    if !delivery.is_empty() {
        let fresh = sqlx::query(
            "INSERT INTO p_vcs_github.deliveries (delivery_id, event) VALUES ($1, $2)
             ON CONFLICT (delivery_id) DO NOTHING",
        )
        .bind(delivery)
        .bind(event)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        if fresh.rows_affected() == 0 {
            return Ok("duplicate delivery");
        }
    }
    let message = match event {
        "ping" => "pong",
        // Spec 029 / H08 decision 19: a branch push stays `vcs.push` (its payload unchanged, with
        // the routing details beside it); a tag push is `vcs.tag`, never `vcs.push`.
        "push" => match events::parse_any_push(payload, delivery) {
            Some((mut push, details)) => {
                if let Some(scope) = scope {
                    push.installation = format!("{}:{}", scope.app, push.installation);
                    push.workspace = Some(scope.workspace);
                }
                let tag = push.git_ref.starts_with("refs/tags/");
                let kind = if tag {
                    ever_one_vcs_api::TAG_EVENT
                } else {
                    PUSH_EVENT
                };
                OutboxWriter::append(
                    &mut tx,
                    &PendingEvent::new(
                        "vcs:github",
                        kind,
                        ever_one_vcs_api::source::push_payload(&push, &details)?,
                    ),
                )
                .await
                .map_err(OneError::from)?;
                if tag { "tag accepted" } else { "push accepted" }
            }
            None => "not a branch or tag push",
        },
        "pull_request" | "issue_comment" => match if event == "pull_request" {
            events::parse_pull_request(payload, delivery)
        } else {
            events::parse_comment(payload, delivery)
        } {
            Some(pr) => {
                let mut data = serde_json::to_value(&pr).map_err(OneError::internal)?;
                if let Some(scope) = scope {
                    scope.installation(&mut data);
                }
                OutboxWriter::append(
                    &mut tx,
                    &PendingEvent::new("vcs:github", ever_one_vcs_api::PULL_REQUEST_EVENT, data),
                )
                .await
                .map_err(OneError::from)?;
                "pull request accepted"
            }
            None => "pull request action ignored",
        },
        "registry_package" => match events::parse_package(payload, delivery) {
            Some(package) => {
                let mut data = serde_json::to_value(&package).map_err(OneError::internal)?;
                if let Some(scope) = scope {
                    scope.installation(&mut data);
                }
                OutboxWriter::append(
                    &mut tx,
                    &PendingEvent::new("vcs:github", ever_one_vcs_api::PACKAGE_EVENT, data),
                )
                .await
                .map_err(OneError::from)?;
                "package accepted"
            }
            None => "package action ignored",
        },
        "installation" | "installation_repositories" => match parse_installation(payload) {
            Some(change) => {
                // Spec 029 / H08 decision 5: the repositories taken out of the installation ride
                // beside the unchanged payload (`removed`), for whoever marks sources unavailable.
                let mut data = serde_json::to_value(&change).map_err(OneError::internal)?;
                if let Some(scope) = scope {
                    scope.installation(&mut data);
                }
                let removed = events::removed_repositories(payload);
                if !removed.is_empty() {
                    data["removed"] = json!(removed);
                }
                OutboxWriter::append(
                    &mut tx,
                    &PendingEvent::new("vcs:github", INSTALLATION_EVENT, data),
                )
                .await
                .map_err(OneError::from)?;
                "installation accepted"
            }
            None => "malformed installation event",
        },
        _ => "ignored",
    };
    tx.commit().await.map_err(pg)?;
    Ok(message)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::{Duration, OffsetDateTime};

    use super::{Connection, RefreshLocks, parse_installation, parse_push, usable};

    /// Callers for one account share one lock while any of them holds or waits for it; once
    /// nobody does, the account is forgotten (the map holds only refreshes in flight).
    #[test]
    fn refresh_locks_are_shared_per_account_and_forgotten_after() {
        let locks = RefreshLocks::default();
        let (alice, bob) = (
            ever_one_core::AccountId::new(),
            ever_one_core::AccountId::new(),
        );
        let first = locks.of(alice);
        let second = locks.of(alice);
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "one lock per account"
        );
        let other = locks.of(bob);
        assert!(!std::sync::Arc::ptr_eq(&first, &other));
        assert_eq!(locks.len(), 2);
        drop((first, second, other));
        let _again = locks.of(alice);
        assert_eq!(locks.len(), 1, "bob's refresh is over, so bob is forgotten");
    }

    #[test]
    fn user_grant_reports_expiry_and_login() {
        let now = OffsetDateTime::now_utc();
        let expires = now + Duration::hours(8);
        let grant = Connection {
            login: "octo".into(),
            token: "ghu_x".into(),
            expires_at: Some(expires),
        }
        .grant();
        assert_eq!(grant.login.as_deref(), Some("octo"));
        assert_eq!(grant.expires_at, Some(expires));
        assert_eq!(grant.token, "ghu_x");
        // A token is handed out only while it stays good for the asked-for margin.
        assert!(usable(
            Some(now + Duration::minutes(20)),
            now,
            Duration::minutes(15)
        ));
        assert!(!usable(
            Some(now + Duration::minutes(10)),
            now,
            Duration::minutes(15)
        ));
        assert!(usable(None, now, Duration::minutes(15)), "never expires");
    }

    #[test]
    fn branch_pushes_parse_and_tags_do_not() {
        let p = parse_push(
            &json!({
                "ref": "refs/heads/main", "before": "a", "after": "b",
                "installation": { "id": 42 },
                "repository": { "name": "site", "owner": { "login": "acme" } },
                "commits": [{ "added": ["content/x.md"], "modified": [], "removed": [] }]
            }),
            "d1",
        )
        .unwrap();
        assert_eq!(
            (p.owner.as_str(), p.repo.as_str(), p.head_sha.as_str()),
            ("acme", "site", "b")
        );
        assert_eq!(p.installation, "42");
        assert_eq!(p.files.added, ["content/x.md"]);
        assert!(parse_push(&json!({ "ref": "refs/tags/v1", "after": "b" }), "d").is_none());
    }

    #[test]
    fn installation_events_name_their_repos() {
        let c = parse_installation(&json!({
            "action": "added", "installation": { "id": 7 },
            "repositories_added": [{ "full_name": "acme/site" }]
        }))
        .unwrap();
        assert_eq!(c.installation, "7");
        assert_eq!(c.repos, [("acme".to_owned(), "site".to_owned())]);
    }

    /// The installation's own rule of "this machine" (`PublicUrl::is_loopback`)
    /// decides whether plain `http` and private addresses are allowed. A user name in front of the
    /// host is not loopback (`http://localhost:80@evil.example.com` is `evil.example.com`), nor is
    /// a name that only starts with `localhost`; any `127/8` address and a `.localhost` name are.
    #[tokio::test]
    async fn a_loopback_installation_is_this_machine_only() {
        for (public_url, loopback) in [
            ("http://localhost:80@evil.example.com", false),
            ("http://admin@localhost:8970", false),
            ("http://localhost.evil.example.com", false),
            ("https://one.example.com", false),
            ("http://localhost:8970", true),
            ("http://127.0.0.2:8970", true),
            ("http://one.localhost:8970", true),
        ] {
            let github = super::GitHub::for_standin_at(
                "http://127.0.0.1:9",
                String::new(),
                ever_one_http_api::PublicUrl(public_url.into()),
            );
            assert_eq!(github.loopback(), loopback, "{public_url}");
        }
    }
}
