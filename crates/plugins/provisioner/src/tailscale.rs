//! The tailnet seam (spec 018 decision 5; PS §6.1, §7.3 P6): single-use auth keys with the
//! instance's tags, the device lookup by hostname, and device deletion. `tailscale` talks to the
//! Tailscale API v2 with an OAuth client; `memory` is the fake every test uses.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use base64::Engine as _;
use rand::RngCore as _;
use serde_json::{Value, json};

/// A tailnet device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Device {
    /// The device id.
    pub(crate) id: String,
    /// Its tailnet IPv4.
    pub(crate) ip: Option<String>,
    /// Online now.
    pub(crate) online: bool,
    /// Its tags.
    pub(crate) tags: Vec<String>,
}

/// What the provisioner asks of the tailnet.
#[async_trait]
pub(crate) trait Tailnet: Send + Sync {
    /// A single-use, preauthorised key (15 minutes) for one device with `tags`. The key is returned
    /// once and never stored.
    async fn auth_key(&self, tags: &[String], hostname: &str) -> Result<String, String>;
    /// The device of `hostname`, if it has joined.
    async fn device(&self, hostname: &str) -> Result<Option<Device>, String>;
    /// Removes a device.
    async fn delete_device(&self, id: &str) -> Result<(), String>;
}

/// The Tailscale API v2 with an OAuth client (scopes `auth_keys`, `devices`).
pub(crate) struct TailscaleApi {
    http: reqwest::Client,
    api_url: String,
    tailnet: String,
    client_id_env: String,
    client_secret_env: String,
}

impl std::fmt::Debug for TailscaleApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TailscaleApi")
            .field("api_url", &self.api_url)
            .field("tailnet", &self.tailnet)
            .finish_non_exhaustive()
    }
}

fn read(name: &str) -> Result<String, String> {
    ever_one_plugin_api::env::operator_named(&crate::MANIFEST, name)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{name} is not set"))
}

impl TailscaleApi {
    pub(crate) fn new(
        http: reqwest::Client,
        api_url: &str,
        tailnet: &str,
        client_id_env: &str,
        client_secret_env: &str,
    ) -> Self {
        Self {
            http,
            api_url: api_url.trim_end_matches('/').to_owned(),
            tailnet: tailnet.to_owned(),
            client_id_env: client_id_env.to_owned(),
            client_secret_env: client_secret_env.to_owned(),
        }
    }

    async fn access_token(&self) -> Result<String, String> {
        let response = self
            .http
            .post(format!("{}/api/v2/oauth/token", self.api_url))
            .form(&[
                ("client_id", read(&self.client_id_env)?),
                ("client_secret", read(&self.client_secret_env)?),
                ("grant_type", "client_credentials".to_owned()),
            ])
            .send()
            .await
            .map_err(|e| format!("Tailscale unreachable: {}", e.without_url()))?;
        if !response.status().is_success() {
            return Err(format!("Tailscale OAuth answered {}", response.status()));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|_| "Tailscale OAuth answered no JSON".to_owned())?;
        body["access_token"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "Tailscale OAuth answered no access_token".to_owned())
    }

    async fn call(&self, request: reqwest::RequestBuilder) -> Result<Value, String> {
        let token = self.access_token().await?;
        let response = request
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| format!("Tailscale unreachable: {}", e.without_url()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("Tailscale answered {status}"));
        }
        Ok(response.json().await.unwrap_or(Value::Null))
    }
}

#[async_trait]
impl Tailnet for TailscaleApi {
    async fn auth_key(&self, tags: &[String], hostname: &str) -> Result<String, String> {
        let body = json!({
            "capabilities": { "devices": { "create": {
                "reusable": false, "ephemeral": false, "preauthorized": true, "tags": tags
            } } },
            "expirySeconds": 900,
            "description": format!("ever-one {hostname}")
        });
        let answer = self
            .call(
                self.http
                    .post(format!(
                        "{}/api/v2/tailnet/{}/keys",
                        self.api_url, self.tailnet
                    ))
                    .json(&body),
            )
            .await?;
        answer["key"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "Tailscale answered no key".to_owned())
    }

