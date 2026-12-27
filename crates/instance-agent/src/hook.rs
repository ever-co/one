//! `ever-instance-agent hook <event>` (IA §6.4; spec 016 decisions 21–22): Claude Code's hooks (and
//! the SDK bridge's) ask the supervisor over `hook.sock`. `PreToolUse` gets the §7.4 / §5.3 verdict
//! and fails closed; the other events count as activity.

use std::time::Duration;

use serde_json::{Value, json};

/// How long `PreToolUse` waits for the supervisor before it denies (the hook itself is given 30 s
/// and blocks on failure: `onFailure: "block"`).
pub const PRE_TOOL_DEADLINE: Duration = Duration::from_secs(20);

/// How long an activity hook waits (it never blocks the tool).
const ACTIVITY_DEADLINE: Duration = Duration::from_secs(5);

/// The hook's answer: what to print on stdout (Claude Code's hook JSON), and the exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookAnswer {
    /// Stdout.
    pub stdout: String,
    /// Exit status.
    pub code: i32,
}

/// A `PreToolUse` allowance in Claude Code's format.
#[must_use]
pub fn allow() -> HookAnswer {
    HookAnswer {
        stdout: json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": "allow" } }).to_string(),
        code: 0,
    }
}

/// A `PreToolUse` denial in Claude Code's format.
#[must_use]
pub fn deny(reason: &str) -> HookAnswer {
    HookAnswer {
        stdout: json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        })
        .to_string(),
        code: 0,
    }
}

/// Answers one hook. `ask` sends a request to the supervisor.
pub async fn answer<F, Fut>(event: &str, input: &Value, run_id: Option<&str>, ask: F) -> HookAnswer
where
    F: FnOnce(crate::ipc::Request) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Value>>,
{
    answer_within(event, input, run_id, PRE_TOOL_DEADLINE, ask).await
}

/// [`answer`] with the `PreToolUse` deadline given: no answer in time is a denial.
pub async fn answer_within<F, Fut>(
    event: &str,
    input: &Value,
    run_id: Option<&str>,
    deadline: Duration,
    ask: F,
) -> HookAnswer
where
    F: FnOnce(crate::ipc::Request) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Value>>,
{
    let quiet = HookAnswer {
        stdout: String::new(),
        code: 0,
    };
    let Some(run_id) = run_id.filter(|r| !r.is_empty()) else {
        return if event == "PreToolUse" {
            deny("no run is bound to this session (EVER_RUN_ID is missing)")
        } else {
            quiet
        };
    };
    if event == "PreToolUse" {
        let request = crate::ipc::Request::PreTool {
            run_id: run_id.to_owned(),
            tool: input["tool_name"].as_str().unwrap_or_default().to_owned(),
            input: input["tool_input"].clone(),
        };
        return match tokio::time::timeout(deadline, ask(request)).await {
            // IA §6.4: allowed tools run without a prompt (a non-interactive run cannot answer one).
            Ok(Ok(v)) if v["ok"]["decision"] == "allow" => allow(),
            Ok(Ok(v)) => deny(
                v["ok"]["reason"]
                    .as_str()
                    .or_else(|| v["error"].as_str())
                    .unwrap_or("refused by policy"),
            ),
            // Fail closed: no supervisor (or no answer in time), no tool.
            Ok(Err(_)) => deny("the instance supervisor is unreachable"),
            Err(_) => deny("the instance supervisor did not answer in time"),
        };
    }
    let _ = tokio::time::timeout(
        ACTIVITY_DEADLINE,
        ask(crate::ipc::Request::Hook {
            run_id: run_id.to_owned(),
            event: event.to_owned(),
        }),
    )
    .await;
    quiet
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{answer, answer_within};

    #[tokio::test]
    async fn pre_tool_use_fails_closed_and_denies_in_claude_codes_format() {
        let input = json!({"tool_name": "Bash", "tool_input": {"command": "git push --force"}});
        let denied = answer("PreToolUse", &input, Some("r"), |_| async {
            Ok(json!({"ok": {"decision": "deny", "reason": "force push"}}))
        })
        .await;
        let v: serde_json::Value = serde_json::from_str(&denied.stdout).unwrap();
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            v["hookSpecificOutput"]["permissionDecisionReason"],
            "force push"
        );
        let allowed = answer("PreToolUse", &input, Some("r"), |_| async {
            Ok(json!({"ok": {"decision": "allow"}}))
        })
        .await;
        assert!(
            allowed.stdout.contains("\"permissionDecision\":\"allow\""),
            "{}",
            allowed.stdout
        );
        let down = answer("PreToolUse", &input, Some("r"), |_| async {
            Err(anyhow::anyhow!("no socket"))
        })
        .await;
        assert!(down.stdout.contains("unreachable"));
        let unbound = answer("PreToolUse", &input, None, |_| async { Ok(json!({})) }).await;
        assert!(unbound.stdout.contains("deny"));
        let other = answer("PostToolUse", &input, Some("r"), |_| async {
            Err(anyhow::anyhow!("x"))
        })
        .await;
        assert_eq!((other.stdout.as_str(), other.code), ("", 0));
    }

    #[tokio::test]
    async fn a_supervisor_that_does_not_answer_in_time_is_a_denial() {
        let input = json!({"tool_name": "Bash", "tool_input": {"command": "ls"}});
        let slow = answer_within(
            "PreToolUse",
            &input,
            Some("r"),
            std::time::Duration::from_millis(50),
            |_| async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Ok(json!({"ok": {"decision": "allow"}}))
            },
        )
        .await;
        let v: serde_json::Value = serde_json::from_str(&slow.stdout).unwrap();
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(slow.stdout.contains("in time"), "{}", slow.stdout);
    }
}
