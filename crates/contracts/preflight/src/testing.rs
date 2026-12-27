//! Scripted checks and explainers (feature `testing`): fixed answers, an optional delay, an
//! optional error, for the tests of the crates that run the slots.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};

use crate::checks::PreflightCheck;
use crate::explain::{Explainer, Explanation, FailureFacts, NextStep};
use crate::finding::Finding;
use crate::input::PreflightInput;

/// A check that answers fixed findings, after an optional delay, or fails.
#[derive(Debug, Clone)]
pub struct ScriptedCheck {
    id: String,
    findings: Vec<Finding>,
    delay: Option<Duration>,
    error: Option<String>,
    workspace: Option<WorkspaceId>,
}

impl ScriptedCheck {
    /// A check `id` that answers `findings`.
    #[must_use]
    pub fn new(id: impl Into<String>, findings: Vec<Finding>) -> Self {
        Self {
            id: id.into(),
            findings,
            delay: None,
            error: None,
            workspace: None,
        }
    }

    /// The same check, answering after `delay`.
    #[must_use]
    pub fn sleeping(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    /// The same check, failing with `message` instead of answering.
    #[must_use]
    pub fn failing(mut self, message: impl Into<String>) -> Self {
        self.error = Some(message.into());
        self
    }

    /// The same check, applying to inputs of `workspace` only.
    #[must_use]
    pub fn only_for(mut self, workspace: WorkspaceId) -> Self {
        self.workspace = Some(workspace);
        self
    }
}

#[async_trait]
impl PreflightCheck for ScriptedCheck {
    fn id(&self) -> &str {
        &self.id
    }

    fn applies(&self, input: &PreflightInput) -> bool {
        self.workspace.is_none_or(|ws| ws == input.workspace)
    }

    async fn check(&self, _input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        match &self.error {
            Some(message) => Err(OneError::Upstream {
                service: self.id.clone(),
                message: message.clone(),
            }),
            None => Ok(self.findings.clone()),
        }
    }
}

/// An explainer that recognises failures by phase, exit code or a piece of the message.
#[derive(Debug, Clone)]
pub struct ScriptedExplainer {
    id: String,
    cause: String,
    fix: String,
    next: NextStep,
    phase: Option<String>,
    exit_code: Option<i32>,
    message_contains: Option<String>,
}

impl ScriptedExplainer {
    /// An explainer `id` answering `cause` and `next` for every failure (narrow it with the
    /// `on_*` methods).
    #[must_use]
    pub fn new(id: impl Into<String>, cause: impl Into<String>, next: NextStep) -> Self {
        Self {
            id: id.into(),
            cause: cause.into(),
            fix: "see the cause".into(),
            next,
            phase: None,
            exit_code: None,
            message_contains: None,
        }
    }

    /// Only failures in `phase`.
    #[must_use]
    pub fn on_phase(mut self, phase: impl Into<String>) -> Self {
        self.phase = Some(phase.into());
        self
    }

    /// Only failures with this exit code.
    #[must_use]
    pub fn on_exit_code(mut self, code: i32) -> Self {
        self.exit_code = Some(code);
        self
    }

    /// Only failures whose message or last lines contain `text`.
    #[must_use]
    pub fn on_message(mut self, text: impl Into<String>) -> Self {
        self.message_contains = Some(text.into());
        self
    }

    /// The fix it answers.
    #[must_use]
    pub fn with_fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = fix.into();
        self
    }

    /// Whether it recognises `facts`.
    #[must_use]
    pub fn matches(&self, facts: &FailureFacts) -> bool {
        self.phase.as_ref().is_none_or(|p| *p == facts.phase)
            && self.exit_code.is_none_or(|c| Some(c) == facts.exit_code)
            && self.message_contains.as_ref().is_none_or(|t| {
                facts.message.contains(t.as_str())
                    || facts.last_lines.iter().any(|l| l.contains(t.as_str()))
            })
    }
}

#[async_trait]
impl Explainer for ScriptedExplainer {
    fn id(&self) -> &str {
        &self.id
    }

    async fn explain(&self, facts: &FailureFacts) -> Option<Explanation> {
        self.matches(facts).then(|| Explanation {
            cause: self.cause.clone(),
            fix: self.fix.clone(),
            next: self.next,
            explainer: String::new(),
        })
    }
}
