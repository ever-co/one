//! Secrets (IA §4; spec 016 decisions 16–17).
//!
//! **bao-edge** (Ever One's items): certificate login as `instance-<id>` over mTLS, read
//! `kv-instances/data/<id>/llm` (the inference token), `…/relay` (model and budget overrides) and
//! `…/archive` (the instance's archive **recipient**, a public key: `export_workspace` encrypts to it,
//! spec 019 decision 19), renew at 50 % of the TTL, log in again on `403`, `revoke-self` at shutdown
//! and on `rotate`; after 10 minutes of failures `secrets.lease_failed` and no new task intake. The
//! `volume` item is never read here.
//!
//! **The Runtime API lease** (Ever Ops' items): `mcp/<server>` only for servers the release declares
//! with secrets; values live in memory and reach only that server's process through `mcp-exec`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, bail};
use ever_one_instance_proto::paths;
use ever_one_instance_proto::routes::{SecretsLease, SecretsLeaseRequest};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::Instant;

use crate::relay::Relay;

/// A bao-edge login.
#[derive(Clone)]
struct Login {
    token: String,
    lease: Duration,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("lease", &self.lease)
            .finish_non_exhaustive()
    }
}

/// Why a bao-edge call failed.
#[derive(Debug, thiserror::Error)]
pub enum BaoError {
    /// `403`: the token is gone; log in again.
    #[error("forbidden")]
    Forbidden,
    /// Anything else.
    #[error("{0:#}")]
    Other(#[from] anyhow::Error),
}

/// The bao-edge client.
#[derive(Debug, Clone)]
pub struct BaoEdge {
    url: String,
    instance_id: String,
    client: Arc<crate::identity::MtlsClient>,
}

fn status_error(status: reqwest::StatusCode, what: &str) -> BaoError {
    if status == reqwest::StatusCode::FORBIDDEN {
        BaoError::Forbidden
    } else {
        BaoError::Other(anyhow::anyhow!("{what}: HTTP {status}"))
    }
}

impl BaoEdge {
    /// A client for `url` (mTLS with the instance certificate).
    #[must_use]
    pub fn new(url: &str, instance_id: &str, client: Arc<crate::identity::MtlsClient>) -> Self {
        Self {
            url: url.trim_end_matches('/').to_owned(),
            instance_id: instance_id.to_owned(),
            client,
        }
    }

    async fn login(&self) -> Result<Login, BaoError> {
        let response = self
            .client
            .get()
            .post(format!("{}/v1/auth/cert/login", self.url))
            .json(&json!({ "name": format!("instance-{}", self.instance_id) }))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("login: {}", e.without_url()))?;
        if !response.status().is_success() {
            return Err(status_error(response.status(), "login"));
        }
        let v: Value = response.json().await.context("login body")?;
        Self::parse_auth(&v)
    }

    fn parse_auth(v: &Value) -> Result<Login, BaoError> {
        let token = v["auth"]["client_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow::anyhow!("login: no client_token"))?
            .to_owned();
        let lease =
            Duration::from_secs(v["auth"]["lease_duration"].as_u64().unwrap_or(3600).max(2));
        Ok(Login { token, lease })
    }

    async fn renew(&self, login: &Login) -> Result<Login, BaoError> {
        let response = self
            .client
            .get()
            .post(format!("{}/v1/auth/token/renew-self", self.url))
            .header("X-Vault-Token", &login.token)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("renew: {}", e.without_url()))?;
        if !response.status().is_success() {
            return Err(status_error(response.status(), "renew"));
        }
        let v: Value = response.json().await.context("renew body")?;
        Self::parse_auth(&v)
    }

    async fn revoke(&self, login: &Login) {
        let _ = self
            .client
            .get()
            .post(format!("{}/v1/auth/token/revoke-self", self.url))
            .header("X-Vault-Token", &login.token)
            .send()
            .await;
    }

