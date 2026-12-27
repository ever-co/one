//! `ever-one-model-gateway-api` — the contract every language-model provider implements.
//!
//! The assistant talks to [`ModelGateway`], never to a vendor. `model-openrouter` is the first
//! provider (spec 001 D9); `model-fake` is a scripted provider for tests and offline development.
//! Providers register into the shared [`ModelGateways`] registry at `init`. The model is
//! **configured by the operator, not picked by the user**.
//!
//! The shapes follow the OpenAI-compatible chat format most gateways speak (messages, tools as
//! JSON Schema functions, tool calls with JSON arguments), so a provider is a thin translation.

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::OneError;
use serde::{Deserialize, Serialize};

/// Who said a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Instructions.
    System,
    /// The person.
    User,
    /// The model.
    Assistant,
    /// A tool's result.
    Tool,
}

/// A tool the model asked to call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-issued call id (echoed back on the tool result).
    pub id: String,
    /// Tool (action) name.
    pub name: String,
    /// Arguments as a JSON object.
    pub arguments: serde_json::Value,
}

/// One message in a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Who.
    pub role: Role,
    /// Text (may be empty when the message only carries tool calls).
    #[serde(default)]
    pub content: String,
    /// Tool calls (assistant messages only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Which call this answers (tool messages only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    /// A message with text only.
    #[must_use]
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// A tool result.
    #[must_use]
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
        }
    }
}

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Name (an action name, dots replaced by the provider if it must).
    pub name: String,
    /// What it does.
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: serde_json::Value,
}

/// A model key the caller brings (the team's own, BYOK; rule R124). Never printed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ApiKey(String);

impl ApiKey {
    /// Wraps a key.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// The key, for the one header that needs it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiKey(…)")
    }
}

/// One completion request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    /// The conversation so far, system prompt first.
    pub messages: Vec<ChatMessage>,
    /// Tools on offer.
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
    /// Upper bound on generated tokens.
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// The team's own model key: the gateway calls its provider with it instead of the
    /// installation's, and the call is the team's to pay (R124). Never serialized.
    #[serde(skip)]
    pub api_key: Option<ApiKey>,
}

/// Token accounting (AI is billed at cost, spec 001 D18).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Prompt tokens.
    pub prompt_tokens: u32,
    /// Completion tokens.
    pub completion_tokens: u32,
    /// What the provider charged, in millionths of a US dollar, when it says.
    pub cost_micro_usd: Option<i64>,
}

/// One completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatResponse {
    /// The model's message (text and/or tool calls).
    pub message: ChatMessage,
    /// The model that answered.
    pub model: String,
    /// Usage.
    pub usage: Usage,
}

/// A language-model provider.
#[async_trait]
pub trait ModelGateway: Send + Sync {
    /// Stable id (`openrouter`, `fake`).
    fn id(&self) -> &str;

    /// One completion.
    ///
    /// # Errors
    /// [`OneError::Upstream`] (retryable) when the provider fails; [`OneError::NotConfigured`]
    /// when it has no credentials.
    async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, OneError>;
}

/// The registry of configured providers.
#[derive(Clone, Default)]
pub struct ModelGateways {
    inner: Arc<RwLock<Vec<Arc<dyn ModelGateway>>>>,
}

impl std::fmt::Debug for ModelGateways {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelGateways").finish_non_exhaustive()
    }
}

impl ModelGateways {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a provider (replacing one with the same id).
    pub fn register(&self, gateway: Arc<dyn ModelGateway>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|g| g.id() != gateway.id());
        list.push(gateway);
    }

    /// The provider with this id, or — with `None` — the first registered one.
    #[must_use]
    pub fn pick(&self, id: Option<&str>) -> Option<Arc<dyn ModelGateway>> {
        let list = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        match id {
            Some(id) => list.iter().find(|g| g.id() == id).cloned(),
            None => list.first().cloned(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use super::{ChatMessage, Role};

    #[test]
    fn messages_serialise_in_the_chat_wire_shape() {
        let m = ChatMessage::tool_result("call_1", "ok");
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["role"], "tool");
        assert_eq!(v["tool_call_id"], "call_1");
        assert!(v.get("tool_calls").is_none());
        let u = ChatMessage::text(Role::User, "hi");
        assert_eq!(serde_json::to_value(&u).unwrap()["role"], "user");
    }
}
