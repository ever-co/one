//! `model-openrouter` — the [`ModelGateway`] over OpenRouter's OpenAI-compatible chat API.
//!
//! Config `{"api_key", "model", "base_url"}` or `ONE_OPENROUTER_API_KEY` / `ONE_ASSISTANT_MODEL`.
//! Without a key the plugin starts dormant (the assistant then says it is not configured).
//! Tool names: OpenAI-style function names allow `[a-zA-Z0-9_-]`, so the dots in action names are
//! sent as `__` and mapped back.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_model_gateway_api::{
    ChatMessage, ChatRequest, ChatResponse, ModelGateway, ModelGateways, Role, ToolCall, Usage,
};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("model-openrouter"),
    name: "Models via OpenRouter",
    version: "0.1.0",
    description: "The assistant's language model through OpenRouter.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["openrouter.ai"],
    env: &["ONE_OPENROUTER_API_KEY", "ONE_ASSISTANT_MODEL"],
    storage: &[],
};

/// The default model (operator-configurable; never user-picked).
pub const DEFAULT_MODEL: &str = "anthropic/claude-sonnet-4.5";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    api_key: Option<String>,
    model: Option<String>,
    base_url: Option<String>,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    let mut s: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if s.api_key.is_none() {
        s.api_key = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_OPENROUTER_API_KEY").ok();
    }
    if s.model.is_none() {
        s.model = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_ASSISTANT_MODEL").ok();
    }
    Ok(s)
}

/// The plugin.
#[derive(Default)]
pub struct OpenRouterPlugin;

impl OpenRouterPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for OpenRouterPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s = settings(cx.config())?;
        let Some(api_key) = s.api_key.filter(|k| !k.is_empty()) else {
            tracing::info!("model-openrouter: no API key; dormant");
            return Ok(());
        };
        // R14: only the hosts the manifest declares, and the configured endpoint.
        let http = ever_one_outbound::builder(&MANIFEST, s.base_url.iter())
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        cx.resources()
            .require::<ModelGateways>(MANIFEST.id)?
            .register(Arc::new(OpenRouter {
                http,
                api_key,
                model: s.model.unwrap_or_else(|| DEFAULT_MODEL.into()),
                base_url: s
                    .base_url
                    .unwrap_or_else(|| "https://openrouter.ai/api/v1".into()),
            }));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

struct OpenRouter {
    http: reqwest::Client,
    api_key: String,
    model: String,
    base_url: String,
}

fn wire_name(action: &str) -> String {
    action.replace('.', "__")
}

fn action_name(wire: &str) -> String {
    wire.replace("__", ".")
}

/// The request body in the OpenAI-compatible shape.
fn body(model: &str, request: &ChatRequest) -> Value {
    let messages: Vec<Value> = request
        .messages
        .iter()
        .map(|m| {
            let mut v = json!({ "role": m.role, "content": m.content });
            if !m.tool_calls.is_empty() {
                v["tool_calls"] = m
                    .tool_calls
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": wire_name(&c.name), "arguments": c.arguments.to_string() }
                        })
                    })
                    .collect();
            }
            if let Some(id) = &m.tool_call_id {
                v["tool_call_id"] = json!(id);
            }
            v
        })
        .collect();
    let mut body = json!({ "model": model, "messages": messages, "usage": { "include": true } });
    if !request.tools.is_empty() {
        body["tools"] = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": wire_name(&t.name),
                        "description": t.description,
                        "parameters": t.parameters
                    }
                })
            })
            .collect();
    }
    if let Some(max) = request.max_tokens {
        body["max_tokens"] = json!(max);
    }
    body
}

