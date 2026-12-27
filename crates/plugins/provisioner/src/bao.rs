//! The secrets-backend seam (spec 018 decision 4; PS §7.3 P3, IA §4.3): the instance's cert-auth
//! role `instance-<id>` with its read policy, and the volume key `kv-instances/<id>/volume`.
//! `openbao` talks to OpenBao's HTTP API; `memory` is the fake every test uses. The volume key is
//! generated here and written once; it never reaches Ever One's database or a log.
//!
//! Spec 019 adds the **archive key pair** (PS §8.4): the age public recipient at
//! `kv-instances/<id>/archive` (the instance reads it) and the private identity at an Ever One-only
//! path (`<archive_mount>/data/<archive_path>/<id>`, read for verification and hand-over only), the
//! **crypto-shred** of the wipe (W3) and the check that every key is gone (W5).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use base64::Engine as _;
use rand::RngCore as _;
use serde_json::json;

/// What the provisioner asks of the secrets backend.
#[async_trait]
pub(crate) trait Bao: Send + Sync {
    /// The role and its policy (idempotent); `cidr` binds the role's tokens to the tailnet IP.
    async fn ensure_role(
        &self,
        instance: &str,
        ca_pem: &str,
        cidr: Option<&str>,
    ) -> Result<(), String>;
    /// Writes the volume key unless one exists (a resume keeps the volume and its key).
    async fn ensure_volume_key(&self, instance: &str) -> Result<(), String>;
    /// Deletes the role and its policy (the key stays for the export and the wipe).
    async fn delete_role(&self, instance: &str) -> Result<(), String>;
    /// The instance's archive key pair, written once: answers the public recipient (spec 019
    /// decision 18). Concurrent callers converge on one pair (check-and-set).
    async fn ensure_archive_key(&self, instance: &str) -> Result<String, String>;
    /// The private archive identity (`None` once shredded or never made). Never logged.
    async fn archive_identity(&self, instance: &str) -> Result<Option<String>, String>;
    /// Crypto-shred (PS §7.8 W3): every version of the volume key, the archive recipient and the
    /// archive identity, then the role and its policy.
    async fn shred(&self, instance: &str) -> Result<(), String>;
    /// What of the instance is still there (PS §8.5): any of `volume`, `archive`,
    /// `archive_identity`, `role`, `policy`.
    async fn remaining(&self, instance: &str) -> Result<Vec<String>, String>;
}

fn role(instance: &str) -> String {
    format!("instance-{instance}")
}

fn volume_key() -> String {
    let mut key = [0u8; 32];
    rand::rng().fill_bytes(&mut key);
    base64::engine::general_purpose::STANDARD.encode(key)
}

/// OpenBao over HTTP with the provisioner's token.
pub(crate) struct OpenBao {
    http: reqwest::Client,
    addr: String,
    token_env: String,
    cert_mount: String,
    kv_mount: String,
    archive_mount: String,
    archive_path: String,
}

impl std::fmt::Debug for OpenBao {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenBao")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl OpenBao {
    pub(crate) fn new(
        http: reqwest::Client,
        addr: &str,
        token_env: &str,
        cert_mount: &str,
        kv_mount: &str,
    ) -> Self {
        Self {
            http,
            addr: addr.trim_end_matches('/').to_owned(),
            token_env: token_env.to_owned(),
            cert_mount: cert_mount.trim_matches('/').to_owned(),
            kv_mount: kv_mount.trim_matches('/').to_owned(),
            archive_mount: "kv".to_owned(),
            archive_path: "ever-one/dev/archive-identities".to_owned(),
        }
    }

    /// Where the archive identities live (spec 019 decision 18).
    pub(crate) fn with_archive(mut self, mount: &str, path: &str) -> Self {
        mount.trim_matches('/').clone_into(&mut self.archive_mount);
        path.trim_matches('/').clone_into(&mut self.archive_path);
        self
    }

