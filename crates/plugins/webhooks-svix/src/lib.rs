//! `webhooks-svix` — Svix as the outgoing-webhook sender (spec 001 D6: first-party by default,
//! Svix optional).
//!
//! Registers only with an auth token (`SVIX_AUTH_TOKEN` by default). Each team is a Svix
//! application whose `uid` is the workspace id (created on first use); every catalogued team event
//! becomes a Svix message with `eventId` = the platform's message id, so a retried hand-over never
//! sends twice. Teams manage their endpoints in Svix's App Portal, reached from the webhooks page.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_webhooks_api::{OutgoingMessage, WebhookSender, WebhookSenders};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("webhooks-svix"),
    name: "Svix webhooks",
    version: "0.1.0",
    description: "Delivers team webhooks through Svix; endpoints are managed in its App Portal.",
    capabilities: &[Capability::HttpOutbound, Capability::SecretsRead],
    permissions: &[],
    outbound_hosts: &[
        "api.svix.com",
        "api.eu.svix.com",
        "api.us.svix.com",
        "api.in.svix.com",
    ],
    env: &["SVIX_AUTH_TOKEN"],
    storage: &[],
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// The environment variable holding the auth token.
    token_env: String,
    /// The API base; derived from the token's region when unset.
    server_url: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            token_env: "SVIX_AUTH_TOKEN".into(),
            server_url: None,
        }
    }
}

/// The API base for a token: Svix tokens end with their region (`….eu`, `….us`).
#[must_use]
pub fn server_for(token: &str) -> &'static str {
    match token.rsplit('.').next() {
        Some("eu") => "https://api.eu.svix.com",
        Some("us") => "https://api.us.svix.com",
        Some("in") => "https://api.in.svix.com",
        _ => "https://api.svix.com",
    }
}

fn upstream(message: impl Into<String>) -> OneError {
    OneError::Upstream {
        service: "svix".into(),
        message: message.into(),
    }
}

/// The sender.
pub struct Svix {
    http: reqwest::Client,
    base: String,
    token: String,
    /// Applications known to exist (created once per process).
    apps: Mutex<HashSet<String>>,
}

impl Svix {
    async fn post(
        &self,
        path: &str,
        body: &Value,
        idempotency: Option<&str>,
    ) -> Result<Value, OneError> {
        let mut request = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .json(body);
        if let Some(key) = idempotency {
            request = request.header("idempotency-key", key);
        }
        let response = request
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status();
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(body);
        }
        // A message id Svix has already accepted: delivered before.
        if status.as_u16() == 409 {
            return Ok(body);
        }
        let detail = body
            .get("detail")
            .map_or_else(|| "request failed".to_owned(), ToString::to_string);
        Err(upstream(format!("{status}: {detail}")))
    }

    async fn ensure_app(&self, workspace: WorkspaceId) -> Result<String, OneError> {
        let uid = workspace.to_string();
        if self
            .apps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&uid)
        {
            return Ok(uid);
        }
        self.post(
            "/api/v1/app/?get_if_exists=true",
            &json!({ "name": uid, "uid": uid }),
            None,
        )
        .await?;
        self.apps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(uid.clone());
        Ok(uid)
    }
}

#[async_trait]
impl WebhookSender for Svix {
    fn id(&self) -> &'static str {
        "svix"
    }

    async fn send(&self, message: &OutgoingMessage) -> Result<(), OneError> {
        let app = self.ensure_app(message.workspace).await?;
        self.post(
            &format!("/api/v1/app/{app}/msg/"),
            &json!({
                "eventType": message.event_type,
                "eventId": message.id,
                "payload": message.payload,
            }),
            Some(&message.id),
        )
        .await?;
        Ok(())
    }

    async fn portal_url(&self, workspace: WorkspaceId) -> Result<String, OneError> {
        let app = self.ensure_app(workspace).await?;
        let access = self
            .post(
                &format!("/api/v1/auth/app-portal-access/{app}/"),
                &json!({}),
                None,
            )
            .await?;
        access
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| upstream("a portal answer without a url"))
    }
}

/// The plugin.
#[derive(Default)]
pub struct SvixPlugin;

impl SvixPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for SvixPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        if config.is_null() {
            return Ok(());
        }
        serde_json::from_value::<Settings>(config.clone())
            .map(|_| ())
            .map_err(|e| PluginError::config(MANIFEST.id, e))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s: Settings = if cx.config().is_null() {
            Settings::default()
        } else {
            serde_json::from_value(cx.config().clone())
                .map_err(|e| PluginError::config(MANIFEST.id, e))?
        };
        // No token, no sender: delivery stays first-party.
        let Some(token) = ever_one_plugin_api::env::operator_named(&crate::MANIFEST, &s.token_env)
            .ok()
            .filter(|t| !t.trim().is_empty())
        else {
            return Ok(());
        };
        // R14: only the hosts the manifest declares, and the configured server.
        let http = ever_one_outbound::builder(&MANIFEST, s.server_url.iter())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        let base = s
            .server_url
            .unwrap_or_else(|| server_for(&token).to_owned())
            .trim_end_matches('/')
            .to_owned();
        if let Some(slot) = cx.resources().get::<WebhookSenders>() {
            slot.install(Arc::new(Svix {
                http,
                base,
                token,
                apps: Mutex::new(HashSet::new()),
            }))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn regions_come_from_the_token() {
        assert_eq!(
            super::server_for("testsk_abc.eu"),
            "https://api.eu.svix.com"
        );
        assert_eq!(
            super::server_for("testsk_abc.us"),
            "https://api.us.svix.com"
        );
        assert_eq!(super::server_for("testsk_abc"), "https://api.svix.com");
    }
}