    /// Reads `kv-instances/data/<id>/<item>` (only `llm`, `relay` and `archive` are ever asked for).
    async fn read(&self, login: &Login, item: &str) -> Result<Value, BaoError> {
        debug_assert!(
            matches!(item, "llm" | "relay" | "archive"),
            "the supervisor never reads {item}"
        );
        let response = self
            .client
            .get()
            .get(format!(
                "{}/v1/kv-instances/data/{}/{item}",
                self.url, self.instance_id
            ))
            .header("X-Vault-Token", &login.token)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("read {item}: {}", e.without_url()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(Value::Null);
        }
        if !response.status().is_success() {
            return Err(status_error(response.status(), item));
        }
        let v: Value = response.json().await.context("read body")?;
        Ok(v["data"]["data"].clone())
    }
}

/// What the secrets loop tells the supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretsEvent {
    /// Logged in and the items are read.
    Ok,
    /// Failing for 10 minutes (`secrets.lease_failed`; stop intake).
    Failed {
        /// The last error.
        detail: String,
    },
    /// The `relay` item (overrides).
    RelayItem(Value),
    /// The `archive` item's `recipient` (spec 019 decision 19; `None`: the item is gone).
    ArchiveRecipient(Option<String>),
}

/// Knobs (tests shorten them).
#[derive(Debug, Clone, Copy)]
pub struct BaoTiming {
    /// Failing this long raises `secrets.lease_failed`.
    pub fail_after: Duration,
    /// Retry pause after a failure (doubles to 60 s).
    pub retry: Duration,
}

impl Default for BaoTiming {
    fn default() -> Self {
        Self {
            fail_after: Duration::from_secs(600),
            retry: Duration::from_secs(5),
        }
    }
}

/// Keeps a bao-edge token and the inference token fresh until `shutdown`, then revokes the token.
/// `relogin` (on `rotate`) revokes and logs in again.
pub async fn bao_loop(
    bao: BaoEdge,
    relay: Arc<Relay>,
    events: mpsc::Sender<SecretsEvent>,
    relogin: Arc<Notify>,
    mut shutdown: watch::Receiver<bool>,
    timing: BaoTiming,
) {
    let mut login: Option<Login> = None;
    let mut failing_since: Option<Instant> = None;
    let mut alerted = false;
    let mut healthy = false;
    let mut retry = timing.retry;
    loop {
        if *shutdown.borrow() {
            break;
        }
        let step: Result<Duration, BaoError> = async {
            let current = if let Some(l) = login.clone() {
                l
            } else {
                let l = bao.login().await?;
                login = Some(l.clone());
                l
            };
            let llm = bao.read(&current, "llm").await?;
            let token = llm["token"].as_str().map(str::to_owned);
            if token.is_none() {
                return Err(BaoError::Other(anyhow::anyhow!(
                    "the llm item has no token"
                )));
            }
            relay.set_token(token);
            let relay_item = bao.read(&current, "relay").await?;
            if !relay_item.is_null() {
                let _ = events.send(SecretsEvent::RelayItem(relay_item)).await;
            }
            // Written by Ever One when it issues the identity; absent on an older installation. Best
            // effort: a failure here never touches the inference lease (the last value is kept).
            match bao.read(&current, "archive").await {
                Ok(archive) => {
                    let recipient = archive["recipient"]
                        .as_str()
                        .filter(|r| !r.is_empty())
                        .map(str::to_owned);
                    let _ = events.send(SecretsEvent::ArchiveRecipient(recipient)).await;
                }
                Err(e) => tracing::warn!(error = %e, "secrets: the archive item was not read"),
            }
            Ok(current.lease / 2)
        }
        .await;
        let wait = match step {
            Ok(half) => {
                failing_since = None;
                if !healthy {
                    healthy = true;
                    let _ = events.send(SecretsEvent::Ok).await;
                }
                alerted = false;
                retry = timing.retry;
                half
            }
            Err(error) => {
                if matches!(error, BaoError::Forbidden) {
                    login = None;
                }
                healthy = false;
                let since = *failing_since.get_or_insert_with(Instant::now);
                tracing::warn!(error = %error, "secrets: bao-edge");
                if !alerted && since.elapsed() >= timing.fail_after {
                    alerted = true;
                    let _ = events
                        .send(SecretsEvent::Failed {
                            detail: error.to_string(),
                        })
                        .await;
                }
                let wait = retry;
                retry = (retry * 2).min(Duration::from_secs(60));
                wait
            }
        };
        tokio::select! {
            () = tokio::time::sleep(wait) => {
                // Renew at 50 %; a 403 or a failed renewal logs in again.
                if let Some(current) = login.clone() {
                    match bao.renew(&current).await {
                        Ok(renewed) => login = Some(renewed),
                        Err(error) => {
                            tracing::info!(error = %error, "secrets: renewal failed; logging in again");
                            login = None;
                        }
                    }
                }
            }
            () = relogin.notified() => {
                if let Some(current) = login.take() {
                    bao.revoke(&current).await;
                }
            }
            _ = shutdown.changed() => {}
        }
    }
    if let Some(current) = login {
        bao.revoke(&current).await;
    }
    relay.set_token(None);
}

