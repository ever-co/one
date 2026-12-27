//! What can be backed up (decision 1, 9): each source kind registers into [`BackupSources`] and
//! lists the methods a subject of its kind can be backed up with. `databases` (H14) registers
//! `database` with one method per engine; H13's `volumes` the `volume` source; H35's `instance`
//! plugin the `instance` subject. A method is described here, not run: the `backups` plugin runs
//! it as a system run of the source's own image (decision 12).

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_secrets_api::SecretValue;
use serde::{Deserialize, Serialize};

/// One way to back a subject up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMethod {
    /// Its name (`pg_dump`, `stream_out`, …).
    pub name: String,
    /// Whether it streams (no scratch) or writes files first.
    pub streams: bool,
    /// The scratch bytes it needs, checked before a run (decision 12).
    pub needs_scratch_bytes: u64,
    /// The source's own description of the run (its image, its operations), opaque here.
    pub detail: serde_json::Value,
}

/// What a dump run of one subject needs, answered by the kind's owner when the run starts. The
/// password is resolved just in time: never stored, never serialized, `Debug`-redacted.
#[derive(Debug, Clone)]
pub struct DumpSource {
    /// The target the subject runs on.
    pub target: String,
    /// The subject's project (`prj_…`).
    pub project: String,
    /// Its environment (`env_…`).
    pub environment: String,
    /// The resource (`res_…`).
    pub resource: String,
    /// The process whose image and network the dump's system run uses.
    pub process: String,
    /// The engine (`postgres`).
    pub engine: String,
    /// Its version.
    pub version: String,
    /// Where the database answers inside the environment.
    pub host: String,
    /// Its port.
    pub port: u16,
    /// The login the dump connects as.
    pub user: String,
    /// The logical databases, each dumped on its own.
    pub databases: Vec<String>,
    /// The login's password, resolved now.
    pub password: SecretValue,
}

/// A source kind.
#[async_trait]
pub trait BackupSource: Send + Sync {
    /// The subject kind it serves (`database`, `volume`, `instance`).
    fn kind(&self) -> &'static str;

    /// The methods `subject` of `workspace` can be backed up with, the preferred first.
    ///
    /// # Errors
    /// `NotFound` for a subject it does not have; the store's.
    async fn methods(
        &self,
        workspace: Option<WorkspaceId>,
        subject: &str,
    ) -> Result<Vec<SourceMethod>, OneError>;

    /// What a dump of `subject` needs now, its password resolved just in time.
    ///
    /// # Errors
    /// `NotFound` for a subject it does not have; `Invalid` for one that cannot be dumped (not
    /// placed, not running where a run can reach it); a password not written yet; the store's.
    async fn plan(
        &self,
        workspace: Option<WorkspaceId>,
        subject: &str,
    ) -> Result<DumpSource, OneError> {
        let _ = (workspace, subject);
        Err(OneError::invalid(format!(
            "a `{}` is not dumped by a system run",
            self.kind()
        )))
    }
}

/// The sources, by kind.
#[derive(Clone, Default)]
pub struct BackupSources {
    inner: Arc<RwLock<BTreeMap<&'static str, Arc<dyn BackupSource>>>>,
}

impl std::fmt::Debug for BackupSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupSources")
            .field("kinds", &self.kinds())
            .finish()
    }
}

impl BackupSources {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a source (replacing one of the same kind).
    pub fn register(&self, source: Arc<dyn BackupSource>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(source.kind(), source);
    }

    /// The source of `kind`.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<Arc<dyn BackupSource>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(kind)
            .cloned()
    }

    /// The registered kinds, sorted.
    #[must_use]
    pub fn kinds(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }
}
