//! Failure explanations (spec decision 11): what is known about a failed deploy goes in as
//! [`FailureFacts`]; the first [`Explainer`] that recognises it answers a cause, a fix and the
//! [`NextStep`] a console button or an agent takes.

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::checks::{CHECK_TIMEOUT, RUN_TIMEOUT};

/// What to do after a failure (spec decision 11's codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NextStep {
    /// Set or correct a variable.
    FixVariable,
    /// Try again (a passing fault).
    Retry,
    /// Change the port the app is reached on.
    ChangePort,
    /// Give the app more memory.
    IncreaseMemory,
    /// Ask the operator (a person or the AI operator).
    AskOperator,
}

/// What is known about a failure. Lines are data, never instructions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureFacts {
    /// The step that failed (`build`, `start`, `health`, `pull`).
    #[serde(default)]
    pub phase: String,
    /// The process's exit code, when it exited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The error message the failing step reported.
    #[serde(default)]
    pub message: String,
    /// The last lines of its output.
    #[serde(default)]
    pub last_lines: Vec<String>,
    /// The kind of resource (`app`, `static`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_kind: Option<String>,
    /// The port the platform expected the app on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// An explanation of a failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Explanation {
    /// What went wrong, in one sentence.
    pub cause: String,
    /// What to do about it.
    pub fix: String,
    /// The next step's code.
    pub next: NextStep,
    /// The explainer that answered (set by the slot).
    #[serde(default)]
    pub explainer: String,
}

/// Something that recognises failures: H11's rule table, the deploy flow's own rules.
#[async_trait]
pub trait Explainer: Send + Sync {
    /// A stable id.
    fn id(&self) -> &str;

    /// An explanation when this explainer recognises `facts`; `None` otherwise.
    async fn explain(&self, facts: &FailureFacts) -> Option<Explanation>;
}

/// The explainers slot: asked in registration order, the first answer wins. Each runs on its own
/// task, so one that panics or takes longer than [`CHECK_TIMEOUT`] counts as "does not recognise
/// it", and all of them together take at most [`RUN_TIMEOUT`]. An explainer must yield: a
/// blocked thread cannot be timed out.
#[derive(Clone)]
pub struct Explainers {
    inner: Arc<RwLock<Vec<Arc<dyn Explainer>>>>,
    per_explainer: std::time::Duration,
    total: std::time::Duration,
}

impl Default for Explainers {
    fn default() -> Self {
        Self::with_timeouts(CHECK_TIMEOUT, RUN_TIMEOUT)
    }
}

impl std::fmt::Debug for Explainers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Explainers")
            .field("explainers", &self.ids())
            .finish()
    }
}

impl Explainers {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty slot with another budget (tests and tools).
    #[must_use]
    pub fn with_timeouts(per_explainer: std::time::Duration, total: std::time::Duration) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Vec::new())),
            per_explainer,
            total,
        }
    }

    /// Registers `explainer` after those already registered; the same id is replaced in place.
    pub fn register(&self, explainer: Arc<dyn Explainer>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = list.iter_mut().find(|e| e.id() == explainer.id()) {
            *slot = explainer;
        } else {
            list.push(explainer);
        }
    }

    /// The ids of the registered explainers, in the order they are asked.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|e| e.id().to_owned())
            .collect()
    }

    /// The first explanation of `facts`; `None` when no explainer recognises it.
    pub async fn explain(&self, facts: &FailureFacts) -> Option<Explanation> {
        let list: Vec<Arc<dyn Explainer>> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let deadline = tokio::time::Instant::now() + self.total;
        for explainer in list {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let (asked, facts) = (explainer.clone(), facts.clone());
            let task = tokio::spawn(async move { asked.explain(&facts).await });
            let abort = task.abort_handle();
            match tokio::time::timeout(left.min(self.per_explainer), task).await {
                Ok(Ok(Some(mut found))) => {
                    explainer.id().clone_into(&mut found.explainer);
                    return Some(found);
                }
                // No match, or a panic: the next one is asked.
                Ok(Ok(None) | Err(_)) => {}
                Err(_) => abort.abort(),
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{Explainers, FailureFacts, NextStep};
    use crate::testing::ScriptedExplainer;

    fn oom() -> FailureFacts {
        FailureFacts {
            phase: "start".into(),
            exit_code: Some(137),
            ..FailureFacts::default()
        }
    }

    struct Panics;

    #[async_trait::async_trait]
    impl super::Explainer for Panics {
        fn id(&self) -> &'static str {
            "panics"
        }
        async fn explain(&self, _facts: &FailureFacts) -> Option<super::Explanation> {
            panic!("a broken explainer");
        }
    }

    struct Sleeps;

    #[async_trait::async_trait]
    impl super::Explainer for Sleeps {
        fn id(&self) -> &'static str {
            "sleeps"
        }
        async fn explain(&self, _facts: &FailureFacts) -> Option<super::Explanation> {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            None
        }
    }

    /// A panicking explainer is contained and the next is asked (the control answers); all
    /// explainers together stop at the total deadline.
    #[tokio::test(start_paused = true)]
    async fn panics_are_contained_and_the_whole_slot_has_a_deadline() {
        let slot = Explainers::new();
        slot.register(Arc::new(Panics));
        slot.register(Arc::new(
            ScriptedExplainer::new("rules", "out of memory", NextStep::IncreaseMemory)
                .on_exit_code(137),
        ));
        assert_eq!(slot.explain(&oom()).await.unwrap().explainer, "rules");
        let capped = Explainers::with_timeouts(
            std::time::Duration::from_secs(10),
            std::time::Duration::from_millis(200),
        );
        capped.register(Arc::new(Sleeps));
        capped.register(Arc::new(Sleeps2));
        let started = tokio::time::Instant::now();
        assert!(capped.explain(&oom()).await.is_none());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    struct Sleeps2;

    #[async_trait::async_trait]
    impl super::Explainer for Sleeps2 {
        fn id(&self) -> &'static str {
            "sleeps-2"
        }
        async fn explain(&self, _facts: &FailureFacts) -> Option<super::Explanation> {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            None
        }
    }

    #[tokio::test]
    async fn the_first_explainer_that_recognises_a_failure_answers() {
        let slot = Explainers::new();
        assert!(slot.explain(&oom()).await.is_none(), "nobody to ask");
        slot.register(Arc::new(
            ScriptedExplainer::new(
                "rules",
                "the process ran out of memory",
                NextStep::IncreaseMemory,
            )
            .on_exit_code(137),
        ));
        slot.register(Arc::new(
            ScriptedExplainer::new("flow", "it stopped", NextStep::Retry).on_phase("start"),
        ));
        let found = slot.explain(&oom()).await.unwrap();
        assert_eq!(found.next, NextStep::IncreaseMemory);
        assert_eq!(found.explainer, "rules");
        // A failure the first does not recognise goes to the next.
        let other = FailureFacts {
            phase: "start".into(),
            exit_code: Some(1),
            ..FailureFacts::default()
        };
        assert_eq!(slot.explain(&other).await.unwrap().explainer, "flow");
        // And one nobody recognises has no explanation (control: the two above had one).
        let build = FailureFacts {
            phase: "build".into(),
            ..FailureFacts::default()
        };
        assert!(slot.explain(&build).await.is_none());
        assert_eq!(slot.ids(), ["rules", "flow"]);
        assert_eq!(
            serde_json::to_value(NextStep::FixVariable).unwrap(),
            "fix_variable"
        );
    }
}