/// Parses an OpenAI-compatible completion.
fn parse(raw: &Value, fallback_model: &str) -> Result<ChatResponse, OneError> {
    let message = raw
        .pointer("/choices/0/message")
        .ok_or_else(|| OneError::Upstream {
            service: "openrouter".into(),
            message: format!("no choices in the response: {raw}"),
        })?;
    let tool_calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .filter_map(|c| {
                    let name = c.pointer("/function/name")?.as_str()?;
                    let args = c
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .and_then(|a| serde_json::from_str(a).ok())
                        .unwrap_or_else(|| json!({}));
                    Some(ToolCall {
                        id: c.get("id")?.as_str()?.to_owned(),
                        name: action_name(name),
                        arguments: args,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let tokens = |p: &str| {
        raw.pointer(p)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    };
    // At cost (R124) is what the operator pays for the call. With the operator's own provider key
    // at OpenRouter (OpenRouter's "BYOK", not a team's own key, which is never metered at all),
    // `usage.cost` is only OpenRouter's fee (often 0) and the inference itself is
    // `cost_details.upstream_inference_cost`, billed by the provider: both, then. Otherwise the fee
    // already includes the inference, so it is never added twice.
    let usd = |p: &str| raw.pointer(p).and_then(Value::as_f64);
    let byok = raw.pointer("/usage/is_byok").and_then(Value::as_bool) == Some(true);
    // OpenRouter sends an upstream cost only for BYOK, and with `cost`: anything else would drop it.
    if usd("/usage/cost_details/upstream_inference_cost").is_some_and(|u| u > 0.0)
        && (!byok || usd("/usage/cost").is_none())
    {
        tracing::warn!(
            "model-openrouter: an upstream inference cost came without `is_byok` or `cost`; not metered"
        );
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a single completion never costs anywhere near i64::MAX micro-dollars"
    )]
    let cost = usd("/usage/cost").map(|fee| {
        let upstream = if byok {
            usd("/usage/cost_details/upstream_inference_cost").unwrap_or(0.0)
        } else {
            0.0
        };
        ((fee + upstream) * 1_000_000.0).round() as i64
    });
    Ok(ChatResponse {
        message: ChatMessage {
            role: Role::Assistant,
            content: message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            tool_calls,
            tool_call_id: None,
        },
        model: raw
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(fallback_model)
            .to_owned(),
        usage: Usage {
            prompt_tokens: tokens("/usage/prompt_tokens"),
            completion_tokens: tokens("/usage/completion_tokens"),
            cost_micro_usd: cost,
        },
    })
}

#[async_trait]
impl ModelGateway for OpenRouter {
    fn id(&self) -> &'static str {
        "openrouter"
    }

    async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, OneError> {
        let upstream = |message: String| OneError::Upstream {
            service: "openrouter".into(),
            message,
        };
        let response = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            // R124: the team's own key when it brought one, else the installation's.
            .bearer_auth(
                request
                    .api_key
                    .as_ref()
                    .map_or(self.api_key.as_str(), |k| k.expose()),
            )
            .header("x-title", "Ever One")
            .json(&body(&self.model, request))
            .send()
            .await
            .map_err(|e| upstream(e.to_string()))?;
        let status = response.status();
        let raw: Value = response.json().await.map_err(|e| upstream(e.to_string()))?;
        if !status.is_success() {
            return Err(upstream(format!("{status}: {raw}")));
        }
        parse(&raw, &self.model)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use ever_one_model_gateway_api::{ChatMessage, ChatRequest, Role, ToolSpec};
    use serde_json::json;

    #[test]
    fn tool_names_round_trip_through_the_wire() {
        let req = ChatRequest {
            messages: vec![ChatMessage::text(Role::User, "make a team")],
            tools: vec![ToolSpec {
                name: "teams.create".into(),
                description: "Create a team".into(),
                parameters: json!({"type": "object"}),
            }],
            max_tokens: Some(100),
            api_key: None,
        };
        let b = super::body("m", &req);
        assert_eq!(b["tools"][0]["function"]["name"], "teams__create");
        let raw = json!({
            "model": "m",
            "choices": [{ "message": { "role": "assistant", "content": null, "tool_calls": [
                { "id": "c1", "type": "function", "function": { "name": "teams__create", "arguments": "{\"name\":\"Acme\"}" } }
            ]}}],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "cost": 0.000_123 }
        });
        let parsed = super::parse(&raw, "m").unwrap();
        assert_eq!(parsed.message.tool_calls[0].name, "teams.create");
        assert_eq!(parsed.message.tool_calls[0].arguments["name"], "Acme");
        assert_eq!(parsed.usage.cost_micro_usd, Some(123));
    }

    /// The shape OpenRouter returns for a BYOK call (2026-10-23): `cost` is OpenRouter's fee, 0
    /// here, and the inference is `cost_details.upstream_inference_cost`.
    #[test]
    fn a_byok_call_costs_its_upstream_inference_too() {
        let usage = |is_byok: bool| {
            json!({
                "model": "m",
                "choices": [{ "message": { "role": "assistant", "content": "ok" } }],
                "usage": {
                    "prompt_tokens": 9, "completion_tokens": 4, "cost": 0, "is_byok": is_byok,
                    "cost_details": { "upstream_inference_cost": 0.000_087 }
                }
            })
        };
        let byok = super::parse(&usage(true), "m").unwrap();
        assert_eq!(byok.usage.cost_micro_usd, Some(87), "fee 0 + upstream 87");
        // Without BYOK the fee is the whole price: the upstream figure is never added on top.
        let routed = super::parse(&usage(false), "m").unwrap();
        assert_eq!(routed.usage.cost_micro_usd, Some(0));
        let mut paid = usage(true);
        paid["usage"]["cost"] = json!(0.000_005);
        assert_eq!(
            super::parse(&paid, "m").unwrap().usage.cost_micro_usd,
            Some(92)
        );
    }
}