    async fn device(&self, hostname: &str) -> Result<Option<Device>, String> {
        let answer = self
            .call(self.http.get(format!(
                "{}/api/v2/tailnet/{}/devices",
                self.api_url, self.tailnet
            )))
            .await?;
        let found = answer["devices"].as_array().and_then(|devices| {
            devices.iter().find(|d| {
                d["hostname"].as_str() == Some(hostname)
                    || d["name"]
                        .as_str()
                        .is_some_and(|n| n.split('.').next() == Some(hostname))
            })
        });
        Ok(found.map(|d| Device {
            id: d["id"].as_str().unwrap_or_default().to_owned(),
            ip: d["addresses"].as_array().and_then(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .find(|ip| !ip.contains(':'))
                    .map(str::to_owned)
            }),
            online: d["connectedToControl"].as_bool().unwrap_or(false),
            tags: d["tags"]
                .as_array()
                .map(|t| {
                    t.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        }))
    }

    async fn delete_device(&self, id: &str) -> Result<(), String> {
        match self
            .call(
                self.http
                    .delete(format!("{}/api/v2/device/{id}", self.api_url)),
            )
            .await
        {
            Ok(_) => Ok(()),
            // Already gone (a retried revoke): what was asked holds.
            Err(e) if e.starts_with("Tailscale answered 404") => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[derive(Debug, Default)]
struct MemoryState {
    /// key → (hostname, tags), until used.
    keys: HashMap<String, (String, Vec<String>)>,
    /// hostname → device.
    devices: HashMap<String, Device>,
}

fn memory() -> &'static Mutex<MemoryState> {
    static STATE: OnceLock<Mutex<MemoryState>> = OnceLock::new();
    STATE.get_or_init(Mutex::default)
}

/// Tests: a machine uses its key (`tailscale up`): the device appears online with the key's tags.
/// A key is single-use; a second use, or a key for another hostname, is refused.
#[must_use]
pub fn memory_join(hostname: &str, key: &str) -> bool {
    let mut st = memory().lock().unwrap_or_else(PoisonError::into_inner);
    let Some((host, tags)) = st.keys.remove(key) else {
        return false;
    };
    if host != hostname {
        return false;
    }
    let n = st.devices.len() + 1;
    st.devices.insert(
        hostname.to_owned(),
        Device {
            id: format!("dev-{hostname}-{n}"),
            ip: Some(format!("100.64.{}.{}", (n / 250) % 250, n % 250 + 1)),
            online: true,
            tags,
        },
    );
    true
}

/// Tests: the device of `hostname`, if any.
#[must_use]
pub fn memory_device(hostname: &str) -> Option<(String, Vec<String>)> {
    memory()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .devices
        .get(hostname)
        .map(|d| (d.id.clone(), d.tags.clone()))
}

/// In process memory (tests and the local stack).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct MemoryTailnet;

#[async_trait]
impl Tailnet for MemoryTailnet {
    async fn auth_key(&self, tags: &[String], hostname: &str) -> Result<String, String> {
        let mut bytes = [0u8; 24];
        rand::rng().fill_bytes(&mut bytes);
        let key = format!(
            "tskey-auth-mem-{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
        );
        memory()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys
            .insert(key.clone(), (hostname.to_owned(), tags.to_vec()));
        Ok(key)
    }

    async fn device(&self, hostname: &str) -> Result<Option<Device>, String> {
        Ok(memory()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .devices
            .get(hostname)
            .cloned())
    }

    async fn delete_device(&self, id: &str) -> Result<(), String> {
        memory()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .devices
            .retain(|_, d| d.id != id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::routing::{delete, get, post};

    use super::{MemoryTailnet, Tailnet, TailscaleApi, memory_device, memory_join};

    #[tokio::test]
    async fn the_memory_tailnet_keys_are_single_use_and_carry_their_tags() {
        let t = MemoryTailnet;
        let tags = vec!["tag:agent-instance".to_owned(), "tag:ai-p-t1".to_owned()];
        let key = t.auth_key(&tags, "ag-mem1").await.unwrap();
        assert!(!memory_join("ag-other", &key), "another hostname");
        let key = t.auth_key(&tags, "ag-mem1").await.unwrap();
        assert!(memory_join("ag-mem1", &key));
        assert!(!memory_join("ag-mem1", &key), "single use");
        let device = t.device("ag-mem1").await.unwrap().unwrap();
        assert!(device.online && device.tags == tags && device.ip.is_some());
        t.delete_device(&device.id).await.unwrap();
        assert!(memory_device("ag-mem1").is_none());
    }

    type Seen = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

    /// A1-8: the Tailscale client's requests (OAuth, key with tags, device list, delete).
    #[tokio::test]
    async fn the_tailscale_client_sends_the_documented_requests() {
        async fn token(State(seen): State<Seen>, body: String) -> axum::Json<serde_json::Value> {
            seen.lock()
                .unwrap()
                .push(("token".into(), serde_json::Value::String(body)));
            axum::Json(serde_json::json!({ "access_token": "at-test" }))
        }
        async fn keys(
            State(seen): State<Seen>,
            headers: axum::http::HeaderMap,
            body: axum::Json<serde_json::Value>,
        ) -> axum::Json<serde_json::Value> {
            assert_eq!(headers["authorization"], "Bearer at-test");
            seen.lock().unwrap().push(("key".into(), body.0));
            axum::Json(serde_json::json!({ "id": "k1", "key": "tskey-auth-test" }))
        }
        async fn devices() -> axum::Json<serde_json::Value> {
            axum::Json(serde_json::json!({ "devices": [
                { "id": "d1", "hostname": "ag-abc", "addresses": ["100.64.0.9", "fd7a::9"], "tags": ["tag:agent-instance"], "connectedToControl": true }
            ] }))
        }
        async fn remove(State(seen): State<Seen>) {
            seen.lock()
                .unwrap()
                .push(("delete".into(), serde_json::Value::Null));
        }
        let seen: Seen = Arc::default();
        let app = axum::Router::new()
            .route("/api/v2/oauth/token", post(token))
            .route("/api/v2/tailnet/{tailnet}/keys", post(keys))
            .route("/api/v2/tailnet/{tailnet}/devices", get(devices))
            .route("/api/v2/device/{id}", delete(remove))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        // Variables every process has stand in for the OAuth client (the doubles' rule).
        let api = TailscaleApi::new(
            reqwest::Client::new(),
            &format!("http://{addr}"),
            "example.com",
            "PATH",
            "PATH",
        );
        let tags = vec!["tag:agent-instance".to_owned()];
        assert_eq!(
            api.auth_key(&tags, "ag-abc").await.unwrap(),
            "tskey-auth-test"
        );
        let d = api.device("ag-abc").await.unwrap().unwrap();
        assert_eq!(
            (d.id.as_str(), d.ip.as_deref(), d.online),
            ("d1", Some("100.64.0.9"), true)
        );
        assert!(api.device("ag-none").await.unwrap().is_none());
        api.delete_device("d1").await.unwrap();
        let seen = seen.lock().unwrap().clone();
        let key = seen.iter().find(|(k, _)| k == "key").unwrap();
        let create = &key.1["capabilities"]["devices"]["create"];
        assert_eq!(create["reusable"], false);
        assert_eq!(create["preauthorized"], true);
        assert_eq!(create["tags"][0], "tag:agent-instance");
        assert_eq!(key.1["expirySeconds"], 900);
        assert!(seen.iter().any(|(k, b)| {
            k == "token"
                && b.as_str()
                    .unwrap()
                    .contains("grant_type=client_credentials")
        }));
        assert!(seen.iter().any(|(k, _)| k == "delete"));
    }
}