    fn identity_path(&self, instance: &str) -> String {
        format!("{}/{instance}", self.archive_path)
    }

    /// A KV v2 read: `Ok(None)` on 404.
    async fn kv_read(&self, mount: &str, path: &str) -> Result<Option<serde_json::Value>, String> {
        let response = self
            .http
            .get(format!("{}/v1/{mount}/data/{path}", self.addr))
            .header("X-Vault-Token", self.token()?)
            .send()
            .await
            .map_err(|e| format!("OpenBao unreachable: {}", e.without_url()))?;
        match response.status() {
            reqwest::StatusCode::NOT_FOUND => Ok(None),
            s if s.is_success() => {
                let body: serde_json::Value = response
                    .json()
                    .await
                    .map_err(|_| "OpenBao answered a body that is not JSON".to_owned())?;
                // A deleted latest version reads as data null.
                Ok(Some(body["data"]["data"].clone()).filter(|d| !d.is_null()))
            }
            s => Err(format!("OpenBao answered {s} to a read")),
        }
    }

    /// A KV v2 write with `cas: 0`: `Ok(false)` when a version already exists.
    async fn kv_create(
        &self,
        mount: &str,
        path: &str,
        data: serde_json::Value,
    ) -> Result<bool, String> {
        let response = self
            .http
            .post(format!("{}/v1/{mount}/data/{path}", self.addr))
            .header("X-Vault-Token", self.token()?)
            .json(&json!({ "options": { "cas": 0 }, "data": data }))
            .send()
            .await
            .map_err(|e| format!("OpenBao unreachable: {}", e.without_url()))?;
        let status = response.status();
        if status.is_success() {
            return Ok(true);
        }
        let body = response.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::BAD_REQUEST && body.contains("check-and-set") {
            Ok(false)
        } else {
            Err(format!("OpenBao answered {status} to a write"))
        }
    }

    /// A KV v2 write that replaces the current version.
    async fn kv_write(
        &self,
        mount: &str,
        path: &str,
        data: serde_json::Value,
    ) -> Result<(), String> {
        self.expect_ok(
            self.http
                .post(format!("{}/v1/{mount}/data/{path}", self.addr))
                .json(&json!({ "data": data })),
            "a write",
        )
        .await
    }

    /// Whether a KV v2 path has metadata (any version, deleted or not).
    async fn kv_exists(&self, mount: &str, path: &str) -> Result<bool, String> {
        let status = self
            .send(
                self.http
                    .get(format!("{}/v1/{mount}/metadata/{path}", self.addr)),
            )
            .await?;
        match status {
            reqwest::StatusCode::NOT_FOUND => Ok(false),
            s if s.is_success() => Ok(true),
            s => Err(format!("OpenBao answered {s} to a metadata read")),
        }
    }

    fn token(&self) -> Result<String, String> {
        ever_one_plugin_api::env::operator_named(&crate::MANIFEST, &self.token_env)
            .ok()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| format!("{} is not set", self.token_env))
    }

    /// Sends a request; `Ok(status)` for any answer, `Err` when OpenBao cannot be reached.
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::StatusCode, String> {
        request
            .header("X-Vault-Token", self.token()?)
            .send()
            .await
            .map(|r| r.status())
            .map_err(|e| format!("OpenBao unreachable: {}", e.without_url()))
    }

    async fn expect_ok(&self, request: reqwest::RequestBuilder, what: &str) -> Result<(), String> {
        let status = self.send(request).await?;
        if status.is_success()
            || status == reqwest::StatusCode::NOT_FOUND && what.starts_with("delete")
        {
            Ok(())
        } else {
            Err(format!("OpenBao answered {status} to {what}"))
        }
    }
}

