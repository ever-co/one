//! The in-memory builder (spec 031 / H10 tests; H11 brings the real ones): a build of a commit
//! answers `Running` for [`BUILD_POLLS`] looks, then the digest of an image named after the
//! resource and the commit. Commits whose first characters say so end otherwise:
//!
//! | commit starts with | the build |
//! |---|---|
//! | `skip` | finds no watched change: `Skipped` |
//! | `fail` | fails |
//! | anything else | builds |
//!
//! A start with a key seen before answers the same build (one build per key, however often the
//! pipeline's step runs), and every start, cancel and look is counted for the tests.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_deploy_api::pipeline::{BuildInput, BuildOrder, BuildState, Builder};
use ever_one_deploy_api::workload::sha256;

/// How many looks a build answers `Running` to before it ends.
pub const BUILD_POLLS: u32 = 2;

#[derive(Debug, Clone)]
struct Build {
    order: BuildOrder,
    looks: u32,
    canceled: bool,
}

/// What the fake builder was asked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildCounts {
    /// Builds started (distinct keys).
    pub started: u64,
    /// Starts answered from a key seen before.
    pub replayed: u64,
    /// Cancels.
    pub canceled: u64,
}

#[derive(Default)]
struct Inner {
    by_key: BTreeMap<String, String>,
    builds: BTreeMap<String, Build>,
    counts: BTreeMap<String, BuildCounts>,
}

/// The fake builder. Clones share one state.
#[derive(Clone, Default)]
pub struct FakeBuilder {
    inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for FakeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeBuilder").finish_non_exhaustive()
    }
}

/// The builder this process registers (when `deploy-fake` is enabled).
#[must_use]
pub fn shared_builder() -> FakeBuilder {
    static SHARED: OnceLock<FakeBuilder> = OnceLock::new();
    SHARED.get_or_init(FakeBuilder::new).clone()
}

/// The digest the fake builds for `resource` at `commit`. An image repository is lower case, and a
/// resource id's ULID is upper case: the repository is the id in lower case.
#[must_use]
pub fn digest_of(resource: &str, commit: &str) -> String {
    let hash = sha256(&format!("{resource}@{commit}"));
    let hex = hash.trim_start_matches("sha256:");
    format!(
        "registry.ever.test/{}@sha256:{hex}",
        resource.to_ascii_lowercase()
    )
}

impl FakeBuilder {
    /// A builder with no builds.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What was asked for `resource`.
    #[must_use]
    pub fn counts(&self, resource: &str) -> BuildCounts {
        self.lock()
            .counts
            .get(resource)
            .copied()
            .unwrap_or_default()
    }
}

#[async_trait]
impl Builder for FakeBuilder {
    async fn start(&self, order: BuildOrder) -> Result<String, OneError> {
        let mut inner = self.lock();
        let resource = order.resource.clone();
        if let Some(id) = inner.by_key.get(&order.key).cloned() {
            inner.counts.entry(resource).or_default().replayed += 1;
            return Ok(id);
        }
        let id = format!("bld_{}", ulid::Ulid::new().to_string().to_lowercase());
        inner.by_key.insert(order.key.clone(), id.clone());
        inner.builds.insert(
            id.clone(),
            Build {
                order,
                looks: 0,
                canceled: false,
            },
        );
        inner.counts.entry(resource).or_default().started += 1;
        Ok(id)
    }

    async fn state(&self, id: &str) -> Result<BuildState, OneError> {
        let mut inner = self.lock();
        let build = inner
            .builds
            .get_mut(id)
            .ok_or_else(|| OneError::not_found("build"))?;
        if build.canceled {
            return Ok(BuildState::Failed("canceled".into()));
        }
        build.looks += 1;
        if build.looks <= BUILD_POLLS {
            return Ok(BuildState::Running);
        }
        let commit = match &build.order.input {
            BuildInput::Commit(sha) => sha.clone(),
            BuildInput::Upload { id, generation } => format!("{id}:{generation}"),
        };
        Ok(if commit.starts_with("skip") {
            BuildState::Skipped
        } else if commit.starts_with("fail") {
            BuildState::Failed(format!("the fake build of {commit} failed"))
        } else {
            BuildState::Built {
                images: BTreeMap::from([(
                    String::new(),
                    digest_of(&build.order.resource, &commit),
                )]),
                reused: false,
            }
        })
    }

    async fn cancel(&self, id: &str) -> Result<(), OneError> {
        let mut inner = self.lock();
        let resource = match inner.builds.get_mut(id) {
            Some(b) => {
                b.canceled = true;
                b.order.resource.clone()
            }
            None => return Ok(()),
        };
        inner.counts.entry(resource).or_default().canceled += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::pipeline::{BuildInput, BuildOrder, BuildState, Builder};

    use super::{BUILD_POLLS, FakeBuilder, digest_of};

    fn order(commit: &str, key: &str) -> BuildOrder {
        BuildOrder {
            workspace: WorkspaceId::new(),
            resource: "res_1".into(),
            input: BuildInput::Commit(commit.into()),
            deployment: "dpl_1".into(),
            force: false,
            no_cache: false,
            key: key.into(),
        }
    }

    #[test]
    fn an_image_names_its_repository_in_lower_case() {
        let image = digest_of("res_01M7A8H2JWJE0R84C09H7WV1R6", "abc");
        let (repository, digest) = image.split_once("@sha256:").unwrap();
        assert_eq!(
            repository,
            "registry.ever.test/res_01m7a8h2jwje0r84c09h7wv1r6"
        );
        assert_eq!(digest.len(), 64);
    }

    #[tokio::test]
    async fn a_key_builds_once_and_the_commit_decides_the_end() {
        let b = FakeBuilder::new();
        let id = b.start(order("abc", "k1")).await.unwrap();
        assert_eq!(b.start(order("abc", "k1")).await.unwrap(), id);
        assert_eq!(
            (b.counts("res_1").started, b.counts("res_1").replayed),
            (1, 1)
        );
        for _ in 0..BUILD_POLLS {
            assert_eq!(b.state(&id).await.unwrap(), BuildState::Running);
        }
        match b.state(&id).await.unwrap() {
            BuildState::Built { images, .. } => {
                assert_eq!(images[""], digest_of("res_1", "abc"));
            }
            other => panic!("{other:?}"),
        }
        let skip = b.start(order("skip-1", "k2")).await.unwrap();
        let fail = b.start(order("fail-1", "k3")).await.unwrap();
        for _ in 0..BUILD_POLLS {
            b.state(&skip).await.unwrap();
            b.state(&fail).await.unwrap();
        }
        assert_eq!(b.state(&skip).await.unwrap(), BuildState::Skipped);
        assert!(matches!(
            b.state(&fail).await.unwrap(),
            BuildState::Failed(_)
        ));
        b.cancel(&skip).await.unwrap();
        assert_eq!(b.counts("res_1").canceled, 1);
    }
}
