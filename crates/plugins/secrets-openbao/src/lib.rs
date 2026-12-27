//! `secrets-openbao` — secret values in OpenBao (or Vault) KV v2 (spec 001 D5).
//!
//! Config:
//! ```json
//! {"addr": "https://bao.example:8200", "mount": "secret", "prefix": "ever-one",
//!  "token_env": "ONE_OPENBAO_TOKEN"}
//! ```
//! or Kubernetes auth instead of a token:
//! `{"kubernetes": {"role": "ever-one", "mount": "kubernetes"}}` (the pod's service-account JWT).
//! `"kv_version": 2` asserts that the mount is a KV version 2 engine, for an OpenBao whose `sys/`
//! the platform cannot read (see [`OpenBao::check_mount`]). While the mount's version is not known,
//! each write's own answer teaches it (see [`OpenBao::set`]).
//!
//! One KV entry per value at `<mount>/data/<prefix>/<workspace>/<scope>/<environment>/<name>`,
//! holding `{"value": …}`; `scope` is a project id, `_team`, or a hosting variable's slot
//! (`var_<id>`, spec H09). Without an address the plugin
//! registers no backend, and choosing `openbao` gives `backend-token-unavailable`.
//!
//! Apart from that backend, the plugin always offers OpenBao as an **external secret manager**
//! a workspace can bind with its own address and token (spec H09 decision 19; see
//! [`manager`]). `"allow_private": true` lets bindings name a private address.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_secrets_api::{
    ExternalManagers, SecretMeta, SecretTarget, SecretValue, SecretsBackend, SecretsBackends,
    SecretsError,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

mod manager;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("secrets-openbao"),
    name: "OpenBao secrets",
    version: "0.1.0",
    description: "Secret values in OpenBao or Vault KV v2.",
    capabilities: &[Capability::HttpOutbound, Capability::SecretsRead],
    permissions: &[],
    outbound_hosts: &["*"],
    env: &["ONE_OPENBAO_ADDR", "ONE_OPENBAO_TOKEN"],
    storage: &[],
};

const SA_TOKEN: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct KubeAuth {
    role: String,
    #[serde(default = "default_kube_mount")]
    mount: String,
    #[serde(default)]
    jwt_path: Option<String>,
}

fn default_kube_mount() -> String {
    "kubernetes".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    addr: Option<String>,
    mount: String,
    prefix: String,
    token_env: String,
    kubernetes: Option<KubeAuth>,
    /// Workspace bindings may name a private address (an on-premises OpenBao).
    allow_private: bool,
    /// The operator asserts the mount's KV version; only `2` is taken (spec 081). Deleting
    /// and erasing then need no answer from `sys/`. A definite answer that the mount is not
    /// version 2 still wins (see [`started`] and [`OpenBao::set`]).
    kv_version: Option<u8>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            addr: None,
            mount: "secret".into(),
            prefix: "ever-one".into(),
            token_env: "ONE_OPENBAO_TOKEN".into(),
            kubernetes: None,
            allow_private: false,
            kv_version: None,
        }
    }
}

/// The backend.
pub struct OpenBao {
    http: reqwest::Client,
    settings: Settings,
    addr: String,
    token: Mutex<Option<(String, Instant)>>,
    /// The Kubernetes login under way, which every caller that finds the token expired shares: its
    /// outcome once known.
    login: std::sync::Mutex<Option<tokio::sync::watch::Receiver<Login>>>,
    /// How long one call may take (the client's timeout, [`CALL_TIMEOUT`]): a caller waits for a
    /// login under way no longer than this from its own start.
    timeout: Duration,
    /// What the backend has learnt of its mount ([`Known`]). Until it is "KV version 2" (or
    /// asserted so), `erase` is refused, and so is `delete`. Writing and reading are not (see
    /// [`OpenBao::deletable`]), unless a mount check that could be read said it is not one.
    mount: std::sync::Mutex<Known>,
}

/// What the backend has learnt of its mount (spec 081).
///
/// Only two answers are **definite**: a mount check that could be read (`200` from
/// `sys/internal/ui/mounts/<mount>` naming the engine: KV version 2, or another engine or version
/// 1), and a write answered with the version it made (`200` with a numeric `data.version`:
/// version 2). A write answered as a success without a version is not
/// definite (a version 1 engine answers so, and so might a proxy in front of a version 2 one).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Known {
    /// Nothing yet. Writes go on, and a write's own answer may teach it; `delete` and `erase`
    /// check the mount first.
    Unknown,
    /// The operator asserts KV version 2 (`kv_version: 2`) and nothing definite has answered:
    /// `delete` and `erase` go on. A write answered without a version is kept here (`Some`, with
    /// why), logged once, and does not overrule the assertion.
    Asserted(Option<String>),
    /// A KV version 2 engine, definitely.
    KvV2,
    /// A write was answered as a success without a version: not known to be version 2. Writing
    /// and reading go on as before; `delete` and `erase` are refused and check the mount each
    /// time. A definite answer replaces it.
    Unversioned(String),
    /// A mount check that could be read named another engine or version 1. Kept for good: every
    /// write, delete and erase is refused, sending nothing, until the platform restarts.
    Not(String),
}

/// Why a delete or an erase may not go on.
enum Unverified {
    /// The mount could not say what it is (see [`MountCheck::Unknown`]).
    Unknown(String),
    /// The mount answered that it is not KV version 2 (see [`Known::Not`]).
    Not(String),
}

/// What reading the mount's details said.
#[derive(Debug)]
enum MountCheck {
    /// A KV version 2 engine.
    KvV2,
    /// A definite answer that it is not one: OpenBao named another engine or version 1. The
    /// backend does not start.
    Not(String),
    /// No answer to go on (unreachable, too slow, sealed, a refusal, a 404 from in front of
    /// OpenBao, the login failing): the backend starts, writes and reads, and checks again before
    /// the next delete or erase.
    Unknown(String),
}

/// How long the start-up check may hold the platform's boot.
const START_CHECK: Duration = Duration::from_secs(10);

/// How long one call to OpenBao may take (the client's timeout).
const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// A Kubernetes login's outcome: `None` while it runs, then the token and until when it is used,
/// or why it failed (`true`: no token to be had, as on a refusal; `false`: OpenBao not reached).
type Login = Option<Result<(String, Instant), (bool, String)>>;

/// Logs in to OpenBao with the pod's service-account token (Kubernetes auth).
async fn log_in(
    http: reqwest::Client,
    addr: String,
    kube: KubeAuth,
) -> Result<(String, Instant), (bool, String)> {
    let jwt = tokio::fs::read_to_string(kube.jwt_path.as_deref().unwrap_or(SA_TOKEN))
        .await
        .map_err(|e| (true, format!("service-account token: {e}")))?;
    let res: Value = http
        .post(format!("{addr}/v1/auth/{}/login", kube.mount))
        .json(&json!({"role": kube.role, "jwt": jwt.trim()}))
        .send()
        .await
        .map_err(|e| (false, e.to_string()))?
        .error_for_status()
        .map_err(|e| (true, format!("kubernetes login: {e}")))?
        .json()
        .await
        .map_err(|e| (false, e.to_string()))?;
    let token = res["auth"]["client_token"]
        .as_str()
        .ok_or_else(|| (true, "no client token".to_owned()))?
        .to_owned();
    let ttl = res["auth"]["lease_duration"].as_u64().unwrap_or(300);
    Ok((
        token,
        Instant::now() + Duration::from_secs(ttl.saturating_sub(30).max(30)),
    ))
}

fn upstream(message: impl std::fmt::Display) -> SecretsError {
    SecretsError::Other(OneError::Upstream {
        service: "openbao".into(),
        message: message.to_string(),
    })
}

/// A path segment OpenBao will not reinterpret.
fn segment(s: &str) -> Result<&str, SecretsError> {
    if s.is_empty()
        || s == "."
        || s == ".."
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(SecretsError::Other(OneError::invalid(format!(
            "`{s}` cannot be used in an OpenBao path"
        ))));
    }
    Ok(s)
}

/// The version a write's answer names, as only KV version 2 answers (`data.version`).
fn version_made(answer: &Value) -> Option<u64> {
    answer.pointer("/data/version").and_then(Value::as_u64)
}

impl OpenBao {
    fn base(&self, target: &SecretTarget) -> Result<String, SecretsError> {
        // The project's id, `_team`, or a hosting variable's own slot (spec H09).
        let scope = target.scope();
        Ok(format!(
            "{}/{}/{}",
            segment(&self.settings.prefix)?,
            segment(&target.workspace.to_string())?,
            segment(scope)?
        ))
    }

