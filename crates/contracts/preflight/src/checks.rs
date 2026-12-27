//! Checks and the slot that runs them.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;

use crate::finding::Finding;
use crate::input::PreflightInput;

/// The longest one check may take before it counts as unavailable.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(3);
/// The longest a whole run may take; checks still running then count as unavailable.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(8);

/// One pre-flight check. The plugin that owns the data owns the check, and registers it into
/// [`PreflightChecks`] at `init`.
///
/// A check runs on its own task under a deadline, so a slow or panicking check is contained, but
/// a check must **yield**: blocking a thread (a synchronous network or file call) cannot be timed
/// out. Use the async clients the platform already has.
#[async_trait]
pub trait PreflightCheck: Send + Sync {
    /// A stable id (`source.access`, `variables.required`): every finding it reports carries it.
    fn id(&self) -> &str;

    /// Whether the check has anything to say about `input` (a target check skips an input with no
    /// target kind it knows). By default every input.
    fn applies(&self, input: &PreflightInput) -> bool {
        let _ = input;
        true
    }

    /// What the check found; an empty list means "nothing wrong".
    ///
    /// # Errors
    /// Any failure: the slot reports it as one [`crate::CHECK_UNAVAILABLE`] warning.
    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError>;
}

/// The checks slot: every registered check runs in parallel; each has [`CHECK_TIMEOUT`] and the
/// whole run [`RUN_TIMEOUT`]. A check that errs, panics or runs out of time is replaced by one
/// [`crate::CHECK_UNAVAILABLE`] warning naming it, so one slow host never hides the rest.
#[derive(Clone)]
pub struct PreflightChecks {
    inner: Arc<RwLock<Vec<Arc<dyn PreflightCheck>>>>,
    per_check: Duration,
    total: Duration,
}

impl Default for PreflightChecks {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for PreflightChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreflightChecks")
            .field("checks", &self.ids())
            .finish_non_exhaustive()
    }
}