#[derive(Clone)]
struct Held {
    values: BTreeMap<String, String>,
    expires_at: OffsetDateTime,
    fetched_at: OffsetDateTime,
}

/// MCP server secrets leased from the controller (decision 17).
pub struct McpLeases {
    client: Arc<crate::identity::MtlsClient>,
    api_url: String,
    declared: Mutex<BTreeSet<String>>,
    held: Mutex<HashMap<String, Held>>,
}

impl std::fmt::Debug for McpLeases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpLeases")
            .field("api_url", &self.api_url)
            .field("declared", &self.declared)
            .finish_non_exhaustive()
    }
}

impl McpLeases {
    /// Leases from `api_url` with `client` (mTLS).
    #[must_use]
    pub fn new(api_url: &str, client: Arc<crate::identity::MtlsClient>) -> Arc<Self> {
        Arc::new(Self {
            client,
            api_url: api_url.trim_end_matches('/').to_owned(),
            declared: Mutex::new(BTreeSet::new()),
            held: Mutex::new(HashMap::new()),
        })
    }

    /// The servers of the release's `tools/mcp.toml` that declare secrets; leases of others are
    /// dropped.
    pub fn declare(&self, servers: impl IntoIterator<Item = String>) {
        let set: BTreeSet<String> = servers.into_iter().collect();
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|k, _| set.contains(k));
        *self.declared.lock().unwrap_or_else(PoisonError::into_inner) = set;
    }

    /// Whether `server` is declared.
    #[must_use]
    pub fn declared(&self, server: &str) -> bool {
        self.declared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(server)
    }

    /// The values for `server`: from memory while more than half the lease remains, else leased.
    ///
    /// # Errors
    /// An undeclared server, `403 item_not_allowed`, or transport.
    pub async fn get(&self, server: &str) -> anyhow::Result<BTreeMap<String, String>> {
        if !self.declared(server) {
            bail!("mcp/{server} is not declared with secrets by the release");
        }
        let now = OffsetDateTime::now_utc();
        if let Some(h) = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(server)
            .cloned()
        {
            let half = h.fetched_at + (h.expires_at - h.fetched_at) / 2;
            if now < half {
                return Ok(h.values);
            }
        }
        let response = self
            .client
            .get()
            .post(format!("{}{}", self.api_url, paths::SECRETS_LEASE))
            .json(&SecretsLeaseRequest {
                item: format!("mcp/{server}"),
            })
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("lease: {}", e.without_url()))?;
        if !response.status().is_success() {
            bail!("lease mcp/{server}: HTTP {}", response.status());
        }
        let lease: SecretsLease = response.json().await.context("lease body")?;
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                server.to_owned(),
                Held {
                    values: lease.values.clone(),
                    expires_at: lease.expires_at,
                    fetched_at: now,
                },
            );
        Ok(lease.values)
    }

    /// Forgets every lease (pause, rotate).
    pub fn clear(&self) {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}
