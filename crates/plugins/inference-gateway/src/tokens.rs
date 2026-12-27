//! Per-instance gateway tokens (IG §3.1; spec 017 decisions 10–12): minted here, stored as SHA-256
//! only, delivered to the secrets backend at `kv-instances/<id>/llm` through a [`TokenSink`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use base64::Engine as _;
use rand::RngCore as _;
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;

/// The token prefix (IG §3.1; a working name).
pub const PREFIX: &str = "etlp_";

/// A fresh token: `etlp_` + 32 random bytes, base64url.
#[must_use]
pub fn mint() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    format!(
        "{PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// What is stored: the token's SHA-256, hex.
#[must_use]
pub fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// The secrets-backend path the runtime reads (spec 016 decision 16).
#[must_use]
pub fn kv_path(instance: &str) -> String {
    format!("kv-instances/{instance}/llm")
}

/// Where a minted token is written.
#[async_trait]
pub trait TokenSink: Send + Sync {
    /// Writes `{token, expires_at}` as the instance's `llm` item (a new version).
    ///
    /// # Errors
    /// The backend refused or cannot be reached (a description without the token).
    async fn write(
        &self,
        instance: &str,
        token: &str,
        expires_at: OffsetDateTime,
    ) -> Result<(), String>;

    /// Deletes the item (deregistration).
    ///
    /// # Errors
    /// As [`TokenSink::write`].
    async fn delete(&self, instance: &str) -> Result<(), String>;
}

/// `OpenBao` KV v2 through the gateway's write-only role.
pub struct OpenBaoSink {
    http: reqwest::Client,
    addr: String,
    mount: String,
    token_env: String,
}

impl std::fmt::Debug for OpenBaoSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenBaoSink")
            .field("addr", &self.addr)
            .field("mount", &self.mount)
            .finish_non_exhaustive()
    }
}

impl OpenBaoSink {
    /// A sink writing under `<addr>/v1/<mount>/…` with the token in `token_env`.
    #[must_use]
    pub fn new(http: reqwest::Client, addr: &str, mount: &str, token_env: &str) -> Self {
        Self {
            http,
            addr: addr.trim_end_matches('/').to_owned(),
            mount: mount.trim_matches('/').to_owned(),
            token_env: token_env.to_owned(),
        }
    }

    fn bao_token(&self) -> Result<String, String> {
        ever_one_plugin_api::env::operator_named(&crate::MANIFEST, &self.token_env)
            .ok()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| format!("{} is not set", self.token_env))
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<(), String> {
        let response = request
            .header("X-Vault-Token", self.bao_token()?)
            .send()
            .await
            .map_err(|e| format!("OpenBao unreachable: {}", e.without_url()))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!("OpenBao answered {}", response.status()))
        }
    }
}

#[async_trait]
impl TokenSink for OpenBaoSink {
    async fn write(
        &self,
        instance: &str,
        token: &str,
        expires_at: OffsetDateTime,
    ) -> Result<(), String> {
        let url = format!("{}/v1/{}/data/{instance}/llm", self.addr, self.mount);
        let expires = expires_at
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        self.send(
            self.http
                .post(url)
                .json(&serde_json::json!({ "data": { "token": token, "expires_at": expires } })),
        )
        .await
    }

    async fn delete(&self, instance: &str) -> Result<(), String> {
        let url = format!("{}/v1/{}/metadata/{instance}/llm", self.addr, self.mount);
        self.send(self.http.delete(url)).await
    }
}

/// The process-wide memory store behind every [`MemorySink`] (tests read it through
/// [`memory_token`]). Instance ids are unique per test run, so one map serves them all.
fn memory() -> &'static Mutex<HashMap<String, (String, OffsetDateTime)>> {
    static STORE: OnceLock<Mutex<HashMap<String, (String, OffsetDateTime)>>> = OnceLock::new();
    STORE.get_or_init(Mutex::default)
}

/// The token the `memory` sink holds for `instance` (tests and the local stack).
#[must_use]
pub fn memory_token(instance: &str) -> Option<String> {
    memory()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(instance)
        .map(|(t, _)| t.clone())
}

/// Tokens in process memory (`allow_memory_sink` only).
#[derive(Debug, Default, Clone, Copy)]
pub struct MemorySink;

#[async_trait]
impl TokenSink for MemorySink {
    async fn write(
        &self,
        instance: &str,
        token: &str,
        expires_at: OffsetDateTime,
    ) -> Result<(), String> {
        memory()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(instance.to_owned(), (token.to_owned(), expires_at));
        Ok(())
    }

    async fn delete(&self, instance: &str) -> Result<(), String> {
        memory()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(instance);
        Ok(())
    }
}

/// The configured sink, if any.
pub type Sink = Option<Arc<dyn TokenSink>>;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, State};
    use axum::http::HeaderMap;
    use axum::routing::post;

    use super::{OpenBaoSink, PREFIX, TokenSink, hash, kv_path, mint};

    #[test]
    fn tokens_are_random_and_only_their_hash_is_kept() {
        let (a, b) = (mint(), mint());
        assert!(a.starts_with(PREFIX) && a.len() > 40 && a != b);
        assert_eq!(hash(&a).len(), 64);
        assert_ne!(hash(&a), hash(&b));
        assert!(!hash(&a).contains(&a[PREFIX.len()..]));
        assert_eq!(kv_path("i-1"), "kv-instances/i-1/llm");
    }

    type Seen = Arc<Mutex<Vec<(String, String, String, serde_json::Value)>>>;

    /// A9: the `openbao` sink writes and deletes the KV v2 paths the runtime reads.
    #[tokio::test]
    async fn the_openbao_sink_writes_and_deletes_the_runtime_s_item() {
        async fn write(
            State(seen): State<Seen>,
            Path((mount, id)): Path<(String, String)>,
            headers: HeaderMap,
            body: axum::Json<serde_json::Value>,
        ) {
            let token = headers["x-vault-token"].to_str().unwrap().to_owned();
            seen.lock()
                .unwrap()
                .push(("write".into(), format!("{mount}/{id}"), token, body.0));
        }
        async fn delete(State(seen): State<Seen>, Path((mount, id)): Path<(String, String)>) {
            seen.lock().unwrap().push((
                "delete".into(),
                format!("{mount}/{id}"),
                String::new(),
                serde_json::Value::Null,
            ));
        }
        let seen: Seen = Arc::default();
        let app = axum::Router::new()
            .route("/v1/{mount}/data/{id}/llm", post(write))
            .route(
                "/v1/{mount}/metadata/{id}/llm",
                axum::routing::delete(delete),
            )
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        // A variable every process has stands in for the role token (the doubles' rule).
        let sink = OpenBaoSink::new(
            reqwest::Client::new(),
            &format!("http://{addr}/"),
            "kv-instances",
            "PATH",
        );
        let token = mint();
        let expires = time::OffsetDateTime::now_utc();
        sink.write("ins-1", &token, expires).await.unwrap();
        sink.delete("ins-1").await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen[0].0, "write");
        assert_eq!(seen[0].1, "kv-instances/ins-1");
        assert_eq!(Some(seen[0].2.clone()), std::env::var("PATH").ok());
        assert_eq!(seen[0].3["data"]["token"], token);
        assert_eq!(seen[1].0, "delete");
        let missing = OpenBaoSink::new(
            reqwest::Client::new(),
            &format!("http://{addr}"),
            "kv-instances",
            "S107_TEST_UNSET_TOKEN",
        );
        let err = missing.write("ins-1", &token, expires).await.unwrap_err();
        assert!(!err.contains(&token), "an error never names the token");
    }
}
