//! The attached clusters' clients, for the plugins that run things there (spec 032 / H11 decision
//! 6): the `kubernetes` plugin keeps the clusters' sealed credentials and fills this slot with a
//! [`ClusterClients`]; a user (`builder-kubernetes`) asks it for the [`Client`] of a cluster by its
//! target id and never sees the credential.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{BoundSlot, SingleProvider};

use crate::Client;

/// The namespace builds run in on a cluster marked for builds (the published access binds Ever
/// One's workloads role there).
pub const BUILDS_NAMESPACE: &str = "ever-builds";

/// What the slot asks: a client for an attached cluster.
#[async_trait]
pub trait ClusterClients: Send + Sync {
    /// The client of the cluster attached as target `target`.
    ///
    /// # Errors
    /// No cluster attached as that target, one that is not active, or a credential that no
    /// longer opens, in words.
    async fn client(&self, target: &str) -> Result<Client, String>;
}

/// The slot (composed by the server, filled by the `kubernetes` plugin; the server binds each
/// plugin's copy, so only that plugin's fills it).
#[derive(Clone, Default)]
pub struct AttachedClusters(BoundSlot<dyn ClusterClients>);

impl SingleProvider for AttachedClusters {
    type Provider = dyn ClusterClients;

    fn slot(&self) -> &BoundSlot<dyn ClusterClients> {
        &self.0
    }

    fn with_slot(&self, slot: BoundSlot<dyn ClusterClients>) -> Self {
        Self(slot)
    }
}

impl std::fmt::Debug for AttachedClusters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachedClusters")
            .field("filled", &self.source().is_some())
            .finish()
    }
}

impl AttachedClusters {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Fills the slot (the last fill wins).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn set(&self, source: Arc<dyn ClusterClients>) -> Result<(), ever_one_core::OneError> {
        self.0.install(source)
    }

    fn source(&self) -> Option<Arc<dyn ClusterClients>> {
        self.0.get()
    }

    /// The client of the cluster attached as `target`.
    ///
    /// # Errors
    /// An empty slot (no `kubernetes` plugin in this build), or the source's refusal.
    pub async fn client(&self, target: &str) -> Result<Client, String> {
        let source = self
            .source()
            .ok_or("this installation attaches no Kubernetes clusters")?;
        source.client(target).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::{AttachedClusters, ClusterClients};
    use crate::Client;

    struct One;

    #[async_trait]
    impl ClusterClients for One {
        async fn client(&self, target: &str) -> Result<Client, String> {
            if target == "tgt_a" {
                Ok(Client::new(reqwest::Client::new(), "https://a.test", "t"))
            } else {
                Err(format!("no cluster is attached as target `{target}`"))
            }
        }
    }

    #[tokio::test]
    async fn an_empty_slot_says_so_and_a_filled_one_answers_by_target() {
        let slot = AttachedClusters::new();
        assert!(
            slot.client("tgt_a")
                .await
                .unwrap_err()
                .contains("no Kubernetes clusters")
        );
        slot.set(Arc::new(One)).unwrap();
        assert_eq!(slot.client("tgt_a").await.unwrap().api(), "https://a.test");
        assert!(slot.client("tgt_b").await.unwrap_err().contains("tgt_b"));
        assert!(format!("{slot:?}").contains("filled: true"));
    }
}
