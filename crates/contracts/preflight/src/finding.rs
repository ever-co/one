//! What a check reports: a [`Finding`] with its [`Level`] and, when the caller can act on it, the
//! [`Next`] thing to do.

use serde::{Deserialize, Serialize};

/// The code of the warning a check that failed or ran out of time is replaced by.
pub const CHECK_UNAVAILABLE: &str = "check_unavailable";

/// How much a finding matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// The plan cannot work: create refuses while one is listed.
    Blocker,
    /// It may work, but something is off or could not be checked.
    Warning,
    /// Worth knowing (for example "the environment will be created").
    Info,
}

/// What the caller supplies or does next (spec decision 2): the codes a console, the CLI and an
/// agent act on without reading prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Next {
    /// Connect a Git host (a private repository, or push triggers).
    ConnectGit,
    /// Give a variable a value.
    SetVariable,
    /// Give a stack's port variables a value (`port_values`, at detect or plan): the person gives
    /// them, as a create's values; an assistant is not offered them (spec 083).
    SetPortValues,
    /// Choose the port the app listens on.
    PickPort,
    /// Choose the directory to deploy in a repository with several.
    PickRoot,
    /// Give build and start commands, or add a Dockerfile.
    SetBuild,
    /// Choose another target.
    PickTarget,
    /// Choose another name.
    ChangeName,
    /// Point the domain's DNS at the platform and check again.
    VerifyDomain,
    /// Nothing is missing.
    Ready,
}

impl Next {
    /// The wire code (`connect_git`, `set_variable`, …).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConnectGit => "connect_git",
            Self::SetVariable => "set_variable",
            Self::SetPortValues => "set_port_values",
            Self::PickPort => "pick_port",
            Self::PickRoot => "pick_root",
            Self::SetBuild => "set_build",
            Self::PickTarget => "pick_target",
            Self::ChangeName => "change_name",
            Self::VerifyDomain => "verify_domain",
            Self::Ready => "ready",
        }
    }
}

/// One thing a check found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// A stable code (`source.private`, `variable.required_empty`, `check_unavailable`).
    pub code: String,
    /// How much it matters.
    pub level: Level,
    /// What it is about: a variable's name, a port, a branch, a check's id.
    pub subject: String,
    /// What to do about it, in words a person acts on.
    pub fix: String,
    /// The action code the caller offers for it, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Next>,
    /// The check that reported it (set by the slot, so a check cannot speak for another).
    #[serde(default)]
    pub check: String,
}

impl Finding {
    /// A finding of `check` at `level`.
    #[must_use]
    pub fn new(
        check: impl Into<String>,
        code: impl Into<String>,
        level: Level,
        subject: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            level,
            subject: subject.into(),
            fix: fix.into(),
            next: None,
            check: check.into(),
        }
    }

    /// A [`Level::Blocker`].
    #[must_use]
    pub fn blocker(
        check: impl Into<String>,
        code: impl Into<String>,
        subject: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self::new(check, code, Level::Blocker, subject, fix)
    }

    /// A [`Level::Warning`].
    #[must_use]
    pub fn warning(
        check: impl Into<String>,
        code: impl Into<String>,
        subject: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self::new(check, code, Level::Warning, subject, fix)
    }

    /// A [`Level::Info`].
    #[must_use]
    pub fn info(
        check: impl Into<String>,
        code: impl Into<String>,
        subject: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self::new(check, code, Level::Info, subject, fix)
    }

    /// The same finding with the action code the caller offers for it.
    #[must_use]
    pub fn with_next(mut self, next: Next) -> Self {
        self.next = Some(next);
        self
    }

    /// Whether it stops a create.
    #[must_use]
    pub fn is_blocker(&self) -> bool {
        self.level == Level::Blocker
    }

    /// The warning that stands in for a check that failed or did not answer in time. The reason is
    /// coarse on purpose: a host's error text stays out of what people and agents read.
    #[must_use]
    pub fn unavailable(check: &str, reason: &str) -> Self {
        Self::warning(
            check,
            CHECK_UNAVAILABLE,
            check,
            format!(
                "The check `{check}` could not answer ({reason}). Try again, or go on knowing it was not checked."
            ),
        )
    }
}

/// Whether any finding stops a create.
#[must_use]
pub fn has_blocker(findings: &[Finding]) -> bool {
    findings.iter().any(Finding::is_blocker)
}

#[cfg(test)]
mod tests {
    use super::{Finding, Level, Next, has_blocker};

    #[test]
    fn codes_are_snake_case_on_the_wire() {
        let f = Finding::blocker("source.access", "source.private", "acme/site", "connect it")
            .with_next(Next::ConnectGit);
        let wire = serde_json::to_value(&f).unwrap();
        assert_eq!(wire["level"], "blocker");
        assert_eq!(wire["next"], "connect_git");
        assert_eq!(Next::ConnectGit.as_str(), "connect_git");
        let back: Finding = serde_json::from_value(wire).unwrap();
        assert_eq!(back, f);
        // A finding without a next action leaves the key out, and reads back without it.
        let plain = Finding::info("names.free", "environment.missing", "production", "created");
        let wire = serde_json::to_value(&plain).unwrap();
        assert!(wire.get("next").is_none(), "{wire}");
        for next in [
            Next::ConnectGit,
            Next::SetVariable,
            Next::SetPortValues,
            Next::PickPort,
            Next::PickRoot,
            Next::SetBuild,
            Next::PickTarget,
            Next::ChangeName,
            Next::VerifyDomain,
            Next::Ready,
        ] {
            assert_eq!(serde_json::to_value(next).unwrap(), next.as_str());
        }
    }

    #[test]
    fn only_a_blocker_blocks() {
        let warning = Finding::warning("c", "x", "s", "f");
        let info = Finding::info("c", "x", "s", "f");
        assert!(!has_blocker(&[warning.clone(), info.clone()]));
        // Control: one blocker among them blocks.
        let blocker = Finding::blocker("c", "x", "s", "f");
        assert!(has_blocker(&[warning, blocker, info]));
        assert!(Level::Blocker < Level::Warning && Level::Warning < Level::Info);
    }
}
