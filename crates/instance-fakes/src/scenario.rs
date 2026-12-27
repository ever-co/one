//! Scripted model turns for real harnesses (spec 016 decision 33): instead of a model, the fake
//! gateway answers each call with the **next tool call of a scenario** — counted from the tool
//! results already in the request, so a harness's side calls (titles, summaries, token counts) never
//! shift the script — and, once every step is answered, with the scenario's final text. Tool names
//! are matched by suffix against the tools the request offers (`mcp__ever__task_done` for Claude
//! Code, whatever Codex names an MCP tool), so one scenario drives every runtime.
//!
//! Shapes: Anthropic Messages (streamed or not), `OpenAI` Responses (streamed or not), `OpenAI` Chat
//! Completions (streamed or not).

use serde_json::{Value, json};

/// One step: call the tool whose name ends with `tool`, with `input`.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// A tool name suffix (`task_done`, `get_task`, `Bash` …).
    pub tool: String,
    /// The tool input.
    pub input: Value,
}

/// A scenario.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Scenario {
    /// The tool calls, in order.
    pub steps: Vec<Step>,
    /// The text after the last step.
    pub final_text: String,
    /// The shape of `ask_client`: after some tool results, end the turn until the client's answer is
    /// in the conversation (the run resumed with it).
    pub pause: Option<Pause>,
}

/// A pause in a scenario.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pause {
    /// After this many tool results.
    pub after: usize,
    /// What the model says, ending its turn.
    pub text: String,
    /// The text whose arrival ends the pause (the client's answer).
    pub until: String,
}

/// What the gateway answers.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// Call this tool (its full name in the request, the step input).
    Tool {
        /// The step number.
        step: usize,
        /// The full tool name.
        name: String,
        /// The input.
        input: Value,
    },
    /// Say this and end the turn.
    Text(String),
}

/// The tool names a request offers; a Responses `namespace` (how Codex offers MCP tools) yields
/// `namespace/name`.
fn tool_names(path: &str, body: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for t in body["tools"].as_array().into_iter().flatten() {
        if path == "/v1/chat/completions" {
            out.extend(t["function"]["name"].as_str().map(str::to_owned));
        } else if t["type"] == "namespace" {
            let ns = t["name"].as_str().unwrap_or_default();
            for inner in t["tools"].as_array().into_iter().flatten() {
                if let Some(name) = inner["name"].as_str() {
                    out.push(format!("{ns}/{name}"));
                }
            }
        } else {
            out.extend(t["name"].as_str().map(str::to_owned));
        }
    }
    out
}

/// How many tool results the conversation already holds.
#[must_use]
pub fn results_in(path: &str, body: &Value) -> usize {
    match path {
        "/v1/messages" => body["messages"].as_array().map_or(0, |ms| {
            ms.iter()
                .filter_map(|m| m["content"].as_array())
                .flatten()
                .filter(|c| c["type"] == "tool_result")
                .count()
        }),
        "/v1/responses" => body["input"].as_array().map_or(0, |items| {
            items
                .iter()
                .filter(|i| {
                    matches!(
                        i["type"].as_str(),
                        Some("function_call_output" | "custom_tool_call_output")
                    )
                })
                .count()
        }),
        _ => body["messages"]
            .as_array()
            .map_or(0, |ms| ms.iter().filter(|m| m["role"] == "tool").count()),
    }
}

/// Whether `text` is in the conversation (a harness may merge a new user message into the turn
/// that holds the last tool results, so its position says nothing).
fn mentions(path: &str, body: &Value, text: &str) -> bool {
    let history = if path == "/v1/responses" {
        &body["input"]
    } else {
        &body["messages"]
    };
    history.to_string().contains(text)
}

