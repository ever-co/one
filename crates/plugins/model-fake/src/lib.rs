//! `model-fake` — a scripted, deterministic [`ModelGateway`] for tests and offline development.
//!
//! It understands a tiny command language in the last user message, so an end-to-end test can
//! drive the assistant through tool calls with no network and no model:
//!
//! - `call <action> <json-args>` → asks to call that action (`call teams.create {"name":"Acme"}`)
//!   when it was offered; otherwise says it cannot
//! - `force <action> <json-args>` → asks to call it whether it was offered or not: a model that
//!   ignores the tools it was given (for tests of what the assistant keeps of such a call)
//! - `schema <action>` → says `offered: <the input schema it was shown>` or `not offered: <action>`
//!   (for tests of what the model is shown)
//! - `fail <words>` → the call fails, in those words, as a provider's error (for tests of what is
//!   kept of a failure)
//! - anything else → echoes it back as text
//!
//! After a tool result it answers `done: <result>`. As a model provider does, it refuses a
//! conversation holding a tool call it has no answer for, or an answer to no open call (a second
//! answer to one call among them). Never enable it in production; it
//! registers only when its config says `{"enabled": true}` (or `ONE_MODEL_FAKE=1`).
//!
//! It remembers the text of the last requests it was sent ([`requests_holding`]), so a test can
//! check what reaches a model (spec 081).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_model_gateway_api::{
    ChatMessage, ChatRequest, ChatResponse, ModelGateway, ModelGateways, Role, ToolCall, Usage,
};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("model-fake"),
    name: "Scripted model (tests)",
    version: "0.1.0",
    description: "A deterministic model for tests: `call <action> <json>` or echo.",
    capabilities: &[Capability::Page],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_MODEL_FAKE"],
    storage: &[],
};

/// The plugin.
#[derive(Default)]
pub struct FakeModelPlugin;

impl FakeModelPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for FakeModelPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = cx
            .config()
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_MODEL_FAKE")
                .is_ok_and(|v| v == "1");
        if enabled {
            // Loopback installations only.
            ever_one_http_api::PublicUrl::loopback_only(
                cx.resources(),
                MANIFEST.id,
                "ONE_MODEL_FAKE",
            )?;
            cx.resources()
                .require::<ModelGateways>(MANIFEST.id)?
                .register(Arc::new(Fake));
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

/// The scripted model.
pub struct Fake;

/// How many requests the fake remembers.
const REMEMBERED: usize = 1024;

/// The text of the last [`REMEMBERED`] requests the fake was sent.
static SENT: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// Everything a request carries to a model as text: each message's content, its tool calls'
/// names and arguments, and the tools offered with their schemas.
fn text_of(request: &ChatRequest) -> String {
    let mut parts: Vec<String> = Vec::new();
    for message in &request.messages {
        parts.push(message.content.clone());
        for call in &message.tool_calls {
            parts.push(format!("{} {}", call.name, call.arguments));
        }
    }
    for tool in &request.tools {
        parts.push(format!(
            "{} {} {}",
            tool.name, tool.description, tool.parameters
        ));
    }
    parts.join("\n")
}

/// How many of the requests the fake was sent lately (the last 1024, from any test) hold
/// `needle` anywhere in their text.
#[must_use]
pub fn requests_holding(needle: &str) -> usize {
    SENT.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|sent| sent.contains(needle))
        .count()
}

/// A tool call in `request` without its answer, which a model provider refuses: each call is
/// answered by tool messages right after the message that made it.
#[must_use]
pub fn unanswered(request: &ChatRequest) -> Option<String> {
    let mut open: Vec<&str> = Vec::new();
    for message in &request.messages {
        if message.role == Role::Tool {
            if let Some(call) = &message.tool_call_id {
                open.retain(|c| c != call);
            }
            continue;
        }
        if let Some(call) = open.first() {
            return Some((*call).to_owned());
        }
        if message.role == Role::Assistant {
            open = message.tool_calls.iter().map(|c| c.id.as_str()).collect();
        }
    }
    open.first().map(|call| (*call).to_owned())
}

