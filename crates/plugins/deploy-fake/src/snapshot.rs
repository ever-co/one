//! A fake pre-deploy snapshot provider (spec 031, until H15 fills the
//! [`Snapshots`](ever_one_deploy_api::pipeline::Snapshots) slot): it counts what it takes per
//! resource, answers the same snapshots for a key it has seen, and refuses for a resource a test
//! marks failing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_deploy_api::pipeline::{RestoreRequest, SnapshotRequest, SnapshotTaken, Snapshotter};

#[derive(Default)]
struct State {
    by_key: BTreeMap<String, Vec<SnapshotTaken>>,
    taken: BTreeMap<String, u64>,
    failing: BTreeSet<String>,
    next: u64,
    /// Restores by key: the safety snapshots each took.
    restored: BTreeMap<String, Vec<SnapshotTaken>>,
    /// Snapshot ids restored, per resource, in order.
    restores: BTreeMap<String, Vec<String>>,
}

/// The fake.
#[derive(Clone, Default)]
pub struct FakeSnapshots {
    state: Arc<Mutex<State>>,
}

impl FakeSnapshots {
    /// A fresh fake.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many snapshot requests it carried out for `resource` (a replayed key counts once).
    #[must_use]
    pub fn taken(&self, resource: &str) -> u64 {
        self.lock().taken.get(resource).copied().unwrap_or(0)
    }

    /// The snapshot ids restored for `resource`, in order.
    #[must_use]
    pub fn restored(&self, resource: &str) -> Vec<String> {
        self.lock()
            .restores
            .get(resource)
            .cloned()
            .unwrap_or_default()
    }

    /// Makes every request for `resource` fail (or pass again).
    pub fn set_failing(&self, resource: &str, failing: bool) {
        let mut state = self.lock();
        if failing {
            state.failing.insert(resource.to_owned());
        } else {
            state.failing.remove(resource);
        }
    }
}

#[async_trait]
impl Snapshotter for FakeSnapshots {
    async fn take(&self, request: SnapshotRequest) -> Result<Vec<SnapshotTaken>, OneError> {
        let mut state = self.lock();
        if let Some(taken) = state.by_key.get(&request.key) {
            return Ok(taken.clone());
        }
        if state.failing.contains(&request.resource) {
            return Err(OneError::invalid(format!(
                "the fake snapshot provider cannot snapshot `{}`",
                request.resource
            )));
        }
        let mut taken = Vec::new();
        for (wanted, of) in [
            (request.volumes, format!("volumes:{}", request.resource)),
            (request.database, format!("database:{}", request.resource)),
        ] {
            if wanted {
                state.next += 1;
                taken.push(SnapshotTaken {
                    id: format!("snp_fake{:06}", state.next),
                    of,
                });
            }
        }
        *state.taken.entry(request.resource.clone()).or_default() += 1;
        state.by_key.insert(request.key, taken.clone());
        Ok(taken)
    }

    async fn restore(&self, request: RestoreRequest) -> Result<Vec<SnapshotTaken>, OneError> {
        let mut state = self.lock();
        if let Some(safety) = state.restored.get(&request.key) {
            return Ok(safety.clone());
        }
        let known = |id: &String| state.by_key.values().flatten().any(|t| &t.id == id);
        if let Some(unknown) = request.snapshots.iter().find(|id| !known(id)) {
            return Err(OneError::invalid(format!("no snapshot `{unknown}`")));
        }
        let mut safety = Vec::new();
        for id in &request.snapshots {
            state.next += 1;
            safety.push(SnapshotTaken {
                id: format!("snp_fake{:06}", state.next),
                of: format!("safety:{id}"),
            });
        }
        state
            .restores
            .entry(request.resource.clone())
            .or_default()
            .extend(request.snapshots.iter().cloned());
        state.restored.insert(request.key, safety.clone());
        Ok(safety)
    }
}

/// The process's one fake, so tests reach what the plugin installed.
#[must_use]
pub fn shared() -> FakeSnapshots {
    static SHARED: OnceLock<FakeSnapshots> = OnceLock::new();
    SHARED.get_or_init(FakeSnapshots::new).clone()
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::pipeline::{SnapshotRequest, Snapshotter};

    use super::FakeSnapshots;

    fn request(key: &str) -> SnapshotRequest {
        SnapshotRequest {
            workspace: WorkspaceId::new(),
            resource: "res_1".into(),
            deployment: "dpl_1".into(),
            volumes: true,
            database: false,
            key: key.into(),
        }
    }

    #[tokio::test]
    async fn a_key_is_taken_once_and_a_failing_resource_is_refused() {
        let fake = FakeSnapshots::new();
        let first = fake.take(request("k1")).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(fake.take(request("k1")).await.unwrap(), first);
        assert_eq!(fake.taken("res_1"), 1);
        fake.set_failing("res_1", true);
        assert!(fake.take(request("k2")).await.is_err());
        assert_eq!(
            fake.take(request("k1")).await.unwrap(),
            first,
            "a replay still answers"
        );
        assert_eq!(fake.taken("res_1"), 1);
    }
}