    /// The token to call OpenBao with. Under Kubernetes auth the cached one while it lasts, else
    /// the login under way, shared: one login at a time however many calls find the token expired.
    /// A caller waits for it no longer than its own timeout from its start, so none waits behind a
    /// hung login, and reads the cache again after the wait. A failed login is not kept: the next
    /// caller starts a new one, and a caller that waited for another's login that failed tries once
    /// more, as its own, within its own time.
    async fn token(&self) -> Result<String, SecretsError> {
        if let Some(kube) = &self.settings.kubernetes {
            let deadline = tokio::time::Instant::now() + self.timeout;
            let mut tried_again = false;
            loop {
                if let Some((token, until)) = self.token.lock().await.as_ref()
                    && Instant::now() < *until
                {
                    return Ok(token.clone());
                }
                let (mut login, joined) = self.login_under_way(kube);
                // Its own block: the outcome's read guard is gone before the next wait.
                let outcome = {
                    let waited =
                        tokio::time::timeout_at(deadline, login.wait_for(Option::is_some)).await;
                    match waited {
                        Err(_) => {
                            return Err(upstream("the Kubernetes login did not answer in time"));
                        }
                        Ok(Err(_)) => Err((false, "the Kubernetes login stopped".to_owned())),
                        Ok(Ok(seen)) => seen
                            .clone()
                            .unwrap_or_else(|| Err((false, "no login outcome".to_owned()))),
                    }
                };
                match outcome {
                    Ok((token, until)) => {
                        let mut cached = self.token.lock().await;
                        if cached.as_ref().is_none_or(|(_, kept)| *kept < until) {
                            *cached = Some((token.clone(), until));
                        }
                        return Ok(token);
                    }
                    Err(_) if joined && !tried_again => tried_again = true,
                    Err((true, why)) => return Err(SecretsError::TokenUnavailable(why)),
                    Err((false, why)) => return Err(upstream(why)),
                }
            }
        }
        ever_one_plugin_api::env::operator_named(&crate::MANIFEST, &self.settings.token_env)
            .ok()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                SecretsError::TokenUnavailable(format!("{} is not set", self.settings.token_env))
            })
    }

    /// The login under way, joined (`true`), or one started now: none runs, or the last one
    /// failed or gave a token that has expired since.
    fn login_under_way(&self, kube: &KubeAuth) -> (tokio::sync::watch::Receiver<Login>, bool) {
        let mut slot = self.login.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(running) = slot.as_ref() {
            let usable = match &*running.borrow() {
                None => true,
                Some(Ok((_, until))) => Instant::now() < *until,
                Some(Err(_)) => false,
            };
            if usable {
                return (running.clone(), true);
            }
        }
        let (tx, rx) = tokio::sync::watch::channel(None);
        *slot = Some(rx.clone());
        let (http, addr, kube) = (self.http.clone(), self.addr.clone(), kube.clone());
        // Its own task: a caller that stops waiting does not stop the login the others wait for.
        tokio::spawn(async move {
            let _ = tx.send(Some(log_in(http, addr, kube).await));
        });
        (rx, false)
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Option<Value>, SecretsError> {
        let token = self.token().await?;
        let mut req = self
            .http
            .request(
                method,
                format!("{}/v1/{}/{path}", self.addr, self.settings.mount),
            )
            .header("X-Vault-Token", token);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let res = req.send().await.map_err(upstream)?;
        match res.status().as_u16() {
            404 => Ok(None),
            403 => Err(SecretsError::TokenUnavailable(
                "the OpenBao token is not allowed to do that".into(),
            )),
            s if (200..300).contains(&s) => {
                if s == 204 {
                    Ok(Some(Value::Null))
                } else {
                    res.json().await.map(Some).map_err(upstream)
                }
            }
            s => Err(upstream(format!("status {s}"))),
        }
    }

    /// The data path (under the mount) of one value: where it is written and read.
    fn data_path(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<String, SecretsError> {
        Ok(format!(
            "data/{}/{}/{}",
            self.base(target)?,
            segment(environment)?,
            segment(name)?
        ))
    }

    /// The metadata path (under the mount) of one value: what `delete` and `erase` delete.
    fn metadata_path(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<String, SecretsError> {
        Ok(format!(
            "metadata/{}/{}/{}",
            self.base(target)?,
            segment(environment)?,
            segment(name)?
        ))
    }

    /// The mount must be a KV version 2 engine. On a version 1 mount a
    /// `DELETE` of `metadata/…` answers 204 and destroys nothing, so `erase` would say a
    /// credential is gone while its value stays. Read from `sys/internal/ui/mounts/<mount>`
    /// (what the `kv` commands of the OpenBao and Vault CLIs read; a token with any capability
    /// under the mount may read it).
    ///
    /// Only a definite answer says "not KV version 2": a 200 naming another engine or version 1.
    /// Anything else (no answer, a 5xx such as a sealed OpenBao's 503, a 403, a 404, the login
    /// failing, a body that cannot be read) says nothing about the mount.
    /// A 403 is what OpenBao answers both for a mount the token may not see and for one that does
    /// not exist; a 404 does not come from OpenBao there.
    async fn check_mount(&self) -> MountCheck {
        let mount = self.settings.mount.trim_matches('/');
        let token = match self.token().await {
            Ok(token) => token,
            Err(e) => return MountCheck::Unknown(format!("no OpenBao token: {e}")),
        };
        let response = match self
            .http
            .get(format!("{}/v1/sys/internal/ui/mounts/{mount}", self.addr))
            .header("X-Vault-Token", token)
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => {
                return MountCheck::Unknown(format!("OpenBao is unreachable: {}", e.without_url()));
            }
        };
        match response.status().as_u16() {
            200 => {}
            // OpenBao answers 403 for a mount that does not exist, never 404: a 404 comes from
            // something in front of it (a proxy or ingress whose route is not loaded yet, a wrong
            // address) and says nothing about the mount.
            404 => {
                return MountCheck::Unknown(format!(
                    "reading mount `{mount}` answered 404, which OpenBao does not answer there \
                     (a proxy in front of it, or a wrong address)"
                ));
            }
            403 => {
                return MountCheck::Unknown(format!(
                    "the token may not read the details of mount `{mount}` \
                     (sys/internal/ui/mounts/{mount})"
                ));
            }
            status => {
                return MountCheck::Unknown(format!("reading mount `{mount}` answered {status}"));
            }
        }
        let body: Value = match response.json().await {
            Ok(body) => body,
            Err(e) => {
                return MountCheck::Unknown(format!(
                    "reading mount `{mount}`: {}",
                    e.without_url()
                ));
            }
        };
        let Some(kind) = body.pointer("/data/type").and_then(Value::as_str) else {
            return MountCheck::Unknown(format!("reading mount `{mount}`: no engine type"));
        };
        // A KV engine mounted without options is version 1.
        let version = body
            .pointer("/data/options/version")
            .and_then(Value::as_str)
            .unwrap_or("1");
        if kind == "kv" && version == "2" {
            MountCheck::KvV2
        } else {
            MountCheck::Not(format!(
                "mount `{mount}` is a `{kind}` engine of version {version}; the OpenBao backend \
                 needs a KV version 2 engine (its erase destroys every version of a value)"
            ))
        }
    }

    /// What the backend knows of its mount now.
    fn known(&self) -> Known {
        self.mount
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Records a definite answer ([`Known::KvV2`] or [`Known::Not`]). "Not version 2" is never
    /// replaced (spec 081).
    fn learn(&self, learnt: Known) {
        let mut known = self.mount.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(*known, Known::Not(_)) {
            *known = learnt;
        }
    }

    /// Records a write answered as a success without a version: the mount
    /// is not known to be version 2. Said once in the log, with what the operator can do. It
    /// replaces no definite answer, and does not overrule an assertion.
    fn note_unversioned(&self, why: &str) {
        let mount = &self.settings.mount;
        let mut known = self.mount.lock().unwrap_or_else(PoisonError::into_inner);
        match &*known {
            Known::Unknown => {
                *known = Known::Unversioned(why.to_owned());
                tracing::warn!(
                    plugin = MANIFEST.id.as_str(),
                    mount = %mount,
                    reason = why,
                    "OpenBao answered a write without the version a KV version 2 engine answers \
                     with: the mount may be a KV version 1 engine, or something in front of \
                     OpenBao drops the answer. Writing and reading go on; deleting and erasing \
                     are refused until the mount check answers. Let the platform's token read \
                     `sys/internal/ui/mounts/<mount>`, or, only if the mount is a KV version 2 \
                     engine, set `kv_version: 2` in the settings"
                );
            }
            Known::Asserted(None) => {
                *known = Known::Asserted(Some(why.to_owned()));
                tracing::warn!(
                    plugin = MANIFEST.id.as_str(),
                    mount = %mount,
                    reason = why,
                    "OpenBao answered a write without the version a KV version 2 engine answers \
                     with, while the settings assert `kv_version: 2`: the assertion stands, so \
                     deleting and erasing go on. If the mount is in fact a KV version 1 engine, \
                     a delete or an erase there reports success and destroys nothing: check the \
                     mount, and remove `kv_version` unless it is a KV version 2 engine"
                );
            }
            Known::Asserted(Some(_)) | Known::KvV2 | Known::Unversioned(_) | Known::Not(_) => {}
        }
    }

    /// Whether the mount is known to be KV version 2 (or asserted so), checking it now when it is
    /// not known. A definite answer, either way, is remembered.
    async fn mount_is_kv_v2(&self) -> Result<(), Unverified> {
        let unversioned = match self.known() {
            Known::KvV2 | Known::Asserted(_) => return Ok(()),
            Known::Not(why) => return Err(Unverified::Not(why)),
            Known::Unknown => None,
            Known::Unversioned(why) => Some(why),
        };
        match self.check_mount().await {
            MountCheck::KvV2 => self.learn(Known::KvV2),
            MountCheck::Not(why) => self.learn(Known::Not(why)),
            MountCheck::Unknown(why) => {
                return Err(Unverified::Unknown(match unversioned {
                    Some(write) => format!("{why}; {write}"),
                    None => why,
                }));
            }
        }
        match self.known() {
            Known::Not(why) => Err(Unverified::Not(why)),
            Known::KvV2 | Known::Asserted(_) | Known::Unknown | Known::Unversioned(_) => Ok(()),
        }
    }

    /// The error for a value not `not_done` (written, deleted, erased) because of what the mount
    /// is known to be.
    fn refusal(&self, unverified: Unverified, not_done: &str) -> SecretsError {
        let mount = &self.settings.mount;
        upstream(match unverified {
            Unverified::Not(why) => format!(
                "mount `{mount}` answered that it is not a KV version 2 engine ({why}); the value \
                 is not {not_done}: nothing is written, deleted or erased there until the mount \
                 is a KV version 2 engine and the platform restarts"
            ),
            Unverified::Unknown(why) => format!(
                "mount `{mount}` is not known to be a KV version 2 engine ({why}); the value is \
                 not {not_done}: deleting and erasing wait until the mount answers that it is one \
                 (a write answered with its version, a later check, or `kv_version: 2` in the \
                 settings), while writing and reading go on"
            ),
        })
    }

    /// The error `delete` and `erase` answer, sending nothing, while the mount is not known to be
    /// KV version 2: on a version 1 mount a metadata delete answers 204 and destroys nothing, so
    /// an unset or an erase would report success while the value stays.
    ///
    /// `set` is not held back by an unknown mount:
    /// behind a proxy that blocks `/v1/sys/` the mount's details never answer, and holding writes
    /// back there would stop every secret write on a mount that is in fact version 2. A write
    /// verifies the mount by its own answer instead (see [`OpenBao::set`]).
    async fn deletable(&self, not_done: &str) -> Result<(), SecretsError> {
        self.mount_is_kv_v2()
            .await
            .map_err(|unverified| self.refusal(unverified, not_done))
    }

    async fn keys(&self, path: &str) -> Result<Vec<String>, SecretsError> {
        let list = reqwest::Method::from_bytes(b"LIST").map_err(upstream)?;
        Ok(self
            .call(list, &format!("metadata/{path}"), None)
            .await?
            .and_then(|v| {
                v["data"]["keys"].as_array().map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
            })
            .unwrap_or_default())
    }
}

#[async_trait]
impl SecretsBackend for OpenBao {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::ids::OPENBAO
    }

    fn readable(&self) -> bool {
        true
    }

    fn addresses_slots(&self) -> bool {
        true
    }

    /// Spec 035 / H14: `<mount>/data/<prefix>/<address>`, `{"value": …}`, as the module says.
    fn kv_location(&self) -> Option<ever_one_secrets_api::KvLocation> {
        Some(ever_one_secrets_api::KvLocation {
            mount: self.settings.mount.clone(),
            prefix: self.settings.prefix.clone(),
        })
    }

    async fn list(
        &self,
        target: &SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        let base = self.base(target)?;
        let envs = match environment {
            Some(env) => vec![segment(env)?.to_owned()],
            None => self
                .keys(&base)
                .await?
                .into_iter()
                .filter_map(|k| k.strip_suffix('/').map(str::to_owned))
                .collect(),
        };
        let mut out = Vec::new();
        for env in envs {
            for name in self.keys(&format!("{base}/{env}")).await? {
                if name.ends_with('/') {
                    continue;
                }
                out.push(SecretMeta {
                    name,
                    environment: env.clone(),
                    readable: true,
                    updated_at: None,
                });
            }
        }
        out.sort_by(|a, b| (&a.name, &a.environment).cmp(&(&b.name, &b.environment)));
        Ok(out)
    }

    /// Writes `POST <mount>/data/…` (spec 081), and learns the mount from
    /// the write's own answer: nothing else is written, and no secret's path is ever deleted, to
    /// find it out. `200` with `data.version` marks the mount "KV version 2"; a success without
    /// one is stored all the same (a version 1 engine keeps it at the literal path, where a read
    /// finds it) and leaves deleting and erasing refused; an error teaches
    /// nothing. A `404` is no write (no engine serves the path). Only a mount check that could be
    /// read and said "not version 2" stops writes: nothing is sent then.
    ///
    /// A write waits for nothing but its own answer (the client's timeout): no lock, and no other
    /// request first.
    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        self.set_versioned(target, environment, name, value)
            .await
            .map(drop)
    }

    /// The write of [`OpenBao::set`], answering the version it made (`data.version`, which only
    /// KV version 2 answers with): a variable hosted here pins it, so a set or a rotation records
    /// the value it replaces and a run going keeps that value hidden (spec 082 / H61). A
    /// write answered without one makes none known: the variable pins none and says that a change
    /// does not hide the value it replaces from runs already going.
    async fn set_versioned(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<Option<String>, SecretsError> {
        let path = self.data_path(target, environment, name)?;
        if let Known::Not(why) = self.known() {
            return Err(self.refusal(Unverified::Not(why), "written"));
        }
        let answer = self
            .call(
                reqwest::Method::POST,
                &path,
                Some(json!({"data": {"value": value.expose()}})),
            )
            .await?;
        match answer.as_ref().map(version_made) {
            None => Err(upstream(format!(
                "OpenBao answered 404 to a write: no engine serves mount `{}` there (a wrong mount \
                 or namespace); the value is not written",
                self.settings.mount
            ))),
            Some(Some(version)) => {
                self.learn(Known::KvV2);
                Ok(Some(version.to_string()))
            }
            Some(None) => {
                self.note_unversioned(
                    "a write was answered as a success without the version a KV version 2 engine \
                     answers with",
                );
                Ok(None)
            }
        }
    }

    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        // The metadata goes with the value, so a delete already removes every version here.
        let path = self.metadata_path(target, environment, name)?;
        self.deletable("deleted").await?;
        Ok(self
            .call(reqwest::Method::DELETE, &path, None)
            .await?
            .is_some())
    }

    /// KV v2 keeps every version of an entry until its metadata goes: `DELETE <mount>/metadata/…`
    /// destroys the entry with all its versions (spec 081 / H60: a disconnected account's
    /// credential leaves nothing behind).
    ///
    /// OpenBao answers that delete with 204 whether or not the entry was there (so a second erase
    /// is no error), and with 404 only when no KV v2 engine serves the path: a wrong mount or
    /// namespace. A 404 is therefore an error, never an erased value (spec 081): the caller
    /// keeps what it would otherwise forget and tries again. Whether there was an entry
    /// (`false` when there was none) is read from its folder's listing first; when the listing
    /// cannot be read, it is taken to have been there.
    ///
    /// Nothing is erased, and the answer is an error, until the mount has answered "KV version
    /// 2" (checked at start-up and again here until it passes; see
    /// [`OpenBao::deletable`]).
    async fn erase(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        let path = self.metadata_path(target, environment, name)?;
        let folder = format!("{}/{}", self.base(target)?, segment(environment)?);
        self.deletable("erased").await?;
        let existed = self
            .keys(&folder)
            .await
            .map_or(true, |keys| keys.iter().any(|k| k == name));
        match self.call(reqwest::Method::DELETE, &path, None).await? {
            Some(_) => Ok(existed),
            None => Err(upstream(format!(
                "OpenBao answered 404 to deleting a value's metadata: no KV v2 engine serves \
                 mount `{}` there (a wrong mount or namespace); the value is not erased",
                self.settings.mount
            ))),
        }
    }

    fn erases_versions(&self) -> bool {
        true
    }

    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        let base = format!("{}/{}", self.base(target)?, segment(environment)?);
        let mut out = BTreeMap::new();
        for name in names {
            let Some(v) = self
                .call(
                    reqwest::Method::GET,
                    &format!("data/{base}/{}", segment(name)?),
                    None,
                )
                .await?
            else {
                continue;
            };
            if let Some(value) = v["data"]["data"]["value"].as_str() {
                out.insert(name.clone(), SecretValue::new(value));
            }
        }
        Ok(out)
    }

    /// The version a value has now: what a read answers (`data.metadata.version`, which only KV
    /// version 2 answers with), so a release pins it (spec 082 / H61). `None` when there is
    /// no value or no version is answered, and, without asking, while the mount is not known to
    /// be KV version 2 (nor asserted so): a release then pins none and reads the current value.
    ///
    /// A version that cannot be read pins none rather than fail the release: it is
    /// logged without the value's path or the error's text, which names the address called.
    async fn current_version(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<Option<String>, SecretsError> {
        let path = self.data_path(target, environment, name)?;
        if !matches!(self.known(), Known::KvV2 | Known::Asserted(_)) {
            return Ok(None);
        }
        match self.call(reqwest::Method::GET, &path, None).await {
            Ok(answer) => Ok(answer
                .and_then(|v| v.pointer("/data/metadata/version").and_then(Value::as_u64))
                .map(|version| version.to_string())),
            Err(e) => {
                let why = match e {
                    SecretsError::TokenUnavailable(_) => "the token was refused or unavailable",
                    _ => "OpenBao did not answer the read",
                };
                tracing::warn!(
                    plugin = MANIFEST.id.as_str(),
                    mount = %self.settings.mount,
                    reason = why,
                    "a value's current version could not be read: the release pins no version \
                     of it and reads its current value"
                );
                Ok(None)
            }
        }
    }

    /// A value at `version` (`GET <mount>/data/…?version=N`); `None` when that version is gone:
    /// never made, deleted or erased (a read of it answers 404), or not a version KV version 2
    /// makes (a number from 1; nothing is sent then). Refused until the mount is known to be KV
    /// version 2, or asserted so ([`OpenBao::mount_is_kv_v2`]): a version 1 engine answers its
    /// one value whatever the version asked. The resolver then reads the current value, as for a
    /// backend without versions (spec 082 / H61).
    async fn resolve_version(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<SecretValue>, SecretsError> {
        let path = self.data_path(target, environment, name)?;
        if let Err(Unverified::Unknown(why) | Unverified::Not(why)) = self.mount_is_kv_v2().await {
            return Err(SecretsError::Unsupported(format!(
                "this OpenBao mount is not known to keep versions (KV version 2): {why}"
            )));
        }
        let Some(version) = version.parse::<u64>().ok().filter(|v| *v > 0) else {
            return Ok(None);
        };
        Ok(self
            .call(
                reqwest::Method::GET,
                &format!("{path}?version={version}"),
                None,
            )
            .await?
            .and_then(|v| v["data"]["data"]["value"].as_str().map(SecretValue::new)))
    }
}

/// The plugin.
#[derive(Default)]
pub struct OpenBaoSecretsPlugin;

impl OpenBaoSecretsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

/// The backend at `addr`. It does not start only when its mount definitely is not a KV version 2
/// engine (see [`OpenBao::check_mount`]). When OpenBao cannot say (sealed
/// or unreachable while the cluster comes up, a refusal, a login failing, a 404 from a proxy in
/// front of it), it starts with a warning, writes and reads go on, and `delete` and `erase` are
/// refused and check again until the answer comes: a platform that boots before its OpenBao is
/// unsealed does not crash-loop, and one whose `/v1/sys/` is blocked still writes. A write answered
/// with its version, or a later check, then says what the mount is.
///
/// With `kv_version: 2` in the settings, a mount that cannot say is taken as KV version 2, so
/// deleting and erasing go on at once. A definite answer still wins over the assertion: a mount
/// that answers "version 1" here does not start, and a write answered with its version confirms
/// it; a write answered without a version does not overrule it (a version 2 mount behind
/// something that drops a write's answer is what the assertion is for), and it is logged once as
/// a warning.
async fn started(addr: &str, settings: Settings) -> PluginResult<OpenBao> {
    let http = reqwest::Client::builder()
        .timeout(CALL_TIMEOUT)
        .build()
        .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
    let asserted = settings.kv_version == Some(2);
    let backend = OpenBao {
        http,
        addr: addr.trim_end_matches('/').to_owned(),
        settings,
        token: Mutex::new(None),
        login: std::sync::Mutex::new(None),
        timeout: CALL_TIMEOUT,
        mount: std::sync::Mutex::new(Known::Unknown),
    };
    let check = tokio::time::timeout(START_CHECK, backend.check_mount())
        .await
        .unwrap_or_else(|_| {
            MountCheck::Unknown(format!(
                "no answer within {} seconds",
                START_CHECK.as_secs()
            ))
        });
    match check {
        MountCheck::KvV2 => backend.learn(Known::KvV2),
        MountCheck::Not(why) => return Err(PluginError::init(MANIFEST.id, why)),
        MountCheck::Unknown(why) if asserted => {
            backend.learn(Known::Asserted(None));
            tracing::info!(
                plugin = MANIFEST.id.as_str(),
                mount = %backend.settings.mount,
                reason = %why,
                "OpenBao could not say whether its mount is a KV version 2 engine; the settings \
                 assert it (`kv_version: 2`): writing, reading, deleting and erasing go on"
            );
        }
        MountCheck::Unknown(why) => tracing::warn!(
            plugin = MANIFEST.id.as_str(),
            mount = %backend.settings.mount,
            reason = %why,
            "OpenBao could not say whether its mount is a KV version 2 engine; starting: writing \
             and reading go on, deleting and erasing are refused until a write answered with its \
             version or a later check says it is one (or the settings assert `kv_version: 2`)"
        ),
    }
    Ok(backend)
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    let settings: Settings =
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?;
    match settings.kv_version {
        None | Some(2) => Ok(settings),
        Some(other) => Err(PluginError::config(
            MANIFEST.id,
            format!(
                "`kv_version: {other}` cannot be asserted: the OpenBao backend needs a KV version \
                 2 engine (`kv_version: 2`)"
            ),
        )),
    }
}

#[async_trait]
impl Plugin for OpenBaoSecretsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = settings(cx.config())?;
        // Spec H09 decision 19: bindable by a workspace whether or not the operator configured
        // an OpenBao of the installation's own.
        if let Some(managers) = cx.resources().get::<ExternalManagers>() {
            let loopback = on_loopback(
                cx.resources()
                    .get::<ever_one_http_api::PublicUrl>()
                    .as_ref(),
            );
            let manager = manager::OpenBaoManager::new(
                loopback,
                settings.allow_private,
                Duration::from_secs(15),
            )
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
            managers
                .register(Arc::new(manager))
                .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        }
        let Some(addr) = settings
            .addr
            .clone()
            .or_else(|| ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_OPENBAO_ADDR").ok())
            .filter(|a| !a.is_empty())
        else {
            return Ok(());
        };
        let backend = started(&addr, settings).await?;
        cx.resources()
            .require::<SecretsBackends>(MANIFEST.id)?
            .register(Arc::new(backend))
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

/// Whether the installation answers on loopback, by its own rule of "this machine"
/// (`PublicUrl::is_loopback`): a user name in front of the host is not loopback, so
/// `http://localhost:80@evil.example.com` is not.
fn on_loopback(public_url: Option<&ever_one_http_api::PublicUrl>) -> bool {
    public_url.is_some_and(ever_one_http_api::PublicUrl::is_loopback)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "assertions in tests are the point"
)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use ever_one_core::WorkspaceId;
    use ever_one_secrets_api::{
        SLOT_ENVIRONMENT, SecretTarget, SecretValue, SecretsBackend, SecretsError,
    };

    #[test]
    fn path_segments_cannot_escape() {
        assert!(super::segment("DATABASE_URL").is_ok());
        assert!(super::segment("..").is_err());
        assert!(super::segment("a/b").is_err());
        assert!(super::segment("").is_err());
    }

    /// The requests a stand-in saw: each request line and its token header.
    type Seen = Arc<Mutex<Vec<(String, String)>>>;

    /// A stand-in OpenBao on a loopback port: it records each request's line and token header and
    /// answers each request with the status and body a test gives it, by `"METHOD /path"` or by
    /// path alone (404 with no body otherwise, as a KV version 2 read of a missing key answers).
    /// A write to `data/…` it answers with a 2xx is kept: a later read of that path answers the
    /// written value, as KV version 2 does. A test that means a mount that does not exist answers
    /// its details with 403, as OpenBao does.
    fn stand_in(answers: &[(&str, u16, &str)]) -> (String, Seen) {
        let (addr, seen, _) = changing_stand_in(answers);
        (addr, seen)
    }

    /// What a stand-in answers, which a test may change while the stand-in runs.
    type Answers = Arc<Mutex<Vec<(String, u16, String)>>>;

    /// [`stand_in`], with its answers in the test's hands (an OpenBao unsealed later).
    fn changing_stand_in(answers: &[(&str, u16, &str)]) -> (String, Seen, Answers) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let shared: Answers = Arc::new(Mutex::new(
            answers
                .iter()
                .map(|(p, s, b)| ((*p).to_owned(), *s, (*b).to_owned()))
                .collect(),
        ));
        let answers = shared.clone();
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let (mut token, mut length) = (String::new(), 0);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        if name.eq_ignore_ascii_case("x-vault-token") {
                            value.trim().clone_into(&mut token);
                        } else if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut sent = vec![0; length];
                reader.read_exact(&mut sent).unwrap();
                let line = line.trim().to_owned();
                let mut words = line.split(' ');
                let method = words.next().unwrap_or_default();
                let path = words.next().unwrap_or_default();
                let (status, body) = answers
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(key, _, _)| key == path || *key == format!("{method} {path}"))
                    .map_or((404, String::new()), |(_, s, b)| (*s, b.clone()));
                if method == "POST"
                    && path.starts_with("/v1/secret/data/")
                    && (200..300).contains(&status)
                {
                    let written: serde_json::Value = serde_json::from_slice(&sent).unwrap();
                    let kept = serde_json::json!({"data": {"data": written["data"]}});
                    answers
                        .lock()
                        .unwrap()
                        .insert(0, (format!("GET {path}"), 200, kept.to_string()));
                }
                log.lock().unwrap().push((line, token));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (addr, seen, shared)
    }

    /// A backend at `addr` whose token is already in hand (the Kubernetes login's cache).
    fn bao(addr: String) -> super::OpenBao {
        super::OpenBao {
            http: reqwest::Client::new(),
            settings: super::Settings {
                kubernetes: Some(super::KubeAuth {
                    role: "ever-one".into(),
                    mount: "kubernetes".into(),
                    jwt_path: None,
                }),
                ..super::Settings::default()
            },
            addr,
            token: tokio::sync::Mutex::new(Some((
                "test-token".into(),
                Instant::now() + Duration::from_secs(600),
            ))),
            login: std::sync::Mutex::new(None),
            timeout: super::CALL_TIMEOUT,
            // Its mount already answered "KV version 2".
            mount: std::sync::Mutex::new(super::Known::KvV2),
        }
    }

    fn slot(workspace: WorkspaceId) -> SecretTarget {
        SecretTarget {
            workspace,
            project: None,
            actor: None,
            slot: Some("acc_x".into()),
        }
    }

    /// Spec 081: `erase` destroys a KV v2 entry with every version by
    /// deleting its metadata, at the value's own address, with the token. Whether there was one
    /// is read from its folder's listing first (`false` when the listing does not name it), and
    /// a name that would leave its address sends nothing.
    #[tokio::test]
    async fn erase_deletes_the_metadata_of_the_value_with_every_version() {
        let workspace = WorkspaceId::new();
        let folder = format!("/v1/secret/metadata/ever-one/{workspace}/acc_x/_");
        let path = format!("{folder}/token");
        let other = format!("{folder}/other");
        let (addr, seen) = stand_in(&[
            (
                &format!("LIST {folder}"),
                200,
                r#"{"data":{"keys":["token"]}}"#,
            ),
            (&format!("DELETE {path}"), 204, ""),
            (&format!("DELETE {other}"), 204, ""),
        ]);
        let backend = bao(addr);
        assert!(backend.erases_versions());
        let target = slot(workspace);
        assert!(
            backend
                .erase(&target, SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        assert!(
            !backend
                .erase(&target, SLOT_ENVIRONMENT, "other")
                .await
                .unwrap(),
            "none there, and erasing it is no error"
        );
        let seen = seen.lock().unwrap().clone();
        let token = "test-token".to_owned();
        assert_eq!(
            seen,
            [
                (format!("LIST {folder} HTTP/1.1"), token.clone()),
                (format!("DELETE {path} HTTP/1.1"), token.clone()),
                (format!("LIST {folder} HTTP/1.1"), token.clone()),
                (format!("DELETE {other} HTTP/1.1"), token),
            ]
        );
        // A name that would leave its address is refused before any request.
        assert!(matches!(
            backend.erase(&target, SLOT_ENVIRONMENT, "../x").await,
            Err(SecretsError::Other(_))
        ));
    }

    /// Spec 081: OpenBao answers a delete of metadata with 204 whether or not the entry
    /// was there, and with 404 only when no KV v2 engine serves the path (a wrong mount or
    /// namespace). So a 404 is an error, never an erased credential: the caller keeps the
    /// connection for the prune job. Control: the same erase at a mount that answers, twice, is
    /// no error either time (idempotent); the folder no longer lists it, so there was none.
    #[tokio::test]
    async fn erase_at_a_mount_that_does_not_answer_is_not_an_erase() {
        let workspace = WorkspaceId::new();
        // Nothing answers at this mount: every request is a 404.
        let (addr, _) = stand_in(&[]);
        let backend = bao(addr);
        let wrong = backend
            .erase(&slot(workspace), SLOT_ENVIRONMENT, "token")
            .await;
        assert!(matches!(wrong, Err(SecretsError::Other(_))), "{wrong:?}");

        let path = format!("/v1/secret/metadata/ever-one/{workspace}/acc_x/_/token");
        let (addr, _) = stand_in(&[(&format!("DELETE {path}"), 204, "")]);
        let backend = bao(addr);
        for _ in 0..2 {
            assert!(
                !backend
                    .erase(&slot(workspace), SLOT_ENVIRONMENT, "token")
                    .await
                    .unwrap()
            );
        }
    }

    /// A stand-in's answer to the Kubernetes login.
    const LOGIN: (&str, u16, &str) = (
        "POST /v1/auth/kubernetes/login",
        200,
        r#"{"auth":{"client_token":"test-token","lease_duration":600}}"#,
    );

    /// Settings that log in with Kubernetes auth, and the service-account token file they read
    /// (written fresh; the test removes it).
    fn kube_settings(tag: &str) -> (std::path::PathBuf, super::Settings) {
        let jwt = std::env::temp_dir().join(format!(
            "bao-jwt-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&jwt, "service-account-jwt").unwrap();
        let settings = super::Settings {
            kubernetes: Some(super::KubeAuth {
                role: "ever-one".into(),
                mount: "kubernetes".into(),
                jwt_path: Some(jwt.to_string_lossy().into_owned()),
            }),
            ..super::Settings::default()
        };
        (jwt, settings)
    }

    /// The backend does not start on a mount that definitely is not KV
    /// version 2. On a version 1 mount a metadata delete answers 204 and destroys nothing, so an
    /// erase would be reported done while the value stays: the plugin refuses to start there,
    /// and where the mount is another engine. Only a `200` naming the engine is such an answer: a
    /// mount whose details cannot be read is not, nor is a 404, which
    /// OpenBao does not answer there (both in the next test). Control: a KV
    /// version 2 mount starts, the check is one read of the mount's details with the backend's
    /// token, and an erase is made at once, with no second check.
    #[tokio::test]
    async fn the_backend_starts_only_on_a_kv_version_2_mount() {
        let (jwt, kube) = kube_settings("start");
        let settings = || kube.clone();
        let login = LOGIN;
        let mounts = "GET /v1/sys/internal/ui/mounts/secret";
        let workspace = WorkspaceId::new();
        let folder = format!("/v1/secret/metadata/ever-one/{workspace}/acc_x/_");
        let list = format!("LIST {folder}");
        let delete = format!("DELETE {folder}/token");
        let start = |answer: Option<(u16, &'static str)>| {
            let mut answers = vec![
                login,
                (list.as_str(), 200, r#"{"data":{"keys":["token"]}}"#),
                (delete.as_str(), 204, ""),
            ];
            if let Some((status, body)) = answer {
                answers.push((mounts, status, body));
            }
            let (addr, seen) = stand_in(&answers);
            let settings = settings();
            async move { (super::started(&addr, settings).await, seen) }
        };

        let (started, seen) = start(Some((
            200,
            r#"{"data":{"type":"kv","path":"secret/","options":{"version":"2"}}}"#,
        )))
        .await;
        let backend = started.unwrap();
        assert_eq!(
            seen.lock().unwrap().last().unwrap(),
            &(format!("{mounts} HTTP/1.1"), "test-token".to_owned())
        );
        assert!(
            backend
                .erase(&slot(workspace), SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        let lines: Vec<String> = seen.lock().unwrap().iter().map(|s| s.0.clone()).collect();
        assert_eq!(
            lines[lines.len() - 3..],
            [
                format!("{mounts} HTTP/1.1"),
                format!("{list} HTTP/1.1"),
                format!("{delete} HTTP/1.1")
            ],
            "the erase is made with no second check"
        );

        for (answer, why) in [
            (
                Some((
                    200,
                    r#"{"data":{"type":"kv","path":"secret/","options":{"version":"1"}}}"#,
                )),
                "version 1",
            ),
            (
                Some((
                    200,
                    r#"{"data":{"type":"kv","path":"secret/","options":null}}"#,
                )),
                "version 1",
            ),
            (
                Some((200, r#"{"data":{"type":"generic","path":"secret/"}}"#)),
                "`generic` engine",
            ),
            (
                Some((200, r#"{"data":{"type":"transit","path":"secret/"}}"#)),
                "`transit` engine",
            ),
        ] {
            let (started, _) = start(answer).await;
            let error = started.map(|_| ()).expect_err(why).to_string();
            assert!(error.contains(why), "{why}: {error}");
        }
        let _ = std::fs::remove_file(&jwt);
    }

    /// An OpenBao that cannot say what its mount is at start-up
    /// (here sealed; the other cases are in the next tests) does not stop the platform: the
    /// backend starts and reads go on as before. `erase` and `delete` answer an error, and send
    /// nothing, until the mount is known to be KV version 2 (on a version 1
    /// mount a metadata delete destroys nothing). That is checked again at each of them until it
    /// passes. Control: once the mount answers "KV version 2", the delete and the erase are made.
    /// (`set` waits for no check: the last test.)
    #[tokio::test]
    async fn an_openbao_that_cannot_answer_at_start_starts_and_erases_only_once_checked() {
        let (jwt, kube) = kube_settings("b2");
        let settings = || kube.clone();
        let login = LOGIN;
        let mounts = "GET /v1/sys/internal/ui/mounts/secret";
        let workspace = WorkspaceId::new();
        let folder = format!("/v1/secret/metadata/ever-one/{workspace}/acc_x/_");
        let metadata = format!("{folder}/token");
        let value = format!("/v1/secret/data/ever-one/{workspace}/acc_x/_/token");

        // Sealed: the mount's details answer 503.
        let (addr, seen, answers) = changing_stand_in(&[
            login,
            (mounts, 503, r#"{"errors":["Vault is sealed"]}"#),
            (
                &format!("GET {value}"),
                200,
                r#"{"data":{"data":{"value":"kept"}}}"#,
            ),
        ]);
        let backend = super::started(&addr, settings())
            .await
            .expect("an OpenBao that is sealed at start-up does not stop the platform");
        let read = backend
            .resolve(&slot(workspace), SLOT_ENVIRONMENT, &["token".to_owned()])
            .await
            .unwrap();
        assert_eq!(read["token"].expose(), "kept", "reads go on as before");
        let refused = backend
            .erase(&slot(workspace), SLOT_ENVIRONMENT, "token")
            .await
            .expect_err("no erase on a mount not known to be KV version 2");
        assert!(refused.to_string().contains("not erased"), "{refused}");
        // Nor is a value deleted: an unset never reports success while
        // the value stays.
        let refused = backend
            .delete(&slot(workspace), SLOT_ENVIRONMENT, "token")
            .await
            .expect_err("no delete on a mount not known to be KV version 2");
        assert!(refused.to_string().contains("not deleted"), "{refused}");
        assert!(!deleted(&seen), "nothing was deleted");

        // Unsealed: the next delete checks the mount, finds KV version 2, and deletes; the erase
        // follows with no second check.
        {
            let mut answers = answers.lock().unwrap();
            answers.retain(|(key, _, _)| key != mounts);
            answers.push((
                mounts.to_owned(),
                200,
                r#"{"data":{"type":"kv","path":"secret/","options":{"version":"2"}}}"#.to_owned(),
            ));
            answers.push((
                format!("LIST {folder}"),
                200,
                r#"{"data":{"keys":["token"]}}"#.to_owned(),
            ));
            answers.push((format!("DELETE {metadata}"), 204, String::new()));
        }
        assert!(
            backend
                .delete(&slot(workspace), SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        assert!(deleted(&seen));
        assert!(
            backend
                .erase(&slot(workspace), SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        let _ = std::fs::remove_file(&jwt);
    }

    /// Whether a stand-in saw a delete.
    fn deleted(seen: &Seen) -> bool {
        seen.lock()
            .unwrap()
            .iter()
            .any(|(line, _)| line.starts_with("DELETE "))
    }

    /// Whether a stand-in saw a write under the mount.
    fn wrote(seen: &Seen) -> bool {
        seen.lock()
            .unwrap()
            .iter()
            .any(|(line, _)| line.starts_with("POST /v1/secret/"))
    }

    /// An OpenBao whose mount's details give no answer at start-up does not stop the platform,
    /// and erases nothing. Unreachable; its login failing; the details refused, which is also
    /// what OpenBao answers for a mount that does not exist (403: it does not say whether one
    /// does); or a 404, which OpenBao does not answer
    /// there: a proxy or ingress in front of it whose route is not loaded yet, or a wrong address.
    #[tokio::test]
    async fn an_openbao_whose_mount_cannot_be_read_starts_and_erases_nothing() {
        let (jwt, kube) = kube_settings("b2-unknown");
        let settings = || kube.clone();
        let (login, mounts) = (LOGIN, "GET /v1/sys/internal/ui/mounts/secret");
        let workspace = WorkspaceId::new();

        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let backend = super::started(&closed, settings())
            .await
            .expect("an OpenBao that is unreachable at start-up does not stop the platform");
        assert!(
            backend
                .erase(&slot(workspace), SLOT_ENVIRONMENT, "token")
                .await
                .is_err()
        );

        for (answers, why) in [
            (
                vec![("POST /v1/auth/kubernetes/login", 500, "{}")],
                "a failing login",
            ),
            (
                vec![login, (mounts, 403, r#"{"errors":["permission denied"]}"#)],
                "no mount there, or a refusal to read it (403)",
            ),
            (
                vec![login, (mounts, 404, "404 page not found")],
                "a 404 from in front of OpenBao",
            ),
        ] {
            let (addr, seen) = stand_in(&answers);
            let backend = super::started(&addr, settings())
                .await
                .unwrap_or_else(|e| panic!("{why}: did not start: {e}"));
            let refused = backend
                .erase(&slot(workspace), SLOT_ENVIRONMENT, "token")
                .await
                .expect_err(why);
            assert!(
                refused.to_string().contains("not erased"),
                "{why}: {refused}"
            );
            assert!(!deleted(&seen), "{why}: nothing was deleted");
        }
        let _ = std::fs::remove_file(&jwt);
    }

    /// `set` waits for no mount check. Behind
    /// a proxy that blocks `/v1/sys/` (a common hardening rule) the mount's details never answer,
    /// while the login and the mount's own paths work. Deleting and erasing are refused, sending
    /// nothing, until the mount is known to be KV version 2, because on a version 1 mount a
    /// metadata delete answers 204 and destroys nothing. The refusal says what is refused and that
    /// writing and reading go on. Values are written and read back. A write verifies the
    /// mount by its own answer: KV version 2 answers it with `data.version`, so after it the
    /// delete and the erase go through with no further check (the stand-in's `sys/` still refuses).
    #[tokio::test]
    async fn an_openbao_whose_mount_check_is_blocked_writes_and_reads_and_deletes_once_a_write_verifies_it()
     {
        let (jwt, kube) = kube_settings("sys-blocked");
        let mounts = "GET /v1/sys/internal/ui/mounts/secret";
        let workspace = WorkspaceId::new();
        let target = slot(workspace);
        let folder = format!("/v1/secret/metadata/ever-one/{workspace}/acc_x/_");
        let value = format!("/v1/secret/data/ever-one/{workspace}/acc_x/_/token");
        for (status, body, why) in [
            (
                403,
                r#"{"errors":["permission denied"]}"#,
                "sys/ refused (403)",
            ),
            (404, "404 page not found", "sys/ not routed (404)"),
        ] {
            let (addr, seen) = stand_in(&[
                LOGIN,
                (mounts, status, body),
                (&format!("POST {value}"), 200, r#"{"data":{"version":1}}"#),
                (
                    &format!("LIST {folder}"),
                    200,
                    r#"{"data":{"keys":["token"]}}"#,
                ),
                (&format!("DELETE {folder}/token"), 204, ""),
            ]);
            let backend = super::started(&addr, kube.clone())
                .await
                .unwrap_or_else(|e| panic!("{why}: did not start: {e}"));

            let refused = backend
                .delete(&target, SLOT_ENVIRONMENT, "token")
                .await
                .expect_err(why)
                .to_string();
            assert!(refused.contains("not deleted"), "{why}: {refused}");
            assert!(
                refused.contains("writing and reading go on"),
                "{why}: {refused}"
            );
            let refused = backend
                .erase(&target, SLOT_ENVIRONMENT, "token")
                .await
                .expect_err(why)
                .to_string();
            assert!(refused.contains("not erased"), "{why}: {refused}");
            assert!(!deleted(&seen), "{why}: nothing was deleted");

            backend
                .set(
                    &target,
                    SLOT_ENVIRONMENT,
                    "token",
                    &SecretValue::new("written-now"),
                )
                .await
                .unwrap_or_else(|e| panic!("{why}: the write was refused: {e}"));
            assert!(wrote(&seen), "{why}: the write was sent");
            let read = backend
                .resolve(&target, SLOT_ENVIRONMENT, &["token".to_owned()])
                .await
                .unwrap();
            assert_eq!(read["token"].expose(), "written-now", "{why}: read back");

            // The write's answer named its version: deleting and erasing go through.
            let checked = checks(&seen);
            assert!(
                backend
                    .delete(&target, SLOT_ENVIRONMENT, "token")
                    .await
                    .unwrap(),
                "{why}"
            );
            assert!(deleted(&seen), "{why}: the delete was sent");
            assert!(
                backend
                    .erase(&target, SLOT_ENVIRONMENT, "token")
                    .await
                    .unwrap(),
                "{why}"
            );
            assert_eq!(
                checks(&seen),
                checked,
                "{why}: no mount check after the write"
            );
        }
        let _ = std::fs::remove_file(&jwt);
    }

    /// Settings read from a config as an operator writes it, with Kubernetes auth reading `jwt`.
    fn configured(jwt: &std::path::Path, extra: &serde_json::Value) -> super::Settings {
        let mut config = serde_json::json!({ "kubernetes": {
            "role": "ever-one", "mount": "kubernetes", "jwt_path": jwt.to_string_lossy()
        } });
        for (key, value) in extra.as_object().unwrap() {
            config[key] = value.clone();
        }
        super::settings(&config).unwrap()
    }

    /// How many times a stand-in was asked for the mount's details.
    fn checks(seen: &Seen) -> usize {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(line, _)| line.starts_with("GET /v1/sys/internal/ui/mounts/"))
            .count()
    }

    /// Spec 081: a write verifies the mount by its own answer. With `sys/` refused (403), so
    /// no mount check can answer, a `set` that KV version 2 answers (200 with `data.version`)
    /// marks the mount "KV version 2": the next delete and erase go through with no mount check.
    #[tokio::test]
    async fn a_write_answered_with_a_version_unlocks_delete_and_erase_with_no_mount_check() {
        let (jwt, kube) = kube_settings("t46-v2");
        let workspace = WorkspaceId::new();
        let target = slot(workspace);
        let folder = format!("/v1/secret/metadata/ever-one/{workspace}/acc_x/_");
        let value = format!("/v1/secret/data/ever-one/{workspace}/acc_x/_/token");
        let (addr, seen) = stand_in(&[
            LOGIN,
            (
                "GET /v1/sys/internal/ui/mounts/secret",
                403,
                r#"{"errors":["permission denied"]}"#,
            ),
            (
                &format!("POST {value}"),
                200,
                r#"{"data":{"created_time":"2026-11-15T09:00:00.000000Z","custom_metadata":null,"deletion_time":"","destroyed":false,"version":1}}"#,
            ),
            (
                &format!("LIST {folder}"),
                200,
                r#"{"data":{"keys":["token"]}}"#,
            ),
            (&format!("DELETE {folder}/token"), 204, ""),
        ]);
        let backend = super::started(&addr, kube).await.unwrap();
        backend
            .set(
                &target,
                SLOT_ENVIRONMENT,
                "token",
                &SecretValue::new("v2-write"),
            )
            .await
            .unwrap();
        assert!(
            backend
                .delete(&target, SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        assert!(
            backend
                .erase(&target, SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        assert_eq!(checks(&seen), 1, "no mount check after the one at start");
        let _ = std::fs::remove_file(&jwt);
    }

    /// Spec 081: a KV version 1 mount sealed when the platform started. The backend starts; the
    /// next delete checks the mount, which now answers "version 1": the delete is refused, and the
    /// answer is remembered, so the next write is refused too, sending nothing (it would be written
    /// to a path no listing shows).
    #[tokio::test]
    async fn a_mount_that_answers_version_1_after_a_sealed_start_takes_no_more_writes() {
        let (jwt, kube) = kube_settings("t46-sealed");
        let mounts = "GET /v1/sys/internal/ui/mounts/secret";
        let workspace = WorkspaceId::new();
        let target = slot(workspace);
        let value = format!("/v1/secret/data/ever-one/{workspace}/acc_x/_/token");
        let (addr, seen, answers) = changing_stand_in(&[
            LOGIN,
            (mounts, 503, r#"{"errors":["Vault is sealed"]}"#),
            (&format!("POST {value}"), 204, ""),
        ]);
        let backend = super::started(&addr, kube).await.unwrap();
        {
            let mut answers = answers.lock().unwrap();
            answers.retain(|(key, _, _)| key != mounts);
            answers.push((
                mounts.to_owned(),
                200,
                r#"{"data":{"type":"kv","path":"secret/","options":{"version":"1"}}}"#.to_owned(),
            ));
        }
        let refused = backend
            .delete(&target, SLOT_ENVIRONMENT, "token")
            .await
            .expect_err("a version 1 mount")
            .to_string();
        assert!(refused.contains("not deleted"), "{refused}");
        assert!(
            refused.contains("answered that it is not a KV version 2 engine"),
            "{refused}"
        );
        let refused = backend
            .set(
                &target,
                SLOT_ENVIRONMENT,
                "token",
                &SecretValue::new("late"),
            )
            .await
            .expect_err("remembered")
            .to_string();
        assert!(refused.contains("not written"), "{refused}");
        assert!(!wrote(&seen), "no write was sent");
        let _ = std::fs::remove_file(&jwt);
    }

    /// Spec 081: an operator may assert the mount's version (`kv_version: 2`), so deleting
    /// and erasing need no answer from `sys/`: with `sys/` refused (403) they go through at once,
    /// with no write first. The assertion does not overrule a definite answer: a mount that
    /// answers "version 1" at start still does not start, and only `2` can be asserted.
    #[tokio::test]
    async fn an_operator_asserted_version_2_deletes_and_erases_at_once() {
        let (jwt, _) = kube_settings("t46-asserted");
        let mounts = "GET /v1/sys/internal/ui/mounts/secret";
        let workspace = WorkspaceId::new();
        let target = slot(workspace);
        let folder = format!("/v1/secret/metadata/ever-one/{workspace}/acc_x/_");
        let (addr, seen) = stand_in(&[
            LOGIN,
            (mounts, 403, r#"{"errors":["permission denied"]}"#),
            (
                &format!("LIST {folder}"),
                200,
                r#"{"data":{"keys":["token"]}}"#,
            ),
            (&format!("DELETE {folder}/token"), 204, ""),
        ]);
        let asserted = configured(&jwt, &serde_json::json!({ "kv_version": 2 }));
        let backend = super::started(&addr, asserted.clone()).await.unwrap();
        assert!(
            backend
                .delete(&target, SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        assert!(
            backend
                .erase(&target, SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        assert_eq!(checks(&seen), 1, "no mount check after the one at start");

        let (addr, _) = stand_in(&[
            LOGIN,
            (
                mounts,
                200,
                r#"{"data":{"type":"kv","path":"secret/","options":{"version":"1"}}}"#,
            ),
        ]);
        let error = super::started(&addr, asserted)
            .await
            .map(|_| ())
            .expect_err("a definite version 1 answer")
            .to_string();
        assert!(error.contains("version 1"), "{error}");

        for wrong in [
            serde_json::json!(1),
            serde_json::json!("2"),
            serde_json::json!(3),
        ] {
            assert!(
                super::settings(&serde_json::json!({ "kv_version": wrong })).is_err(),
                "{wrong}"
            );
        }
        let _ = std::fs::remove_file(&jwt);
    }

    /// Spec 081: a write answered 404 is no write (no engine serves the path: a wrong mount or
    /// namespace), so `set` does not answer `Ok` for a value stored nowhere.
    #[tokio::test]
    async fn a_write_answered_404_is_not_a_write() {
        let (addr, _) = stand_in(&[]);
        let refused = bao(addr)
            .set(
                &slot(WorkspaceId::new()),
                SLOT_ENVIRONMENT,
                "token",
                &SecretValue::new("nowhere"),
            )
            .await
            .expect_err("404")
            .to_string();
        assert!(refused.contains("not written"), "{refused}");
    }

    /// What a stand-in KV engine holds: each key with its versions (the value written, and
    /// whether that version was deleted). Version 1 keeps one entry per literal path under the
    /// mount (`data/…` included); version 2 keeps the path that follows `data/` or `metadata/`.
    type Held = Arc<Mutex<std::collections::BTreeMap<String, Vec<(serde_json::Value, bool)>>>>;

    /// How a stand-in KV version 2 engine answers a write it stored.
    #[derive(Debug, Clone, Copy)]
    enum WriteAnswer {
        /// `200` with the version it made, as OpenBao does.
        Versioned,
        /// `204` with no body, as something in front of OpenBao might answer.
        NoContent,
        /// `200` with warnings and no `data.version` (the API overview: an endpoint that answers
        /// `204` may answer `200` when it has warnings).
        Warnings,
        /// As [`WriteAnswer::Versioned`], except that a write of a value named `flaky` is stored
        /// and then answered `502` (a proxy that gave up after OpenBao wrote).
        FlakyFails,
    }

    /// The mount's details refused (`403`), as behind a proxy that blocks `/v1/sys/`.
    const SYS_REFUSED: (u16, &str) = (403, r#"{"errors":["permission denied"]}"#);

    /// A stand-in OpenBao whose mount `secret` is a KV engine of `version` (1 or 2), as OpenBao's
    /// published API describes them. Version 2 keeps versions under `data/<path>`, answers a
    /// write as `writes` says, soft-deletes the latest version on `DELETE data/<path>` (a read
    /// then answers 404), removes every version on `DELETE metadata/<path>`, and lists folders
    /// under `metadata/`. Version 1 keeps one value at each literal path: a write to
    /// `data/<path>` lands at that path and a read of it answers it (so such a value reads
    /// back), a write is answered `204`, a delete removes the path, and nothing is
    /// listed under `metadata/`. The mount's details answer `sys`; the Kubernetes login answers.
    /// `existing` is what the mount holds at the start (the path under `data/`, the value).
    fn kv_engine(
        version: u8,
        writes: WriteAnswer,
        sys: (u16, &'static str),
        existing: &[(&str, &str)],
    ) -> (String, Seen, Held) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let held: Held = Arc::new(Mutex::new(
            existing
                .iter()
                .map(|(path, value)| {
                    let written = serde_json::json!({ "value": value });
                    if version == 1 {
                        (
                            format!("data/{path}"),
                            vec![(serde_json::json!({ "data": written }), false)],
                        )
                    } else {
                        ((*path).to_owned(), vec![(written, false)])
                    }
                })
                .collect(),
        ));
        let (log, store) = (seen.clone(), held.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let (mut token, mut length) = (String::new(), 0);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        if name.eq_ignore_ascii_case("x-vault-token") {
                            value.trim().clone_into(&mut token);
                        } else if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut sent = vec![0; length];
                reader.read_exact(&mut sent).unwrap();
                let line = line.trim().to_owned();
                let mut words = line.split(' ');
                let method = words.next().unwrap_or_default();
                let path = words.next().unwrap_or_default();
                let (status, body) = kv_answer(version, writes, sys, &store, method, path, &sent);
                log.lock().unwrap().push((line.clone(), token));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (addr, seen, held)
    }

    /// One answer of [`kv_engine`].
    fn kv_answer(
        version: u8,
        writes: WriteAnswer,
        sys: (u16, &str),
        held: &Held,
        method: &str,
        path: &str,
        sent: &[u8],
    ) -> (u16, String) {
        let none = || (404, String::new());
        if method == "POST" && path == "/v1/auth/kubernetes/login" {
            return (200, LOGIN.2.to_owned());
        }
        if method == "GET" && path == "/v1/sys/internal/ui/mounts/secret" {
            return (sys.0, sys.1.to_owned());
        }
        let Some(rest) = path.strip_prefix("/v1/secret/") else {
            return none();
        };
        let mut held = held.lock().unwrap();
        if version == 1 {
            return match method {
                "POST" | "PUT" => {
                    let written: serde_json::Value = serde_json::from_slice(sent).unwrap();
                    held.insert(rest.to_owned(), vec![(written, false)]);
                    (204, String::new())
                }
                "GET" => held.get(rest).map_or_else(none, |versions| {
                    (
                        200,
                        serde_json::json!({ "data": versions[0].0 }).to_string(),
                    )
                }),
                "DELETE" => {
                    held.remove(rest);
                    (204, String::new())
                }
                _ => listed(&held, rest),
            };
        }
        if let Some(key) = rest.strip_prefix("data/") {
            match method {
                "POST" | "PUT" => {
                    let written: serde_json::Value = serde_json::from_slice(sent).unwrap();
                    let versions = held.entry(key.to_owned()).or_default();
                    versions.push((written["data"].clone(), false));
                    match writes {
                        WriteAnswer::FlakyFails if key.ends_with("/flaky") => {
                            (502, "bad gateway".to_owned())
                        }
                        WriteAnswer::Versioned | WriteAnswer::FlakyFails => (
                            200,
                            serde_json::json!({ "data": {
                                "created_time": "2026-11-15T09:00:00.000000Z",
                                "deletion_time": "", "destroyed": false,
                                "version": versions.len() } })
                            .to_string(),
                        ),
                        WriteAnswer::NoContent => (204, String::new()),
                        WriteAnswer::Warnings => (
                            200,
                            r#"{"request_id":"r","data":null,"warnings":["a warning"]}"#.to_owned(),
                        ),
                    }
                }
                "GET" => {
                    let (key, wanted) = match key.split_once("?version=") {
                        Some((key, n)) => (key, n.parse::<usize>().ok().filter(|n| *n > 0)),
                        None => (key, None),
                    };
                    let versions = held.get(key).map(Vec::as_slice).unwrap_or_default();
                    let at = wanted.unwrap_or(versions.len());
                    match at.checked_sub(1).and_then(|i| versions.get(i)) {
                        Some((data, false)) => (
                            200,
                            serde_json::json!({ "data": { "data": data, "metadata": {
                                "created_time": "2026-11-15T09:00:00.000000Z",
                                "deletion_time": "", "destroyed": false, "version": at } } })
                            .to_string(),
                        ),
                        _ => none(),
                    }
                }
                "DELETE" => {
                    if let Some(latest) = held.get_mut(key).and_then(|v| v.last_mut()) {
                        latest.1 = true;
                    }
                    (204, String::new())
                }
                _ => (405, String::new()),
            }
        } else if let Some(key) = rest.strip_prefix("metadata/") {
            match method {
                "DELETE" => {
                    held.remove(key);
                    (204, String::new())
                }
                "LIST" => listed(&held, key),
                _ => (405, String::new()),
            }
        } else {
            none()
        }
    }

    /// A `LIST` of `folder`: the names right under it (a sub-folder with its `/`), or 404.
    fn listed(
        held: &std::collections::BTreeMap<String, Vec<(serde_json::Value, bool)>>,
        folder: &str,
    ) -> (u16, String) {
        let folder = format!("{}/", folder.trim_end_matches('/'));
        let keys: std::collections::BTreeSet<String> = held
            .keys()
            .filter_map(|key| key.strip_prefix(&folder))
            .map(|rest| match rest.split_once('/') {
                Some((sub, _)) => format!("{sub}/"),
                None => rest.to_owned(),
            })
            .collect();
        if keys.is_empty() {
            (404, String::new())
        } else {
            (
                200,
                serde_json::json!({ "data": { "keys": keys } }).to_string(),
            )
        }
    }

    /// How many writes (a `POST` under the mount) a stand-in saw.
    fn writes(seen: &Seen) -> usize {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(line, _)| line.starts_with("POST /v1/secret/"))
            .count()
    }

    /// Every `DELETE` a stand-in saw.
    fn deletes(seen: &Seen) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(line, _)| line.starts_with("DELETE "))
            .map(|(line, _)| line.clone())
            .collect()
    }

    /// The keys a stand-in KV engine holds.
    fn stored(held: &Held) -> Vec<String> {
        held.lock().unwrap().keys().cloned().collect()
    }

    /// The value of `name` read back, if any.
    async fn read_back(
        backend: &super::OpenBao,
        target: &SecretTarget,
        name: &str,
    ) -> Option<String> {
        backend
            .resolve(target, SLOT_ENVIRONMENT, &[name.to_owned()])
            .await
            .unwrap()
            .get(name)
            .map(|value| value.expose().to_owned())
    }

    /// A value of `name` read at `version`: its text, `None` when it is gone, or the error said.
    async fn at_version(
        backend: &super::OpenBao,
        target: &SecretTarget,
        name: &str,
        version: &str,
    ) -> Result<Option<String>, String> {
        backend
            .resolve_version(target, SLOT_ENVIRONMENT, name, version)
            .await
            .map(|value| value.map(|v| v.expose().to_owned()))
            .map_err(|e| e.to_string())
    }

    /// What this plugin logs on this thread while the guard it answers lives, each event's fields
    /// written out, a line each. Only the plugin's own events: the HTTP client's debug lines (its
    /// connection's address) are not the plugin's words, and a server logs them only when asked.
    fn capture_log() -> (Arc<Mutex<String>>, tracing::subscriber::DefaultGuard) {
        use std::fmt::Write as _;
        struct Fields<'a>(&'a mut String);
        impl tracing::field::Visit for Fields<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, " {}={value:?}", field.name());
            }
        }
        struct Capture(Arc<Mutex<String>>);
        impl tracing::Subscriber for Capture {
            fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
                metadata.target().starts_with(env!("CARGO_CRATE_NAME"))
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                let mut text = self.0.lock().unwrap();
                event.record(&mut Fields(&mut text));
                text.push('\n');
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        let text = Arc::new(Mutex::new(String::new()));
        let guard = tracing::subscriber::set_default(Capture(Arc::clone(&text)));
        (text, guard)
    }

    /// Spec 082 / H61: on a KV version 2 mount a write says the
    /// version it made, a value's current version is read, and a value is read at a version. So
    /// a variable hosted here pins the version its row wrote, a set or a rotation records the
    /// value it replaces, and a run going keeps that value hidden. A version never made, or one
    /// whose value was erased, is gone; a version that is not a number is gone and sends nothing.
    /// Without versions, a value replaced while a run went would be shown in plain text after.
    #[tokio::test]
    async fn a_kv_version_2_value_is_written_and_read_at_its_versions() {
        let target = slot(WorkspaceId::new());
        let (addr, seen, _) = kv_engine(2, WriteAnswer::Versioned, SYS_REFUSED, &[]);
        let backend = bao(addr);
        let mut made = Vec::new();
        for value in ["first-value-7k2q", "second-value-9w4e"] {
            made.push(
                backend
                    .set_versioned(&target, SLOT_ENVIRONMENT, "token", &SecretValue::new(value))
                    .await
                    .map_err(|e| e.to_string()),
            );
        }
        let current = backend
            .current_version(&target, SLOT_ENVIRONMENT, "token")
            .await
            .map_err(|e| e.to_string());
        let mut read = Vec::new();
        for version in ["1", "2", "3"] {
            read.push(at_version(&backend, &target, "token", version).await);
        }
        assert_eq!(
            (made, current, read),
            (
                vec![Ok(Some("1".to_owned())), Ok(Some("2".to_owned()))],
                Ok(Some("2".to_owned())),
                vec![
                    Ok(Some("first-value-7k2q".to_owned())),
                    Ok(Some("second-value-9w4e".to_owned())),
                    Ok(None),
                ],
            ),
            "(the versions written, the current one, the value at 1, 2 and 3)"
        );
        assert_eq!(
            at_version(&backend, &target, "token", "1/../x").await,
            Ok(None),
            "a version that is not a number is gone"
        );
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|(line, _)| line.contains("..")),
            "and sends nothing"
        );
        assert!(
            backend
                .erase(&target, SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        assert_eq!(
            at_version(&backend, &target, "token", "1").await,
            Ok(None),
            "erased with every version"
        );
    }

    /// A mount not known to keep versions works without them. Its details
    /// refused, before any write and after a write answered without a version: a value's current
    /// version is `None` and nothing is asked of the mount for it (a release pins none), the write
    /// gives no version (the variable's row pins none, and the variable says that a change does
    /// not hide the value it replaces from runs already going), and a read at a version is
    /// refused, so the resolver reads the current value. Control for the test above.
    #[tokio::test]
    async fn a_mount_not_known_to_keep_versions_works_as_before() {
        let (jwt, kube) = kube_settings("t28s-v1");
        let target = slot(WorkspaceId::new());
        let (addr, seen, _) = kv_engine(1, WriteAnswer::Versioned, SYS_REFUSED, &[]);
        let backend = super::started(&addr, kube).await.unwrap();
        let before = backend
            .current_version(&target, SLOT_ENVIRONMENT, "token")
            .await
            .map_err(|e| e.to_string());
        let made = backend
            .set_versioned(
                &target,
                SLOT_ENVIRONMENT,
                "token",
                &SecretValue::new("only-value-3m8p"),
            )
            .await
            .map_err(|e| e.to_string());
        let after = backend
            .current_version(&target, SLOT_ENVIRONMENT, "token")
            .await
            .map_err(|e| e.to_string());
        let at = backend
            .resolve_version(&target, SLOT_ENVIRONMENT, "token", "1")
            .await;
        assert_eq!((before, made, after), (Ok(None), Ok(None), Ok(None)));
        assert!(matches!(at, Err(SecretsError::Unsupported(_))), "{at:?}");
        let asked: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(line, _)| line.clone())
            .filter(|line| line.starts_with("GET /v1/secret/"))
            .collect();
        assert!(asked.is_empty(), "nothing is asked of the value: {asked:?}");
        assert_eq!(
            read_back(&backend, &target, "token").await.as_deref(),
            Some("only-value-3m8p"),
            "control: the value is kept"
        );
        let _ = std::fs::remove_file(&jwt);
    }

    /// A value's current version that cannot be read (here nothing answers) pins no version rather
    /// than fail the release, which reads the current value. The failure is logged, without the
    /// value's path or the error's text, which names the address it called.
    #[tokio::test]
    async fn a_current_version_that_cannot_be_read_pins_none_and_is_logged_without_its_path() {
        let workspace = WorkspaceId::new();
        let target = slot(workspace);
        // Nothing listens there any more.
        let addr = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let backend = bao(addr);
        let (log, guard) = capture_log();
        let current = backend
            .current_version(&target, SLOT_ENVIRONMENT, "unread-name-6t2w")
            .await
            .map_err(|e| e.to_string());
        drop(guard);
        let log = log.lock().unwrap().clone();
        assert_eq!(current, Ok(None), "{log}");
        assert!(log.contains("could not be read"), "{log}");
        for part in [
            workspace.to_string(),
            "acc_x".to_owned(),
            "unread-name-6t2w".to_owned(),
            "data/".to_owned(),
            "127.0.0.1".to_owned(),
        ] {
            assert!(!log.contains(&part), "{part}: {log}");
        }
    }

    /// A KV version 1 mount whose `sys/` cannot be
    /// read, holding a value already. Every write is stored there and reads back. A
    /// `set` of that name leaves the new value readable, and so does the next one (one answer
    /// without a version refuses no write), and no `DELETE` is ever sent: each write is sent once,
    /// and nothing else is written to find the mount out.
    /// Deleting and erasing stay refused (a version 1 metadata delete destroys nothing).
    #[tokio::test]
    async fn a_version_1_mount_keeps_each_written_value_and_no_secret_path_is_deleted() {
        let (jwt, kube) = kube_settings("r2-v1");
        let workspace = WorkspaceId::new();
        let target = slot(workspace);
        let key = format!("ever-one/{workspace}/acc_x/_/token");
        let (addr, seen, held) = kv_engine(
            1,
            WriteAnswer::NoContent,
            SYS_REFUSED,
            &[(&key, "existing")],
        );
        let backend = super::started(&addr, kube).await.unwrap();
        assert_eq!(
            read_back(&backend, &target, "token").await.as_deref(),
            Some("existing")
        );

        let written = backend
            .set(
                &target,
                SLOT_ENVIRONMENT,
                "token",
                &SecretValue::new("new-value"),
            )
            .await;
        assert_eq!(
            read_back(&backend, &target, "token").await.as_deref(),
            Some("new-value"),
            "the new value is readable (the write answered {written:?})"
        );
        written.expect("written, as on develop");
        backend
            .set(
                &target,
                SLOT_ENVIRONMENT,
                "token",
                &SecretValue::new("newer"),
            )
            .await
            .expect("the next write too");
        assert_eq!(
            read_back(&backend, &target, "token").await.as_deref(),
            Some("newer")
        );

        let refused = backend
            .delete(&target, SLOT_ENVIRONMENT, "token")
            .await
            .expect_err("no delete on a mount not known to be version 2")
            .to_string();
        assert!(refused.contains("not deleted"), "{refused}");
        let refused = backend
            .erase(&target, SLOT_ENVIRONMENT, "token")
            .await
            .expect_err("no erase on a mount not known to be version 2")
            .to_string();
        assert!(refused.contains("not erased"), "{refused}");
        assert_eq!(deletes(&seen), Vec::<String>::new(), "no DELETE at all");
        assert_eq!(writes(&seen), 2, "each write sent once, nothing else");
        assert_eq!(
            stored(&held),
            [format!("data/{key}")],
            "nothing but the value is stored"
        );
        let _ = std::fs::remove_file(&jwt);
    }

    /// A KV version 2 mount behind something that
    /// answers a stored write without `data.version` (`204`, or `200` with warnings only), `sys/`
    /// refused. The value is stored and readable (a delete of its `data/` path would soft-delete
    /// it), the next write too, and deleting and erasing are refused, sending nothing: the mount
    /// is not known to be version 2. Each write is sent once, and nothing else is written.
    #[tokio::test]
    async fn a_version_2_mount_that_answers_writes_with_204_keeps_them_and_refuses_deletes() {
        let (jwt, kube) = kube_settings("r2-v2-204");
        for answer in [WriteAnswer::NoContent, WriteAnswer::Warnings] {
            let workspace = WorkspaceId::new();
            let target = slot(workspace);
            let key = format!("ever-one/{workspace}/acc_x/_/token");
            let (addr, seen, held) = kv_engine(2, answer, SYS_REFUSED, &[(&key, "existing")]);
            let backend = super::started(&addr, kube.clone()).await.unwrap();

            let written = backend
                .set(
                    &target,
                    SLOT_ENVIRONMENT,
                    "token",
                    &SecretValue::new("new-value"),
                )
                .await;
            assert_eq!(
                read_back(&backend, &target, "token").await.as_deref(),
                Some("new-value"),
                "{answer:?}: the new value is readable (the write answered {written:?})"
            );
            written.expect("written");
            backend
                .set(
                    &target,
                    SLOT_ENVIRONMENT,
                    "token",
                    &SecretValue::new("newer"),
                )
                .await
                .expect("the next write too");
            assert_eq!(
                read_back(&backend, &target, "token").await.as_deref(),
                Some("newer"),
                "{answer:?}"
            );
            for (done, refused) in [
                (
                    "not deleted",
                    backend.delete(&target, SLOT_ENVIRONMENT, "token").await,
                ),
                (
                    "not erased",
                    backend.erase(&target, SLOT_ENVIRONMENT, "token").await,
                ),
            ] {
                let refused = refused.expect_err(done).to_string();
                assert!(refused.contains(done), "{answer:?}: {refused}");
            }
            assert_eq!(
                deletes(&seen),
                Vec::<String>::new(),
                "{answer:?}: no DELETE at all"
            );
            assert_eq!(writes(&seen), 2, "{answer:?}: each write sent once");
            assert_eq!(stored(&held), [key], "{answer:?}: nothing else stored");
        }
        let _ = std::fs::remove_file(&jwt);
    }

    /// Spec 081: a KV version 2 mount whose `sys/` cannot be read. The first write's own
    /// answer (`data.version`) says "version 2", so writes, deletes and erases go through with no
    /// further check, each write is sent once, nothing else is written, and a listing of the
    /// variables shows the two values only.
    #[tokio::test]
    async fn a_version_2_mount_is_learnt_from_the_first_write_then_deletes_and_erases_go_through() {
        let (jwt, kube) = kube_settings("r2-v2");
        let workspace = WorkspaceId::new();
        let target = slot(workspace);
        let (addr, seen, held) = kv_engine(2, WriteAnswer::Versioned, SYS_REFUSED, &[]);
        let backend = super::started(&addr, kube).await.unwrap();
        for (name, value) in [("token", "first"), ("other", "second")] {
            backend
                .set(&target, SLOT_ENVIRONMENT, name, &SecretValue::new(value))
                .await
                .unwrap();
            assert_eq!(
                read_back(&backend, &target, name).await.as_deref(),
                Some(value)
            );
        }
        assert_eq!(backend.known(), super::Known::KvV2);
        assert_eq!(writes(&seen), 2, "each write sent once, nothing else");
        assert_eq!(
            stored(&held),
            [
                format!("ever-one/{workspace}/acc_x/_/other"),
                format!("ever-one/{workspace}/acc_x/_/token")
            ],
            "nothing but the values is stored"
        );
        let listed: Vec<String> = backend
            .list(&target, None)
            .await
            .unwrap()
            .into_iter()
            .map(|meta| meta.name)
            .collect();
        assert_eq!(listed, ["other", "token"]);
        assert!(
            backend
                .delete(&target, SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        assert!(
            backend
                .erase(&target, SLOT_ENVIRONMENT, "other")
                .await
                .unwrap()
        );
        assert_eq!(read_back(&backend, &target, "token").await, None);
        assert_eq!(read_back(&backend, &target, "other").await, None);
        assert_eq!(checks(&seen), 1, "no mount check after the one at start");
        assert_eq!(writes(&seen), 2, "and nothing more written");
        let _ = std::fs::remove_file(&jwt);
    }

    /// Spec 081: a write answered with an error after OpenBao may have stored it (here a `502`
    /// from a proxy after OpenBao wrote) is an error, and teaches nothing of the mount: deleting
    /// stays refused. The next write's own
    /// answer (`data.version`) says "version 2", and deleting goes on with no further check.
    #[tokio::test]
    async fn a_write_answered_with_an_error_teaches_nothing_and_the_next_answer_settles_the_mount()
    {
        let (jwt, kube) = kube_settings("r3-write-502");
        let workspace = WorkspaceId::new();
        let target = slot(workspace);
        let (addr, seen, _) = kv_engine(2, WriteAnswer::FlakyFails, SYS_REFUSED, &[]);
        let backend = super::started(&addr, kube).await.unwrap();
        let failed = backend
            .set(&target, SLOT_ENVIRONMENT, "flaky", &SecretValue::new("one"))
            .await
            .expect_err("a 502 is an error")
            .to_string();
        assert!(failed.contains("status 502"), "{failed}");
        assert_eq!(backend.known(), super::Known::Unknown, "nothing learnt");
        let refused = backend
            .delete(&target, SLOT_ENVIRONMENT, "flaky")
            .await
            .expect_err("still not known to be version 2")
            .to_string();
        assert!(refused.contains("not deleted"), "{refused}");

        backend
            .set(&target, SLOT_ENVIRONMENT, "token", &SecretValue::new("two"))
            .await
            .unwrap();
        assert_eq!(backend.known(), super::Known::KvV2, "the answer settles it");
        assert!(
            backend
                .delete(&target, SLOT_ENVIRONMENT, "token")
                .await
                .unwrap()
        );
        assert_eq!(
            checks(&seen),
            2,
            "the one at start, the one before the refused delete; none after the version"
        );
        assert_eq!(writes(&seen), 2, "each write sent once, nothing else");
        let _ = std::fs::remove_file(&jwt);
    }

    /// Two first writes at once are each sent once, and both values
    /// are stored, whether the answers name a version or not.
    #[tokio::test]
    async fn two_first_writes_at_once_are_each_sent_once_and_both_are_kept() {
        let (jwt, kube) = kube_settings("r2-race");
        for answer in [WriteAnswer::Versioned, WriteAnswer::NoContent] {
            let workspace = WorkspaceId::new();
            let target = slot(workspace);
            let (addr, seen, held) = kv_engine(2, answer, SYS_REFUSED, &[]);
            let backend = super::started(&addr, kube.clone()).await.unwrap();
            let (one, two) = (SecretValue::new("one"), SecretValue::new("two"));
            let (first, second) = tokio::join!(
                backend.set(&target, SLOT_ENVIRONMENT, "first", &one),
                backend.set(&target, SLOT_ENVIRONMENT, "second", &two),
            );
            first.unwrap();
            second.unwrap();
            assert_eq!(writes(&seen), 2, "{answer:?}: each write sent once");
            assert_eq!(
                read_back(&backend, &target, "first").await.as_deref(),
                Some("one"),
                "{answer:?}"
            );
            assert_eq!(
                read_back(&backend, &target, "second").await.as_deref(),
                Some("two"),
                "{answer:?}"
            );
            assert_eq!(stored(&held).len(), 2, "{answer:?}: nothing else stored");
        }
        let _ = std::fs::remove_file(&jwt);
    }

    /// `kv_version: 2` asserted on a KV version 1 mount
    /// whose `sys/` cannot be read. Deleting and erasing go on at once, as asserted (on a version
    /// 1 mount they destroy nothing: the documented hazard of a wrong assertion). A write answered
    /// without a version does not overrule the assertion (that is the case the assertion is for):
    /// it is kept, with why, logged once, and the backend writes on.
    #[tokio::test]
    async fn an_asserted_version_2_stands_when_a_write_answers_without_a_version() {
        let (jwt, _) = kube_settings("r2-asserted");
        let workspace = WorkspaceId::new();
        let target = slot(workspace);
        let (addr, seen, _) = kv_engine(1, WriteAnswer::NoContent, SYS_REFUSED, &[]);
        let asserted = configured(&jwt, &serde_json::json!({ "kv_version": 2 }));
        let backend = super::started(&addr, asserted).await.unwrap();
        assert_eq!(backend.known(), super::Known::Asserted(None));
        for value in ["first", "second"] {
            let written = backend
                .set(&target, SLOT_ENVIRONMENT, "token", &SecretValue::new(value))
                .await;
            assert_eq!(
                read_back(&backend, &target, "token").await.as_deref(),
                Some(value),
                "the write answered {written:?}"
            );
            written.unwrap();
        }
        assert!(
            matches!(backend.known(), super::Known::Asserted(Some(_))),
            "{:?}",
            backend.known()
        );
        assert_eq!(writes(&seen), 2, "each write sent once, nothing else");
        backend
            .delete(&target, SLOT_ENVIRONMENT, "token")
            .await
            .expect("asserted: deleting goes on at once");
        let _ = std::fs::remove_file(&jwt);
    }

    /// When each request reached a stand-in, in order: when its connection was taken.
    type Arrivals = Arc<Mutex<Vec<Instant>>>;

    /// A stand-in OpenBao that never answers: it takes each request, notes its first line, and
    /// keeps the connection open without a word.
    fn silent() -> (String, Seen) {
        let (addr, seen, _) = silent_noting_arrivals();
        (addr, seen)
    }

    /// [`silent`], noting also when each request arrived. Each arrival is noted before its line,
    /// so once a request's line is in `Seen`, its arrival is in `Arrivals`.
    fn silent_noting_arrivals() -> (String, Seen, Arrivals) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let arrivals: Arrivals = Arc::new(Mutex::new(Vec::new()));
        let (log, times) = (seen.clone(), arrivals.clone());
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                times.lock().unwrap().push(Instant::now());
                let mut line = String::new();
                let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut line);
                log.lock()
                    .unwrap()
                    .push((line.trim().to_owned(), String::new()));
                open.push(stream);
            }
        });
        (addr, seen, arrivals)
    }

    /// Runs a test of which write ends when, told by their timeouts: with a timeout of `seconds`,
    /// and, when it fails, with one four and then sixteen times as long. A machine that stands
    /// still for a good part of a short timeout breaks the order by itself. Code that breaks it
    /// does so with every timeout.
    async fn with_longer_timeouts<F>(seconds: u64, test: impl Fn(Duration) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        for times in [1, 4] {
            let timeout = Duration::from_secs(seconds * times);
            if tokio::spawn(test(timeout)).await.is_ok() {
                return;
            }
        }
        test(Duration::from_secs(seconds * 16)).await;
    }

    /// With OpenBao not answering and the mount not known, a second write sent while the first
    /// hangs is sent at once and fails after its own timeout, never waiting behind the first, and
    /// nothing but the two writes is sent.
    ///
    /// "Never behind the first" is the order of two events: the second write reached the stand-in
    /// before the first gave up. A write behind the first is sent only after that. The second
    /// begins a third of a timeout after the first arrived, so a stall has to last two thirds of
    /// one (2 s here) to fail the test. The bound on its time is loose: it only says that the
    /// write ended by itself.
    #[tokio::test]
    async fn with_openbao_not_answering_a_second_write_fails_after_its_own_timeout_and_never_waits_behind_the_first()
     {
        with_longer_timeouts(3, a_second_write_to_a_silent_openbao).await;
    }

    /// The test above with the client's timeout `timeout` (15 seconds in `started`).
    async fn a_second_write_to_a_silent_openbao(timeout: Duration) {
        let (addr, seen, arrived) = silent_noting_arrivals();
        let mut backend = bao(addr);
        backend.http = reqwest::Client::builder().timeout(timeout).build().unwrap();
        backend.mount = std::sync::Mutex::new(super::Known::Unknown);
        let backend = Arc::new(backend);
        let workspace = WorkspaceId::new();
        let first = tokio::spawn({
            let backend = backend.clone();
            async move {
                let written = backend
                    .set(
                        &slot(workspace),
                        SLOT_ENVIRONMENT,
                        "first",
                        &SecretValue::new("one"),
                    )
                    .await;
                (written, Instant::now())
            }
        });
        // The first write is under way, as the stand-in saw it, before the second begins.
        let waited = Instant::now();
        while arrived.lock().unwrap().is_empty() {
            assert!(waited.elapsed() < timeout, "the first write never arrived");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(timeout / 3).await;

        let began = Instant::now();
        let second = tokio::time::timeout(
            timeout * 3,
            backend.set(
                &slot(workspace),
                SLOT_ENVIRONMENT,
                "second",
                &SecretValue::new("two"),
            ),
        )
        .await
        .expect("the second write hung");
        let took = began.elapsed();
        let failed = second.expect_err("no answer: an error").to_string();
        let (written, first_gave_up) = tokio::time::timeout(timeout * 3, first)
            .await
            .expect("the first write hung")
            .unwrap();
        written.expect_err("the first fails after its own timeout too");
        // Time for a request sent as either write gave up to arrive.
        tokio::time::sleep(timeout / 4).await;
        let sent: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(line, _)| line.clone())
            .collect();
        assert!(
            took >= timeout.saturating_sub(Duration::from_millis(100)) && took < timeout * 2,
            "the second write took {took:?}, its own timeout being {timeout:?} ({failed}); \
             OpenBao was sent {sent:?}"
        );
        assert_eq!(
            sent,
            [
                format!("POST /v1/secret/data/ever-one/{workspace}/acc_x/_/first HTTP/1.1"),
                format!("POST /v1/secret/data/ever-one/{workspace}/acc_x/_/second HTTP/1.1"),
            ],
            "the two writes and nothing else"
        );
        let second_arrived = arrived.lock().unwrap()[1];
        assert!(
            second_arrived < first_gave_up,
            "the second write was sent {:?} after the first gave up: it waited behind it",
            second_arrived - first_gave_up
        );
        assert_eq!(backend.known(), super::Known::Unknown, "nothing learnt");
    }

    /// Under Kubernetes auth a write that needs a token logs in without
    /// holding the others up. With the login not answering, a second write sent while the first's
    /// login hangs fails after its own timeout, never waiting behind the first's login, and no
    /// write is sent. The token's lock is not held across the login: the second write waits for
    /// the first's login, which is shared, but only within its own timeout. When that login
    /// fails, the second tries once more as its own, and fails at its own deadline (two logins
    /// sent).
    ///
    /// "Never behind the first" is counted from the second write's own login, as the stand-in saw
    /// it arrive, not with a tight bound on the write's time from its start (which a loaded
    /// machine broke: spec 081's Open row "A login test's wall-clock bound"). The second write
    /// starts a third of a timeout after the first's login reached the stand-in. So the first's
    /// login fails about a third of a timeout before the second's deadline; the second sends its
    /// own login then, and gives up about a third of a timeout after it arrived. With its time
    /// counted again for its own login, it would give up about a whole timeout after it. The
    /// bound is two thirds of a timeout, so each of the three margins is about a third of one
    /// (2 s here): the first's login failing before the second's deadline, the second giving up
    /// under the bound, and a write behind the first going over it. A stall longer than that
    /// between the first's login and the second's start, or across both the first's failure and
    /// the second's deadline, can still fail the test. The second's own login must also arrive
    /// before it gives up, so a login sent only when it gives up fails.
    #[tokio::test]
    async fn with_the_login_not_answering_a_second_write_fails_after_its_own_timeout_and_never_waits_behind_the_first()
     {
        with_longer_timeouts(6, a_second_write_with_a_silent_login).await;
    }

    /// The test above with the client's timeout `timeout` (15 seconds in `started`).
    async fn a_second_write_with_a_silent_login(timeout: Duration) {
        let (addr, seen, arrived) = silent_noting_arrivals();
        let (jwt, settings) = kube_settings("hang");
        let mut backend = bao(addr);
        backend.settings = settings;
        backend.http = reqwest::Client::builder().timeout(timeout).build().unwrap();
        backend.timeout = timeout;
        // No token in hand: each write must log in first.
        backend.token = tokio::sync::Mutex::new(None);
        let backend = Arc::new(backend);
        let workspace = WorkspaceId::new();
        let first = tokio::spawn({
            let backend = backend.clone();
            async move {
                backend
                    .set(
                        &slot(workspace),
                        SLOT_ENVIRONMENT,
                        "first",
                        &SecretValue::new("one"),
                    )
                    .await
            }
        });
        // The first write's login is under way, as the stand-in saw it, before the second begins.
        let waited = Instant::now();
        while arrived.lock().unwrap().is_empty() {
            assert!(
                waited.elapsed() < timeout,
                "the first write's login never arrived"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(timeout / 3).await;

        let began = Instant::now();
        let second = tokio::time::timeout(
            timeout * 3,
            backend.set(
                &slot(workspace),
                SLOT_ENVIRONMENT,
                "second",
                &SecretValue::new("two"),
            ),
        )
        .await
        .expect("the second write hung");
        let done = Instant::now();
        let took = done - began;
        let failed = second.expect_err("no login: an error").to_string();
        // A request's line is noted just after its arrival.
        let waited = Instant::now();
        while seen.lock().unwrap().len() < 2 && waited.elapsed() < timeout {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let sent: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(line, _)| line.clone())
            .collect();
        assert!(
            took >= timeout.saturating_sub(Duration::from_millis(100)) && took < timeout * 2,
            "the second write took {took:?}, its own timeout being {timeout:?} ({failed}); \
             OpenBao was sent {sent:?}"
        );
        assert!(
            sent.len() >= 2,
            "the second write gave up before the first's login failed, or never sent its own \
             login: OpenBao was sent {sent:?} ({failed})"
        );
        assert_eq!(
            sent,
            [
                "POST /v1/auth/kubernetes/login HTTP/1.1",
                "POST /v1/auth/kubernetes/login HTTP/1.1",
            ],
            "the first's login, then the second's own after it failed, and no write"
        );
        let arrivals = arrived.lock().unwrap().clone();
        let after_its_login = done
            .checked_duration_since(arrivals[1])
            .expect("the second write's own login arrived before it gave up");
        assert!(
            after_its_login < timeout * 2 / 3,
            "the second write gave up {after_its_login:?} after its own login arrived, which was \
             {:?} after it began (expected about {:?}, a third of its timeout; with its time \
             counted again for its own login, about {timeout:?})",
            arrivals[1].saturating_duration_since(began),
            timeout / 3
        );
        tokio::time::timeout(timeout * 3, first)
            .await
            .expect("the first write hung")
            .unwrap()
            .expect_err("the first fails after its own timeout too");
        // Time for a request sent as either write gave up to arrive.
        tokio::time::sleep(timeout / 4).await;
        assert_eq!(seen.lock().unwrap().len(), 2, "nothing sent after them");
        let _ = std::fs::remove_file(&jwt);
    }

    /// A stand-in OpenBao whose Kubernetes login answers after `delay` and whose every write
    /// succeeds, each request on its own thread (so they overlap): it notes each request line.
    fn slow_login(delay: Duration) -> (String, Seen) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0; length];
                    let _ = reader.read_exact(&mut body);
                    let line = line.trim().to_owned();
                    let answer = if line.starts_with("POST /v1/auth/") {
                        std::thread::sleep(delay);
                        LOGIN.2
                    } else {
                        r#"{"data":{"version":1}}"#
                    };
                    log.lock().unwrap().push((line, String::new()));
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                });
            }
        });
        (addr, seen)
    }

    /// With the cached token expired, ten writes at once share one Kubernetes login, not a login
    /// each, and each is written with its token.
    #[tokio::test]
    async fn ten_writes_at_once_with_the_token_expired_make_one_login() {
        let (addr, seen) = slow_login(Duration::from_millis(300));
        let (jwt, settings) = kube_settings("ten");
        let mut backend = bao(addr);
        backend.settings = settings;
        // The cached token has expired.
        backend.token = tokio::sync::Mutex::new(Some(("expired".into(), Instant::now())));
        let backend = Arc::new(backend);
        let workspace = WorkspaceId::new();
        let writes: Vec<_> = (0..10)
            .map(|i| {
                let backend = backend.clone();
                tokio::spawn(async move {
                    backend
                        .set(
                            &slot(workspace),
                            SLOT_ENVIRONMENT,
                            &format!("key-{i}"),
                            &SecretValue::new("v"),
                        )
                        .await
                })
            })
            .collect();
        for write in writes {
            write.await.unwrap().expect("written");
        }
        let sent: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(line, _)| line.clone())
            .collect();
        let logins = sent
            .iter()
            .filter(|line| line.starts_with("POST /v1/auth/kubernetes/login"))
            .count();
        assert_eq!(logins, 1, "one login for the ten writes: {sent:?}");
        assert_eq!(sent.len(), 11, "the login, then the ten writes: {sent:?}");
        let _ = std::fs::remove_file(&jwt);
    }

    /// With the login not answering, three
    /// writes sent one after another while it hangs each fail after their own timeout (none waits
    /// behind the shared login past its own deadline), and fewer logins than writes are sent.
    ///
    /// A write may end half a timeout late (3 s here). One whose time was counted again for its
    /// own login would end at least that late, so the bound cannot be looser: the timeout is long
    /// to leave a loaded machine room.
    #[tokio::test]
    async fn with_the_login_not_answering_each_write_fails_after_its_own_timeout() {
        with_longer_timeouts(6, three_writes_with_a_silent_login).await;
    }

    /// The test above with the client's timeout `timeout` (15 seconds in `started`).
    async fn three_writes_with_a_silent_login(timeout: Duration) {
        let (addr, seen) = silent();
        let (jwt, settings) = kube_settings("silent-three");
        let mut backend = bao(addr);
        backend.settings = settings;
        backend.http = reqwest::Client::builder().timeout(timeout).build().unwrap();
        backend.timeout = timeout;
        backend.token = tokio::sync::Mutex::new(None);
        let backend = Arc::new(backend);
        let workspace = WorkspaceId::new();
        let mut writes = Vec::new();
        for i in 0..3 {
            let backend = backend.clone();
            writes.push(tokio::spawn(async move {
                let began = Instant::now();
                let done = backend
                    .set(
                        &slot(workspace),
                        SLOT_ENVIRONMENT,
                        &format!("key-{i}"),
                        &SecretValue::new("v"),
                    )
                    .await;
                (began.elapsed(), done.is_err())
            }));
            tokio::time::sleep(timeout / 4).await;
        }
        for (i, write) in writes.into_iter().enumerate() {
            let (took, failed) = write.await.unwrap();
            assert!(failed, "write {i} fails");
            assert!(
                took >= timeout.saturating_sub(Duration::from_millis(100))
                    && took < timeout * 3 / 2,
                "write {i} took {took:?}, its own timeout being {timeout:?}"
            );
        }
        let sent: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(line, _)| line.clone())
            .collect();
        assert!(
            sent.iter()
                .all(|l| l.starts_with("POST /v1/auth/kubernetes/login"))
                && sent.len() < 3,
            "logins only, fewer than the writes: {sent:?}"
        );
        let _ = std::fs::remove_file(&jwt);
    }

    /// The installation's own rule of "this machine" (`PublicUrl::is_loopback`)
    /// decides what this plugin's loopback branch unlocks. A user name in front of the host is not
    /// loopback (`http://localhost:80@evil.example.com` is `evil.example.com`); any `127/8`
    /// address and a `.localhost` name are.
    #[test]
    fn only_a_loopback_installation_is_on_loopback() {
        assert!(!super::on_loopback(None));
        for (public_url, loopback) in [
            ("http://localhost:80@evil.example.com", false),
            ("http://admin@localhost", false),
            ("http://localhost.evil.example.com", false),
            ("https://one.example.com", false),
            ("http://localhost:8970", true),
            ("http://127.0.0.2:8970", true),
            ("http://one.localhost:8970", true),
        ] {
            let url = ever_one_http_api::PublicUrl(public_url.into());
            assert_eq!(super::on_loopback(Some(&url)), loopback, "{public_url}");
        }
    }
}
