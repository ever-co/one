//! Sending a node's scopes again when a route's names change (spec 027 / H06 decision 16).
//!
//! A route on a node answers its generated host and the verified domains bound to it; the node
//! holds them in the workload's scope of its edge, which the target sends with each apply. When a
//! binding comes or goes, or a bound domain's verification changes, `domains` asks the targets
//! that keep what they sent ([`ScopeRefresher`]) to send the affected resource's scopes again with
//! each route's hosts as they are now. Nothing is rolled out and no process restarts.

use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};

/// The resource whose routes' names changed (every instance of it, previews included).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renamed {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The environment's id (`env_…`).
    pub environment: String,
    /// The resource's id (`res_…`).
    pub resource: String,
}

/// What a target that keeps the scopes it sent provides behind [`EdgeRefresh`].
#[async_trait]
pub trait ScopeRefresher: Send + Sync {
    /// Sends again each scope of `renamed` this target sent, with its routes' hosts as they are
    /// now; how many were sent (a scope whose hosts did not change is not).
    ///
    /// # Errors
    /// The store's, or a node that did not take a scope (the others are still sent).
    async fn refresh(&self, renamed: &Renamed) -> Result<u32, OneError>;
}

/// The refreshers slot (filled by the targets that keep what they sent: `target-node`).
#[derive(Clone, Default)]
pub struct EdgeRefresh {
    inner: Arc<RwLock<Vec<Arc<dyn ScopeRefresher>>>>,
}

impl fmt::Debug for EdgeRefresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EdgeRefresh").finish_non_exhaustive()
    }
}

impl EdgeRefresh {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a refresher.
    pub fn register(&self, refresher: Arc<dyn ScopeRefresher>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(refresher);
    }

    /// Asks every refresher; the scopes sent. Without one there is nothing to send.
    ///
    /// # Errors
    /// The first refresher's error, after every refresher was asked.
    pub async fn refresh(&self, renamed: &Renamed) -> Result<u32, OneError> {
        let all: Vec<Arc<dyn ScopeRefresher>> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut sent = 0;
        let mut first = None;
        for refresher in all {
            match refresher.refresh(renamed).await {
                Ok(n) => sent += n,
                Err(e) => {
                    first.get_or_insert(e);
                }
            }
        }
        first.map_or(Ok(sent), Err)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use async_trait::async_trait;
    use ever_one_core::{OneError, WorkspaceId};

    use super::{EdgeRefresh, Renamed, ScopeRefresher};

    struct Counting(AtomicU32, bool);

    #[async_trait]
    impl ScopeRefresher for Counting {
        async fn refresh(&self, _renamed: &Renamed) -> Result<u32, OneError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            if self.1 {
                Err(OneError::Internal("a node did not take it".into()))
            } else {
                Ok(2)
            }
        }
    }

    #[tokio::test]
    async fn every_refresher_is_asked_and_the_first_error_wins() {
        let renamed = Renamed {
            workspace: WorkspaceId::new(),
            environment: "env_1".into(),
            resource: "res_1".into(),
        };
        let slot = EdgeRefresh::new();
        assert_eq!(slot.refresh(&renamed).await.unwrap(), 0, "nothing to send");
        let failing = Arc::new(Counting(AtomicU32::new(0), true));
        let fine = Arc::new(Counting(AtomicU32::new(0), false));
        slot.register(failing.clone());
        slot.register(fine.clone());
        assert!(slot.refresh(&renamed).await.is_err());
        assert_eq!(fine.0.load(Ordering::SeqCst), 1, "asked after the failure");
        assert_eq!(failing.0.load(Ordering::SeqCst), 1);
    }
}