impl PreflightChecks {
    /// An empty slot with the standard budget.
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeouts(CHECK_TIMEOUT, RUN_TIMEOUT)
    }

    /// An empty slot with another budget (tests and tools).
    #[must_use]
    pub fn with_timeouts(per_check: Duration, total: Duration) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Vec::new())),
            per_check,
            total,
        }
    }

    /// Registers `check`. A check with the same id is replaced in its place, so a plugin that
    /// registers again (a second app in one process) never runs twice.
    pub fn register(&self, check: Arc<dyn PreflightCheck>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = list.iter_mut().find(|c| c.id() == check.id()) {
            *slot = check;
        } else {
            list.push(check);
        }
    }

    /// The ids of the registered checks, in registration order.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|c| c.id().to_owned())
            .collect()
    }

    /// Runs every check that applies to `input`, in parallel, and answers their findings in
    /// registration order. Each finding's `check` is the id of the check that reported it.
    /// `applies` runs on the check's own task too: a panic there is the check's, not the caller's.
    pub async fn run(&self, input: &PreflightInput) -> Vec<Finding> {
        let checks: Vec<Arc<dyn PreflightCheck>> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if checks.is_empty() {
            return Vec::new();
        }
        let shared = Arc::new(input.clone());
        let mut set = tokio::task::JoinSet::new();
        for (i, check) in checks.iter().enumerate() {
            let check = check.clone();
            let input = shared.clone();
            let per_check = self.per_check;
            set.spawn(async move {
                let answer = tokio::time::timeout(per_check, async {
                    if check.applies(&input) {
                        check.check(&input).await
                    } else {
                        Ok(Vec::new())
                    }
                })
                .await;
                (i, answer)
            });
        }
        let deadline = tokio::time::Instant::now() + self.total;
        let mut answers: Vec<Option<Vec<Finding>>> = vec![None; checks.len()];
        loop {
            match tokio::time::timeout_at(deadline, set.join_next()).await {
                Ok(Some(Ok((i, answer)))) => {
                    let id = checks[i].id();
                    answers[i] = Some(match answer {
                        Ok(Ok(found)) => found
                            .into_iter()
                            .map(|mut f| {
                                id.clone_into(&mut f.check);
                                f
                            })
                            .collect(),
                        Ok(Err(_)) => vec![Finding::unavailable(id, "it failed")],
                        Err(_) => vec![Finding::unavailable(id, "it timed out")],
                    });
                }
                // A check that panicked leaves its answer empty: reported below.
                Ok(Some(Err(_))) => {}
                Ok(None) => break,
                Err(_) => {
                    set.abort_all();
                    break;
                }
            }
        }
        answers
            .into_iter()
            .zip(&checks)
            .flat_map(|(answer, check)| {
                answer
                    .unwrap_or_else(|| vec![Finding::unavailable(check.id(), "it did not answer")])
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::time::Instant;

    use async_trait::async_trait;
    use ever_one_core::{OneError, Principal, WorkspaceId};

    use super::{PreflightCheck, PreflightChecks};
    use crate::testing::ScriptedCheck;
    use crate::{CHECK_UNAVAILABLE, Finding, Level, PreflightInput};

    fn input() -> PreflightInput {
        PreflightInput::new(WorkspaceId::new(), Principal::Anonymous)
    }

    fn found(id: &str) -> ScriptedCheck {
        ScriptedCheck::new(id, vec![Finding::blocker("", "x.found", "s", "fix it")])
    }

    /// A check that sleeps 5 s is one `check_unavailable` warning, and the run ends within 8.5 s; a
    /// check that answers in 1 s keeps its findings (the control).
    #[tokio::test(start_paused = true)]
    async fn a_slow_check_is_one_warning_and_a_prompt_one_keeps_its_findings() {
        let slot = PreflightChecks::new();
        slot.register(Arc::new(found("slow").sleeping(Duration::from_secs(5))));
        slot.register(Arc::new(found("prompt").sleeping(Duration::from_secs(1))));
        let started = Instant::now();
        let findings = slot.run(&input()).await;
        assert!(
            started.elapsed() < Duration::from_millis(8_500),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert_eq!(findings[0].code, CHECK_UNAVAILABLE);
        assert_eq!(findings[0].level, Level::Warning);
        assert_eq!(findings[0].check, "slow");
        assert_eq!(findings[0].subject, "slow");
        // The control: the prompt check's own finding, under its own id.
        assert_eq!(findings[1].code, "x.found");
        assert_eq!(findings[1].check, "prompt");
    }

    #[tokio::test(start_paused = true)]
    async fn the_whole_run_has_a_ceiling() {
        // Each check may take 10 s, but the run only 200 ms: the slow one is cut by the ceiling.
        let slot =
            PreflightChecks::with_timeouts(Duration::from_secs(10), Duration::from_millis(200));
        slot.register(Arc::new(found("slow").sleeping(Duration::from_secs(5))));
        slot.register(Arc::new(found("quick")));
        let started = Instant::now();
        let findings = slot.run(&input()).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        let codes: Vec<(&str, &str)> = findings
            .iter()
            .map(|f| (f.check.as_str(), f.code.as_str()))
            .collect();
        assert_eq!(codes, [("slow", CHECK_UNAVAILABLE), ("quick", "x.found")]);
    }

    struct Panics;

    #[async_trait]
    impl PreflightCheck for Panics {
        fn id(&self) -> &'static str {
            "panics"
        }
        async fn check(&self, _input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
            panic!("a broken check");
        }
    }

    struct PanicsInApplies;

    #[async_trait]
    impl PreflightCheck for PanicsInApplies {
        fn id(&self) -> &'static str {
            "applies.panics"
        }
        fn applies(&self, _input: &PreflightInput) -> bool {
            panic!("a broken applies");
        }
        async fn check(&self, _input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
            Ok(Vec::new())
        }
    }

    /// A panic in `applies` is the check's own failure, contained like one in `check` (uncontained,
    /// it would unwind the caller); the other checks still answer (the control).
    #[tokio::test]
    async fn a_panic_in_applies_is_contained() {
        let slot = PreflightChecks::new();
        slot.register(Arc::new(PanicsInApplies));
        slot.register(Arc::new(found("after")));
        let findings = slot.run(&input()).await;
        let codes: Vec<(&str, &str)> = findings
            .iter()
            .map(|f| (f.check.as_str(), f.code.as_str()))
            .collect();
        assert_eq!(
            codes,
            [("applies.panics", CHECK_UNAVAILABLE), ("after", "x.found")]
        );
    }

    struct OnlyWithTarget;

    #[async_trait]
    impl PreflightCheck for OnlyWithTarget {
        fn id(&self) -> &'static str {
            "target.only"
        }
        fn applies(&self, input: &PreflightInput) -> bool {
            input.target.is_some()
        }
        async fn check(&self, _input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
            Ok(vec![Finding::info("", "target.seen", "t", "none")])
        }
    }

    #[tokio::test]
    async fn errors_and_panics_are_unavailable_and_checks_that_do_not_apply_say_nothing() {
        let slot = PreflightChecks::new();
        slot.register(Arc::new(found("failing").failing("the host said no")));
        slot.register(Arc::new(Panics));
        slot.register(Arc::new(OnlyWithTarget));
        let findings = slot.run(&input()).await;
        let codes: Vec<(&str, &str)> = findings
            .iter()
            .map(|f| (f.check.as_str(), f.code.as_str()))
            .collect();
        assert_eq!(
            codes,
            [
                ("failing", CHECK_UNAVAILABLE),
                ("panics", CHECK_UNAVAILABLE)
            ]
        );
        // The host's own words never reach the finding.
        assert!(
            !findings[0].fix.contains("the host said no"),
            "{findings:?}"
        );
        // Control: with a target, the check that applies to it answers.
        let mut with_target = input();
        with_target.target = Some("tgt_x".into());
        let findings = slot.run(&with_target).await;
        assert!(
            findings.iter().any(|f| f.code == "target.seen"),
            "{findings:?}"
        );
    }

    #[tokio::test]
    async fn a_check_registered_again_replaces_itself_and_cannot_speak_for_another() {
        let slot = PreflightChecks::new();
        assert!(
            slot.run(&input()).await.is_empty(),
            "an empty slot finds nothing"
        );
        slot.register(Arc::new(found("a")));
        slot.register(Arc::new(found("b")));
        slot.register(Arc::new(ScriptedCheck::new(
            "a",
            vec![Finding::warning("b", "a.again", "s", "f")],
        )));
        assert_eq!(slot.ids(), ["a", "b"]);
        let findings = slot.run(&input()).await;
        assert_eq!(findings[0].code, "a.again");
        assert_eq!(findings[0].check, "a", "the slot sets the reporting check");
    }
}