/// A tool answer in `request` to no open call, which a model provider refuses too: a
/// second answer to one call, or an answer to a call the message before it did not make. An
/// answer naming no call is named `""`.
#[must_use]
pub fn misanswered(request: &ChatRequest) -> Option<String> {
    let mut open: Vec<&str> = Vec::new();
    for message in &request.messages {
        if message.role == Role::Tool {
            let call = message.tool_call_id.as_deref().unwrap_or_default();
            let Some(at) = open.iter().position(|c| *c == call) else {
                return Some(call.to_owned());
            };
            open.remove(at);
        } else if message.role == Role::Assistant {
            open = message.tool_calls.iter().map(|c| c.id.as_str()).collect();
        } else {
            open.clear();
        }
    }
    None
}

/// What the fake answers to a conversation.
#[must_use]
pub fn answer(request: &ChatRequest) -> ChatMessage {
    if let Some(last) = request.messages.last()
        && last.role == Role::Tool
    {
        return ChatMessage::text(Role::Assistant, format!("done: {}", last.content));
    }
    let said = request
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .map_or_default(|m| m.content.trim().to_owned());
    if let Some(name) = said.strip_prefix("schema ") {
        let name = name.trim();
        return ChatMessage::text(
            Role::Assistant,
            request.tools.iter().find(|t| t.name == name).map_or_else(
                || format!("not offered: {name}"),
                |t| format!("offered: {}", t.parameters),
            ),
        );
    }
    // Several calls in one message, as a real model may send: `calls [{"name", "arguments"}, …]`,
    // each to an offered tool.
    if let Some(list) = said.strip_prefix("calls ") {
        let wanted: Vec<Value> = serde_json::from_str(list).unwrap_or_default();
        let calls: Vec<ToolCall> = wanted
            .iter()
            .enumerate()
            .filter_map(|(i, call)| {
                let name = call.get("name")?.as_str()?;
                request
                    .tools
                    .iter()
                    .any(|t| t.name == name)
                    .then(|| ToolCall {
                        id: format!("call_{}_{i}", request.messages.len()),
                        name: name.to_owned(),
                        arguments: call.get("arguments").cloned().unwrap_or_else(|| json!({})),
                    })
            })
            .collect();
        if calls.is_empty() || calls.len() != wanted.len() {
            return ChatMessage::text(Role::Assistant, "I can't do all of that for you here.");
        }
        return ChatMessage {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: calls,
            tool_call_id: None,
        };
    }
    let (rest, anyway) = match said.strip_prefix("force ") {
        Some(rest) => (Some(rest), true),
        None => (said.strip_prefix("call "), false),
    };
    if let Some(rest) = rest {
        let (name, args) = rest.split_once(' ').unwrap_or((rest, "{}"));
        let offered = request.tools.iter().any(|t| t.name == name);
        if !offered && !anyway {
            return ChatMessage::text(
                Role::Assistant,
                format!("I can't do `{name}` for you here."),
            );
        }
        return ChatMessage {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("call_{}", request.messages.len()),
                name: name.to_owned(),
                arguments: serde_json::from_str(args).unwrap_or_else(|_| json!({})),
            }],
            tool_call_id: None,
        };
    }
    ChatMessage::text(Role::Assistant, said)
}

