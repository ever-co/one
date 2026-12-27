//! Counting a workspace's stored hosting lines for another plugin (spec 037 / H16 decision 25): an
//! alert's `log` rule is `count(q) op threshold` over a window, per group. The `logs` plugin fills
//! [`LogCounts`]; without it a `log` rule cannot be made and counts nothing.
//!
//! `q` is the search grammar of `GET /v1/logs/lines` (fields, words, phrases). A workspace that
//! keeps no hosting bodies (R79) is refused words and phrases, which would never match.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use time::OffsetDateTime;

/// The longest window a count reads: an hour.
pub const MAX_WINDOW_S: u32 = 3_600;

/// The most groups a count answers; the rest are left out.
pub const MAX_GROUPS: usize = 1_000;

/// The labels a count groups by, each a stored column.
pub const GROUP_LABELS: [&str; 8] = [
    "project",
    "environment",
    "resource",
    "node",
    "target",
    "process",
    "level",
    "source",
];

/// What to count: the workspace's lines in `[from, to)` that match `q` and the scope, per `by`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountAsk {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// A project id.
    pub project: Option<String>,
    /// An environment id.
    pub environment: Option<String>,
    /// A resource id.
    pub resource: Option<String>,
    /// A node (server) id.
    pub node: Option<String>,
    /// A target id.
    pub target: Option<String>,
    /// The search, in the grammar of `GET /v1/logs/lines`.
    pub q: String,
    /// From (inclusive).
    pub from: OffsetDateTime,
    /// To (exclusive).
    pub to: OffsetDateTime,
    /// The labels of [`GROUP_LABELS`] that make one count each.
    pub by: Vec<String>,
}

/// One group's labels (`by`'s, a line without one left out of the map) and its count.
pub type GroupCount = (BTreeMap<String, String>, u64);

/// What counts a workspace's lines.
#[async_trait]
pub trait LogCounter: Send + Sync {
    /// What is wrong with `q` as a count of `workspace`'s lines.
    ///
    /// # Errors
    /// `invalid` with the grammar's complaint, or for words and phrases where the workspace
    /// keeps no hosting bodies; storage failures.
    async fn check(&self, workspace: WorkspaceId, q: &str) -> Result<(), OneError>;

    /// The matching lines per group, at most [`MAX_GROUPS`]. Without `by`, one group of no
    /// labels, counted 0 when nothing matches.
    ///
    /// # Errors
    /// `invalid` for a bad `q` or `by`; storage failures.
    async fn count(&self, ask: &CountAsk) -> Result<Vec<GroupCount>, OneError>;
}

/// The slot the `logs` plugin fills (a single-provider slot: only the root's copy and the
/// provider's install it).
#[derive(Clone, Default)]
pub struct LogCounts {
    inner: ever_one_core::BoundSlot<dyn LogCounter>,
}

ever_one_core::single_provider_slot!(LogCounts, inner, dyn LogCounter);

impl std::fmt::Debug for LogCounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogCounts")
            .field("installed", &self.get().is_some())
            .finish()
    }
}

impl LogCounts {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the counter, replacing any.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the counter is unchanged.
    pub fn install(&self, counter: Arc<dyn LogCounter>) -> Result<(), OneError> {
        self.inner.install(counter)
    }

    /// The counter, when one is installed.
    #[must_use]
    pub fn get(&self) -> Option<Arc<dyn LogCounter>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn counter(&self) -> Result<Arc<dyn LogCounter>, OneError> {
        self.get().ok_or_else(|| {
            OneError::NotConfigured("no log counter is installed (the logs plugin)".into())
        })
    }

    /// [`LogCounter::check`] through the installed counter.
    ///
    /// # Errors
    /// `not-configured` without one; the counter's.
    pub async fn check(&self, workspace: WorkspaceId, q: &str) -> Result<(), OneError> {
        self.counter()?.check(workspace, q).await
    }

    /// [`LogCounter::count`] through the installed counter.
    ///
    /// # Errors
    /// `not-configured` without one; the counter's.
    pub async fn count(&self, ask: &CountAsk) -> Result<Vec<GroupCount>, OneError> {
        self.counter()?.count(ask).await
    }
}

/// What is wrong with `by` for a count: an unknown label, or one named twice.
///
/// # Errors
/// The message, for the caller.
pub fn check_by(by: &[String]) -> Result<(), String> {
    if let Some(label) = by.iter().find(|l| !GROUP_LABELS.contains(&l.as_str())) {
        return Err(format!(
            "a log count groups by {}, not `{label}`",
            GROUP_LABELS.join(", ")
        ));
    }
    let mut seen = by.to_vec();
    seen.sort();
    seen.dedup();
    if seen.len() != by.len() {
        return Err("a label is named twice in `by`".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{LogCounts, check_by};

    #[test]
    fn a_count_groups_by_known_labels_once() {
        assert!(check_by(&[]).is_ok());
        assert!(check_by(&["resource".into(), "level".into()]).is_ok());
        assert!(
            check_by(&["message".into()])
                .unwrap_err()
                .contains("message")
        );
        assert!(check_by(&["node".into(), "node".into()]).is_err());
    }

    #[tokio::test]
    async fn without_a_counter_nothing_is_counted() {
        let slot = LogCounts::new();
        let e = slot
            .check(ever_one_core::WorkspaceId::new(), "level:error")
            .await
            .unwrap_err();
        assert!(e.to_string().contains("logs plugin"), "{e}");
    }
}
