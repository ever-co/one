//! Long-running host operations are tasks (decision 13a): a command that may outlive one round
//! trip (an engine install, an image pull, a volume stream) runs as a task whose id is the
//! command's idempotency key. Sending the same key again returns the task's state instead of
//! starting it again.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Where a task stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// The agent has no record of the key.
    #[default]
    NotStarted,
    /// It runs.
    InProgress,
    /// It ended well; its result is kept until `task.clean`.
    Succeeded,
    /// It ended badly; its error is kept until `task.clean`.
    Failed,
    /// A state a newer agent reports and this build does not know.
    #[serde(other)]
    Unknown,
}

impl TaskState {
    /// Whether the task has ended.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed)
    }
}

/// A task as the agent reports it (`task.status`, and the answer to a re-sent key).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TaskStatus {
    /// The task's id: the idempotency key of the command that started it.
    pub key: String,
    /// The command that started it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    /// Where it stands.
    pub state: TaskState,
    /// Progress so far, the task's own shape (a percentage, a step name).
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub progress: Value,
    /// What it returned, once it succeeded.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub result: Value,
    /// Why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Where it failed and what to do next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<crate::command::Failure>,
    /// When it started, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// When it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
}

impl TaskStatus {
    /// The answer for a key the agent has no record of.
    #[must_use]
    pub fn not_started(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{TaskState, TaskStatus};

    #[test]
    fn states_have_their_wire_names_and_newer_ones_read_as_unknown() {
        for (state, name) in [
            (TaskState::NotStarted, "not_started"),
            (TaskState::InProgress, "in_progress"),
            (TaskState::Succeeded, "succeeded"),
            (TaskState::Failed, "failed"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), name);
            assert_eq!(
                serde_json::from_value::<TaskState>(name.into()).unwrap(),
                state
            );
        }
        assert_eq!(
            serde_json::from_value::<TaskState>("paused".into()).unwrap(),
            TaskState::Unknown
        );
        assert!(TaskState::Succeeded.is_terminal() && TaskState::Failed.is_terminal());
        assert!(!TaskState::InProgress.is_terminal() && !TaskState::NotStarted.is_terminal());
    }

    #[test]
    fn an_unknown_key_is_not_started() {
        let status = TaskStatus::not_started("prg_1:install:3");
        assert_eq!(status.state, TaskState::NotStarted);
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            serde_json::json!({ "key": "prg_1:install:3", "state": "not_started" })
        );
    }
}