#[async_trait]
impl Bao for OpenBao {
    async fn ensure_role(
        &self,
        instance: &str,
        ca_pem: &str,
        cidr: Option<&str>,
    ) -> Result<(), String> {
        let name = role(instance);
        let policy = format!(
            "path \"{kv}/data/{instance}/*\" {{ capabilities = [\"read\"] }}\npath \"auth/token/renew-self\" {{ capabilities = [\"update\"] }}\npath \"auth/token/revoke-self\" {{ capabilities = [\"update\"] }}\n",
            kv = self.kv_mount
        );
        self.expect_ok(
            self.http
                .put(format!("{}/v1/sys/policies/acl/{name}", self.addr))
                .json(&json!({ "policy": policy })),
            "the policy",
        )
        .await?;
        let mut body = json!({
            "certificate": ca_pem,
            "allowed_uri_sans": [ever_one_instance_proto::spiffe::instance_spiffe_id(instance)],
            "token_policies": [name],
            "token_ttl": "1h",
            "token_max_ttl": "24h",
        });
        if let Some(cidr) = cidr {
            body["token_bound_cidrs"] = json!([cidr]);
        }
        self.expect_ok(
            self.http
                .post(format!(
                    "{}/v1/auth/{}/certs/{name}",
                    self.addr, self.cert_mount
                ))
                .json(&body),
            "the role",
        )
        .await
    }

    async fn ensure_volume_key(&self, instance: &str) -> Result<(), String> {
        let url = format!("{}/v1/{}/data/{instance}/volume", self.addr, self.kv_mount);
        // `cas: 0` writes only when no version exists: an existing key is never replaced.
        let response = self
            .http
            .post(&url)
            .header("X-Vault-Token", self.token()?)
            .json(&json!({
                "options": { "cas": 0 },
                "data": { "key": volume_key(), "cipher": "aes-xts-plain64" }
            }))
            .send()
            .await
            .map_err(|e| format!("OpenBao unreachable: {}", e.without_url()))?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        // The check-and-set refusal ("check-and-set parameter did not match the current
        // version") means the key exists; any other 400 is an error.
        let body = response.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::BAD_REQUEST && body.contains("check-and-set") {
            Ok(())
        } else {
            Err(format!("OpenBao answered {status} to the volume key"))
        }
    }

    async fn delete_role(&self, instance: &str) -> Result<(), String> {
        let name = role(instance);
        self.expect_ok(
            self.http.delete(format!(
                "{}/v1/auth/{}/certs/{name}",
                self.addr, self.cert_mount
            )),
            "delete the role",
        )
        .await?;
        self.expect_ok(
            self.http
                .delete(format!("{}/v1/sys/policies/acl/{name}", self.addr)),
            "delete the policy",
        )
        .await
    }

    async fn ensure_archive_key(&self, instance: &str) -> Result<String, String> {
        let path = self.identity_path(instance);
        // The private identity first: whoever creates it decides the pair.
        let pair = ever_one_workspace_export::generate();
        let created = self
            .kv_create(
                &self.archive_mount,
                &path,
                json!({ "identity": pair.identity }),
            )
            .await?;
        let recipient = if created {
            pair.recipient
        } else {
            let stored = self
                .kv_read(&self.archive_mount, &path)
                .await?
                .and_then(|d| d["identity"].as_str().map(str::to_owned))
                .ok_or_else(|| "the archive identity exists but cannot be read".to_owned())?;
            ever_one_workspace_export::recipient_of(&stored)
                .map_err(|_| "the stored archive identity does not parse".to_owned())?
        };
        // The public half the instance reads; rewritten if it ever disagrees.
        let current = self
            .kv_read(&self.kv_mount, &format!("{instance}/archive"))
            .await?
            .and_then(|d| d["recipient"].as_str().map(str::to_owned));
        if current.as_deref() != Some(recipient.as_str()) {
            self.kv_write(
                &self.kv_mount,
                &format!("{instance}/archive"),
                json!({ "recipient": recipient }),
            )
            .await?;
        }
        Ok(recipient)
    }