impl Scenario {
    /// The answer to one request, or `None` when the request offers no tools (a side call: answered
    /// from the recordings).
    #[must_use]
    pub fn answer(&self, path: &str, body: &Value) -> Option<Answer> {
        let names = tool_names(path, body);
        if names.is_empty() {
            return None;
        }
        let n = results_in(path, body);
        if let Some(pause) = &self.pause
            && n == pause.after
            && !mentions(path, body, &pause.until)
        {
            return Some(Answer::Text(pause.text.clone()));
        }
        let Some(step) = self.steps.get(n) else {
            return Some(Answer::Text(self.final_text.clone()));
        };
        let name = names
            .iter()
            .find(|name| {
                name.as_str() == step.tool
                    || [
                        format!("_{}", step.tool),
                        format!(".{}", step.tool),
                        format!("/{}", step.tool),
                    ]
                    .iter()
                    .any(|suffix| name.ends_with(suffix.as_str()))
            })
            .cloned()?;
        Some(Answer::Tool {
            step: n,
            name,
            input: step.input.clone(),
        })
    }
}

fn sse(events: &[(&str, Value)]) -> String {
    events
        .iter()
        .map(|(name, data)| {
            if name.is_empty() {
                format!("data: {data}\n\n")
            } else {
                format!("event: {name}\ndata: {data}\n\n")
            }
        })
        .collect()
}