#[async_trait]
impl ModelGateway for Fake {
    fn id(&self) -> &'static str {
        "fake"
    }

    async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, OneError> {
        {
            let mut sent = SENT.lock().unwrap_or_else(PoisonError::into_inner);
            if sent.len() == REMEMBERED {
                sent.pop_front();
            }
            sent.push_back(text_of(request));
        }
        if let Some(call) = unanswered(request) {
            return Err(OneError::Upstream {
                service: "model-fake".into(),
                message: format!("tool call {call} has no answer"),
            });
        }
        if let Some(call) = misanswered(request) {
            return Err(OneError::Upstream {
                service: "model-fake".into(),
                message: format!("a tool answer to {call} answers no open call"),
            });
        }
        if let Some(last) = request.messages.last()
            && last.role == Role::User
            && let Some(words) = last.content.trim().strip_prefix("fail ")
        {
            return Err(OneError::Upstream {
                service: "model-fake".into(),
                message: words.trim().to_owned(),
            });
        }
        Ok(ChatResponse {
            message: answer(request),
            model: "fake".into(),
            usage: Usage::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use ever_one_model_gateway_api::{
        ChatMessage, ChatRequest, ModelGateway, Role, ToolCall, ToolSpec,
    };
    use serde_json::json;

    use super::{Fake, answer, requests_holding, unanswered};

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "teams.create".into(),
            description: String::new(),
            parameters: json!({}),
        }]
    }

    #[test]
    fn it_calls_offered_tools_and_refuses_others() {
        let req = ChatRequest {
            messages: vec![ChatMessage::text(
                Role::User,
                r#"call teams.create {"name":"Acme"}"#,
            )],
            tools: tools(),
            max_tokens: None,
            api_key: None,
        };
        let m = answer(&req);
        assert_eq!(m.tool_calls[0].name, "teams.create");
        assert_eq!(m.tool_calls[0].arguments["name"], "Acme");

        let req = ChatRequest {
            messages: vec![ChatMessage::text(Role::User, "call projects.delete {}")],
            tools: tools(),
            max_tokens: None,
            api_key: None,
        };
        assert_eq!(
            answer(&req).tool_calls,
            Vec::<ever_one_model_gateway_api::ToolCall>::new()
        );

        // `force` calls it all the same.
        let req = ChatRequest {
            messages: vec![ChatMessage::text(
                Role::User,
                r#"force projects.delete {"id":"p"}"#,
            )],
            tools: tools(),
            max_tokens: None,
            api_key: None,
        };
        let m = answer(&req);
        assert_eq!(m.tool_calls[0].name, "projects.delete");
        assert_eq!(m.tool_calls[0].arguments["id"], "p");

        // `schema` says what it was shown.
        let ask = |text: &str| ChatRequest {
            messages: vec![ChatMessage::text(Role::User, text)],
            tools: tools(),
            max_tokens: None,
            api_key: None,
        };
        assert_eq!(answer(&ask("schema teams.create")).content, "offered: {}");
        assert_eq!(
            answer(&ask("schema projects.delete")).content,
            "not offered: projects.delete"
        );

        // `calls` sends several calls in one message, each to an offered tool.
        let m = answer(&ask(
            r#"calls [{"name":"teams.create","arguments":{"name":"A"}},{"name":"teams.create","arguments":{"name":"B"}}]"#,
        ));
        assert_eq!(m.tool_calls.len(), 2);
        assert_eq!(m.tool_calls[1].arguments["name"], "B");
        assert_ne!(m.tool_calls[0].id, m.tool_calls[1].id);
        let m = answer(&ask(
            r#"calls [{"name":"teams.create"},{"name":"projects.delete"}]"#,
        ));
        assert!(m.tool_calls.is_empty(), "{m:?}");
    }

    #[test]
    fn it_reports_tool_results() {
        let req = ChatRequest {
            messages: vec![ChatMessage::tool_result("c", "{\"id\":\"x\"}")],
            tools: Vec::new(),
            max_tokens: None,
            api_key: None,
        };
        assert!(answer(&req).content.starts_with("done:"));
    }

    /// As a model provider does, the fake refuses a conversation with a call it
    /// has no answer for; `fail` fails in the words given. Control: each call answered, it answers.
    #[tokio::test]
    async fn it_refuses_a_call_without_its_answer_and_fails_when_told() {
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "teams.create".into(),
            arguments: json!({}),
        };
        let asked = ChatMessage {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![call("a"), call("b")],
            tool_call_id: None,
        };
        let request = |messages: Vec<ChatMessage>| ChatRequest {
            messages,
            tools: tools(),
            max_tokens: None,
            api_key: None,
        };
        let gap = request(vec![
            ChatMessage::text(Role::User, "make two"),
            asked.clone(),
            ChatMessage::tool_result("a", "done"),
            ChatMessage::text(Role::User, "thanks"),
        ]);
        assert_eq!(unanswered(&gap).as_deref(), Some("b"));
        assert!(Fake.chat(&gap).await.is_err());
        let last = request(vec![
            ChatMessage::text(Role::User, "make two"),
            asked.clone(),
        ]);
        assert_eq!(unanswered(&last).as_deref(), Some("a"));

        let whole = request(vec![
            ChatMessage::text(Role::User, "make two"),
            asked,
            ChatMessage::tool_result("a", "done"),
            ChatMessage::tool_result("b", "done"),
            ChatMessage::text(Role::User, "thanks"),
        ]);
        assert_eq!(unanswered(&whole), None);
        assert_eq!(
            Fake.chat(&whole)
                .await
                .ok()
                .map(|r| r.message.content)
                .as_deref(),
            Some("thanks")
        );

        let failing = request(vec![ChatMessage::text(Role::User, "fail the words")]);
        assert_eq!(
            Fake.chat(&failing)
                .await
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("upstream model-fake: the words")
        );
    }

    /// As a model provider does, the fake refuses an answer to no open call: a second
    /// answer to one call, or an answer to a call never made. Control: one answer each, it answers.
    #[tokio::test]
    async fn it_refuses_a_second_answer_to_one_call() {
        let asked = ChatMessage {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "a".into(),
                name: "teams.create".into(),
                arguments: json!({}),
            }],
            tool_call_id: None,
        };
        let request = |messages: Vec<ChatMessage>| ChatRequest {
            messages,
            tools: tools(),
            max_tokens: None,
            api_key: None,
        };
        let twice = request(vec![
            ChatMessage::text(Role::User, "make one"),
            asked.clone(),
            ChatMessage::tool_result("a", "done"),
            ChatMessage::tool_result("a", "done again"),
            ChatMessage::text(Role::User, "thanks"),
        ]);
        assert!(Fake.chat(&twice).await.is_err(), "a second answer");
        let stray = request(vec![
            ChatMessage::text(Role::User, "make one"),
            asked.clone(),
            ChatMessage::tool_result("a", "done"),
            ChatMessage::tool_result("z", "an answer to no call"),
        ]);
        assert!(Fake.chat(&stray).await.is_err(), "an answer to no call");
        let once = request(vec![
            ChatMessage::text(Role::User, "make one"),
            asked,
            ChatMessage::tool_result("a", "done"),
            ChatMessage::text(Role::User, "thanks"),
        ]);
        assert!(Fake.chat(&once).await.is_ok());
    }

    /// Spec 081: the fake remembers what it was sent, a tool answer included, for the tests
    /// that check what reaches a model. Control: what it was not sent is not found.
    #[tokio::test]
    async fn it_remembers_what_it_was_sent() {
        let sent = format!("SENT-{}", std::process::id());
        let req = ChatRequest {
            messages: vec![
                ChatMessage {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c".into(),
                        name: "teams.create".into(),
                        arguments: json!({}),
                    }],
                    tool_call_id: None,
                },
                ChatMessage::tool_result("c", format!("{{\"id\":\"{sent}\"}}")),
            ],
            tools: Vec::new(),
            max_tokens: None,
            api_key: None,
        };
        let before = requests_holding(&sent);
        assert!(Fake.chat(&req).await.is_ok(), "the fake answers");
        assert_eq!(requests_holding(&sent), before + 1);
        assert_eq!(requests_holding("NEVER-SENT-TO-THE-FAKE"), 0);
    }
}