    async fn archive_identity(&self, instance: &str) -> Result<Option<String>, String> {
        Ok(self
            .kv_read(&self.archive_mount, &self.identity_path(instance))
            .await?
            .and_then(|d| d["identity"].as_str().map(str::to_owned)))
    }

    async fn shred(&self, instance: &str) -> Result<(), String> {
        for (mount, path) in [
            (self.kv_mount.clone(), format!("{instance}/volume")),
            (self.kv_mount.clone(), format!("{instance}/archive")),
            (self.archive_mount.clone(), self.identity_path(instance)),
        ] {
            // `metadata delete` removes every version (PS §7.8 W3).
            self.expect_ok(
                self.http
                    .delete(format!("{}/v1/{mount}/metadata/{path}", self.addr)),
                "delete the metadata",
            )
            .await?;
        }
        self.delete_role(instance).await
    }

    async fn remaining(&self, instance: &str) -> Result<Vec<String>, String> {
        let mut left = Vec::new();
        for (name, mount, path) in [
            (
                "volume",
                self.kv_mount.clone(),
                format!("{instance}/volume"),
            ),
            (
                "archive",
                self.kv_mount.clone(),
                format!("{instance}/archive"),
            ),
            (
                "archive_identity",
                self.archive_mount.clone(),
                self.identity_path(instance),
            ),
        ] {
            if self.kv_exists(&mount, &path).await? {
                left.push(name.to_owned());
            }
        }
        let name = role(instance);
        for (what, url) in [
            (
                "role",
                format!("{}/v1/auth/{}/certs/{name}", self.addr, self.cert_mount),
            ),
            (
                "policy",
                format!("{}/v1/sys/policies/acl/{name}", self.addr),
            ),
        ] {
            match self.send(self.http.get(url)).await? {
                reqwest::StatusCode::NOT_FOUND => {}
                s if s.is_success() => left.push(what.to_owned()),
                s => return Err(format!("OpenBao answered {s} to a {what} read")),
            }
        }
        Ok(left)
    }
}

/// What the memory backend holds per instance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryInstance {
    /// The role exists.
    pub role: bool,
    /// Its bound CIDR.
    pub cidr: Option<String>,
    /// A volume key exists (its value is never exposed).
    pub volume_key: bool,
    /// The archive key pair exists (spec 019).
    pub archive_key: bool,
}

/// Per instance: what it holds, the volume key and the archive identity (never exposed).
type MemoryState = HashMap<String, (MemoryInstance, Option<String>, Option<String>)>;

fn memory() -> &'static Mutex<MemoryState> {
    static STATE: OnceLock<Mutex<MemoryState>> = OnceLock::new();
    STATE.get_or_init(Mutex::default)
}

/// Tests: what the memory backend holds for `instance`.
#[must_use]
pub fn memory_instance(instance: &str) -> MemoryInstance {
    memory()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(instance)
        .map(|(m, _, _)| m.clone())
        .unwrap_or_default()
}

/// Tests: a fingerprint of the volume key (to show a resume kept it), never the key.
#[must_use]
pub fn memory_volume_key_fingerprint(instance: &str) -> Option<String> {
    use sha2::{Digest as _, Sha256};
    memory()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(instance)
        .and_then(|(_, key, _)| key.as_ref())
        .map(|k| hex::encode(&Sha256::digest(k.as_bytes())[..8]))
}

/// In process memory (tests and the local stack).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct MemoryBao;

#[async_trait]
impl Bao for MemoryBao {
    async fn ensure_role(
        &self,
        instance: &str,
        _ca_pem: &str,
        cidr: Option<&str>,
    ) -> Result<(), String> {
        let mut st = memory().lock().unwrap_or_else(PoisonError::into_inner);
        let entry = st.entry(instance.to_owned()).or_default();
        entry.0.role = true;
        if let Some(cidr) = cidr {
            entry.0.cidr = Some(cidr.to_owned());
        }
        Ok(())
    }