/// The body for an answer: `(content type, bytes)`.
#[must_use]
#[allow(clippy::too_many_lines, reason = "three wire shapes, streamed and not")]
pub fn render(path: &str, body: &Value, answer: &Answer) -> (String, Vec<u8>) {
    let model = body["model"].as_str().unwrap_or("model").to_owned();
    let stream = body["stream"].as_bool() == Some(true);
    let usage_in = 900;
    let usage_out = 30;
    match path {
        "/v1/messages" => {
            let (block, stop) = match answer {
                Answer::Tool { step, name, input } => (
                    json!({ "type": "tool_use", "id": format!("toolu_fake{step:03}"), "name": name, "input": input }),
                    "tool_use",
                ),
                Answer::Text(text) => (json!({ "type": "text", "text": text }), "end_turn"),
            };
            if !stream {
                let msg = json!({
                    "id": "msg_scn", "type": "message", "role": "assistant", "model": model,
                    "content": [block], "stop_reason": stop, "stop_sequence": null,
                    "usage": { "input_tokens": usage_in, "output_tokens": usage_out, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0 }
                });
                return ("application/json".into(), msg.to_string().into_bytes());
            }
            let start_block = match answer {
                Answer::Tool { step, name, .. } => {
                    json!({ "type": "tool_use", "id": format!("toolu_fake{step:03}"), "name": name, "input": {} })
                }
                Answer::Text(_) => json!({ "type": "text", "text": "" }),
            };
            let delta = match answer {
                Answer::Tool { input, .. } => {
                    json!({ "type": "input_json_delta", "partial_json": input.to_string() })
                }
                Answer::Text(text) => json!({ "type": "text_delta", "text": text }),
            };
            let text = sse(&[
                (
                    "message_start",
                    json!({ "type": "message_start", "message": {
                    "id": "msg_scn", "type": "message", "role": "assistant", "model": model, "content": [],
                    "stop_reason": null, "stop_sequence": null,
                    "usage": { "input_tokens": usage_in, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1 } } }),
                ),
                (
                    "content_block_start",
                    json!({ "type": "content_block_start", "index": 0, "content_block": start_block }),
                ),
                (
                    "content_block_delta",
                    json!({ "type": "content_block_delta", "index": 0, "delta": delta }),
                ),
                (
                    "content_block_stop",
                    json!({ "type": "content_block_stop", "index": 0 }),
                ),
                (
                    "message_delta",
                    json!({ "type": "message_delta", "delta": { "stop_reason": stop, "stop_sequence": null }, "usage": { "output_tokens": usage_out } }),
                ),
                ("message_stop", json!({ "type": "message_stop" })),
            ]);
            ("text/event-stream".into(), text.into_bytes())
        }
        "/v1/responses" => {
            let item = match answer {
                Answer::Tool { step, name, input } => {
                    let mut item = json!({
                        "id": format!("fc_fake{step:03}"), "type": "function_call", "status": "completed",
                        "call_id": format!("call_fake{step:03}"), "name": name, "arguments": input.to_string()
                    });
                    if let Some((ns, tool)) = name.split_once('/') {
                        item["namespace"] = json!(ns);
                        item["name"] = json!(tool);
                    }
                    item
                }
                Answer::Text(text) => json!({
                    "id": "msg_scn", "type": "message", "status": "completed", "role": "assistant",
                    "content": [{ "type": "output_text", "text": text, "annotations": [] }]
                }),
            };
            let usage = json!({ "input_tokens": usage_in, "input_tokens_details": { "cached_tokens": 0 }, "output_tokens": usage_out, "output_tokens_details": { "reasoning_tokens": 0 }, "total_tokens": usage_in + usage_out });
            let response = |status: &str, output: Value, usage: Value| {
                json!({
                    "id": "resp_scn", "object": "response", "created_at": 1_793_000_000, "status": status,
                    "model": model, "output": output, "usage": usage
                })
            };
            if !stream {
                return (
                    "application/json".into(),
                    response("completed", json!([item]), usage)
                        .to_string()
                        .into_bytes(),
                );
            }
            let mut events = vec![
                (
                    "response.created",
                    json!({ "type": "response.created", "sequence_number": 0, "response": response("in_progress", json!([]), Value::Null) }),
                ),
                (
                    "response.output_item.added",
                    json!({ "type": "response.output_item.added", "sequence_number": 1, "output_index": 0, "item": item }),
                ),
            ];
            if let Answer::Text(text) = answer {
                events.push(("response.output_text.delta", json!({ "type": "response.output_text.delta", "sequence_number": 2, "item_id": "msg_scn", "output_index": 0, "content_index": 0, "delta": text })));
            }
            events.push(("response.output_item.done", json!({ "type": "response.output_item.done", "sequence_number": 3, "output_index": 0, "item": item })));
            events.push(("response.completed", json!({ "type": "response.completed", "sequence_number": 4, "response": response("completed", json!([item]), usage) })));
            ("text/event-stream".into(), sse(&events).into_bytes())
        }
        _ => {
            let (message, finish) = match answer {
                Answer::Tool { step, name, input } => (
                    json!({ "role": "assistant", "content": null, "tool_calls": [{ "id": format!("call_fake{step:03}"), "type": "function", "function": { "name": name, "arguments": input.to_string() } }] }),
                    "tool_calls",
                ),
                Answer::Text(text) => (json!({ "role": "assistant", "content": text }), "stop"),
            };
            let usage = json!({ "prompt_tokens": usage_in, "completion_tokens": usage_out, "total_tokens": usage_in + usage_out, "prompt_tokens_details": { "cached_tokens": 0 } });
            if !stream {
                let body = json!({ "id": "chatcmpl-scn", "object": "chat.completion", "created": 1_793_000_000, "model": model,
                    "choices": [{ "index": 0, "message": message, "finish_reason": finish }], "usage": usage });
                return ("application/json".into(), body.to_string().into_bytes());
            }
            let mut delta = message.clone();
            if let Some(calls) = delta["tool_calls"].as_array_mut() {
                for (i, c) in calls.iter_mut().enumerate() {
                    c["index"] = json!(i);
                }
            }
            let text = sse(&[
                (
                    "",
                    json!({ "id": "chatcmpl-scn", "object": "chat.completion.chunk", "created": 1_793_000_000, "model": model, "choices": [{ "index": 0, "delta": delta, "finish_reason": null }] }),
                ),
                (
                    "",
                    json!({ "id": "chatcmpl-scn", "object": "chat.completion.chunk", "created": 1_793_000_000, "model": model, "choices": [{ "index": 0, "delta": {}, "finish_reason": finish }] }),
                ),
                (
                    "",
                    json!({ "id": "chatcmpl-scn", "object": "chat.completion.chunk", "created": 1_793_000_000, "model": model, "choices": [], "usage": usage }),
                ),
            ]) + "data: [DONE]\n\n";
            ("text/event-stream".into(), text.into_bytes())
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Answer, Scenario, Step, render, results_in};

    fn scenario() -> Scenario {
        Scenario {
            steps: vec![
                Step {
                    tool: "get_task".into(),
                    input: json!({}),
                },
                Step {
                    tool: "task_done".into(),
                    input: json!({"outcome": "completed", "summary": "ok"}),
                },
            ],
            final_text: "Done.".into(),
            pause: None,
        }
    }

    /// `ask_client`: the turn ends after the question, and the client's answer moves the script on.
    #[test]
    fn a_pause_waits_for_the_users_answer() {
        let mut s = scenario();
        s.pause = Some(super::Pause {
            after: 1,
            text: "Waiting.".into(),
            until: "main, thanks".into(),
        });
        let tools = json!([{"name": "mcp__ever__get_task"}, {"name": "mcp__ever__task_done"}]);
        let asked = json!({"tools": tools, "messages": [
            {"role": "user", "content": "go"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "mcp__ever__get_task", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}
        ]});
        assert_eq!(
            s.answer("/v1/messages", &asked),
            Some(Answer::Text("Waiting.".into()))
        );
        let answered = json!({"tools": tools, "messages": [
            {"role": "user", "content": "go"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "mcp__ever__get_task", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "Waiting."}]},
            {"role": "user", "content": [{"type": "text", "text": "main, thanks"}]}
        ]});
        assert!(matches!(
            s.answer("/v1/messages", &answered),
            Some(Answer::Tool { step: 1, .. })
        ));
    }

    #[test]
    fn steps_follow_the_tool_results_whatever_the_side_calls() {
        let s = scenario();
        let tools = json!([{"name": "Bash"}, {"name": "mcp__ever__get_task"}, {"name": "mcp__ever__task_done"}]);
        let first = json!({"model": "claude-sonnet-5-5", "tools": tools, "messages": [{"role": "user", "content": "go"}]});
        assert!(
            matches!(s.answer("/v1/messages", &first), Some(Answer::Tool { step: 0, ref name, .. }) if name == "mcp__ever__get_task")
        );
        let second = json!({"tools": tools, "messages": [
            {"role": "user", "content": "go"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t0"}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t0"}]}
        ]});
        assert!(matches!(
            s.answer("/v1/messages", &second),
            Some(Answer::Tool { step: 1, .. })
        ));
        assert_eq!(
            s.answer("/v1/messages", &json!({"messages": []})),
            None,
            "a side call"
        );
        let codex = json!({"tools": [{"type": "function", "name": "exec_command"},
            {"type": "namespace", "name": "mcp__ever", "tools": [{"type": "function", "name": "get_task"}, {"type": "function", "name": "task_done"}]}],
            "input": [{"type": "function_call_output", "call_id": "c"}]});
        assert_eq!(results_in("/v1/responses", &codex), 1);
        assert!(
            matches!(s.answer("/v1/responses", &codex), Some(Answer::Tool { ref name, .. }) if name == "mcp__ever/task_done")
        );
        let (ct, body) = render(
            "/v1/messages",
            &json!({"stream": true, "model": "m"}),
            &Answer::Text("hi".into()),
        );
        assert_eq!(ct, "text/event-stream");
        assert!(String::from_utf8(body).unwrap().contains("end_turn"));
        let (_, body) = render(
            "/v1/responses",
            &json!({"stream": true}),
            &s.answer("/v1/responses", &codex).unwrap(),
        );
        let text = String::from_utf8(body).unwrap();
        assert!(
            text.contains("\"function_call\"") && text.contains("\"namespace\":\"mcp__ever\""),
            "{text}"
        );
    }
}