    async fn ensure_volume_key(&self, instance: &str) -> Result<(), String> {
        let mut st = memory().lock().unwrap_or_else(PoisonError::into_inner);
        let entry = st.entry(instance.to_owned()).or_default();
        if entry.1.is_none() {
            entry.1 = Some(volume_key());
            entry.0.volume_key = true;
        }
        Ok(())
    }

    async fn delete_role(&self, instance: &str) -> Result<(), String> {
        let mut st = memory().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = st.get_mut(instance) {
            entry.0.role = false;
            entry.0.cidr = None;
        }
        Ok(())
    }

    async fn ensure_archive_key(&self, instance: &str) -> Result<String, String> {
        let mut st = memory().lock().unwrap_or_else(PoisonError::into_inner);
        let entry = st.entry(instance.to_owned()).or_default();
        if entry.2.is_none() {
            entry.2 = Some(ever_one_workspace_export::generate().identity);
            entry.0.archive_key = true;
        }
        entry
            .2
            .as_deref()
            .map(ever_one_workspace_export::recipient_of)
            .and_then(Result::ok)
            .ok_or_else(|| "the archive identity does not parse".to_owned())
    }

    async fn archive_identity(&self, instance: &str) -> Result<Option<String>, String> {
        let st = memory().lock().unwrap_or_else(PoisonError::into_inner);
        Ok(st.get(instance).and_then(|e| e.2.clone()))
    }

    async fn shred(&self, instance: &str) -> Result<(), String> {
        let mut st = memory().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = st.get_mut(instance) {
            *entry = (MemoryInstance::default(), None, None);
        }
        Ok(())
    }

    async fn remaining(&self, instance: &str) -> Result<Vec<String>, String> {
        let st = memory().lock().unwrap_or_else(PoisonError::into_inner);
        let Some((view, volume, identity)) = st.get(instance) else {
            return Ok(Vec::new());
        };
        let mut left = Vec::new();
        if volume.is_some() {
            left.push("volume".to_owned());
        }
        if view.archive_key {
            left.push("archive".to_owned());
        }
        if identity.is_some() {
            left.push("archive_identity".to_owned());
        }
        if view.role {
            left.push("role".to_owned());
            left.push("policy".to_owned());
        }
        Ok(left)
    }
}

/// Tests: the memory backend's archive identity of `instance` (a test opens an export with it to
/// show a hand-over copy does not; the real backend never hands it out).
#[must_use]
pub fn memory_archive_identity(instance: &str) -> Option<String> {
    memory()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(instance)
        .and_then(|(_, _, identity)| identity.clone())
}

/// Tests: plant a key for `instance` in the memory backend (a known-bad control for the wipe's
/// verification: something the shred did not remove).
pub fn memory_plant_volume_key(instance: &str) {
    let mut st = memory().lock().unwrap_or_else(PoisonError::into_inner);
    let entry = st.entry(instance.to_owned()).or_default();
    entry.1 = Some(volume_key());
    entry.0.volume_key = true;
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::routing::{post, put};

    use super::{Bao, MemoryBao, OpenBao, memory_instance, memory_volume_key_fingerprint};

    #[tokio::test]
    async fn the_memory_backend_keeps_the_volume_key_and_drops_the_role() {
        let b = MemoryBao;
        b.ensure_role("mem-1", "ca", None).await.unwrap();
        b.ensure_volume_key("mem-1").await.unwrap();
        let first = memory_volume_key_fingerprint("mem-1").unwrap();
        b.ensure_volume_key("mem-1").await.unwrap();
        assert_eq!(
            memory_volume_key_fingerprint("mem-1").unwrap(),
            first,
            "written once"
        );
        b.ensure_role("mem-1", "ca", Some("100.64.0.2/32"))
            .await
            .unwrap();
        assert_eq!(
            memory_instance("mem-1").cidr.as_deref(),
            Some("100.64.0.2/32")
        );
        b.delete_role("mem-1").await.unwrap();
        let after = memory_instance("mem-1");
        assert!(!after.role && after.volume_key);
    }

    type Seen = Arc<Mutex<Vec<(String, String, serde_json::Value)>>>;

    /// A1-8: the OpenBao client's requests.
    #[tokio::test]
    async fn the_openbao_client_sends_the_documented_requests() {
        async fn policy(
            State(seen): State<Seen>,
            Path(name): Path<String>,
            body: axum::Json<serde_json::Value>,
        ) {
            seen.lock().unwrap().push(("policy".into(), name, body.0));
        }
        async fn role(
            State(seen): State<Seen>,
            Path((mount, name)): Path<(String, String)>,
            body: axum::Json<serde_json::Value>,
        ) {
            seen.lock()
                .unwrap()
                .push((format!("role {mount}"), name, body.0));
        }
        async fn kv(
            State(seen): State<Seen>,
            Path((mount, id)): Path<(String, String)>,
            body: axum::Json<serde_json::Value>,
        ) -> (StatusCode, &'static str) {
            let again = seen
                .lock()
                .unwrap()
                .iter()
                .any(|(k, _, _)| k.starts_with("kv"));
            seen.lock()
                .unwrap()
                .push((format!("kv {mount}"), id, body.0));
            if again {
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"errors":["check-and-set parameter did not match the current version"]}"#,
                )
            } else {
                (StatusCode::OK, "{}")
            }
        }
        async fn gone_role(State(seen): State<Seen>, Path((_mount, name)): Path<(String, String)>) {
            seen.lock()
                .unwrap()
                .push(("delete".into(), name, serde_json::Value::Null));
        }
        async fn gone(State(seen): State<Seen>, Path(name): Path<String>) {
            seen.lock()
                .unwrap()
                .push(("delete".into(), name, serde_json::Value::Null));
        }
        let seen: Seen = Arc::default();
        let app = axum::Router::new()
            .route("/v1/sys/policies/acl/{name}", put(policy).delete(gone))
            .route(
                "/v1/auth/{mount}/certs/{name}",
                post(role).delete(gone_role),
            )
            .route("/v1/{mount}/data/{id}/volume", post(kv))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let b = OpenBao::new(
            reqwest::Client::new(),
            &format!("http://{addr}"),
            "PATH",
            "cert",
            "kv-instances",
        );
        b.ensure_role("ins-9", "CA-PEM", Some("100.64.0.9/32"))
            .await
            .unwrap();
        b.ensure_volume_key("ins-9").await.unwrap();
        b.ensure_volume_key("ins-9").await.unwrap();
        b.delete_role("ins-9").await.unwrap();
        let seen = seen.lock().unwrap().clone();
        let p = seen.iter().find(|(k, _, _)| k == "policy").unwrap();
        assert_eq!(p.1, "instance-ins-9");
        assert!(
            p.2["policy"]
                .as_str()
                .unwrap()
                .contains("kv-instances/data/ins-9/*")
        );
        let r = seen.iter().find(|(k, _, _)| k == "role cert").unwrap();
        assert_eq!(
            r.2["allowed_uri_sans"][0],
            "spiffe://one.ever.co/instance/ins-9"
        );
        assert_eq!(r.2["token_bound_cidrs"][0], "100.64.0.9/32");
        assert_eq!(r.2["certificate"], "CA-PEM");
        let k = seen
            .iter()
            .find(|(k, _, _)| k == "kv kv-instances")
            .unwrap();
        assert_eq!(k.2["options"]["cas"], 0);
        assert!(k.2["data"]["key"].as_str().unwrap().len() >= 43);
        assert_eq!(seen.iter().filter(|(k, _, _)| k == "delete").count(), 2);
    }
}
