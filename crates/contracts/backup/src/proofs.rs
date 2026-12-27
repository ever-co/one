//! The backups-first gate (decision 4, 22): [`BackupProofs::prove`] answers a [`Proof`] that a
//! subject has a counted backup recent enough, and a proven restore, or [`Proven::NeedsBackup`].
//! H14 (decision 31), H13 (moves), H29, H35 (before an upgrade) and H01's destroy call it; the
//! `backups` plugin answers. With no prover installed every subject needs a backup: the gate
//! fails closed.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{BoundSlot, OneError, WorkspaceId};
use serde::{Deserialize, Serialize};

/// What a proof is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofSubject {
    /// The subject's workspace (`None`: One's own `instance`).
    pub workspace: Option<WorkspaceId>,
    /// `database`, `volume`, `stack-process` or `instance`.
    pub kind: String,
    /// The subject's id (`res_…`, a volume, `instance`).
    pub id: String,
}

/// How strong a proof is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProofLevel {
    /// A counted backup and a test-restore that passed.
    Restore,
    /// A counted backup whose integrity was verified, where One cannot test-restore (`customer`
    /// key mode: decision 22 says so in the proof).
    Integrity,
    /// A healthy point-in-time archive with a recent base backup (H29).
    Physical,
}

/// What a change may rely on: callers write it into their audit row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proof {
    /// The backup the change relies on (`bk_…`), or the physical archive's name.
    pub backup_id: String,
    /// When that backup was taken (Unix seconds).
    pub taken_at: i64,
    /// When a restore of the subject was last proven (Unix seconds), when one was.
    pub restore_verified_at: Option<i64>,
    /// How strong it is.
    pub level: ProofLevel,
}

/// The gate's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "kebab-case")]
pub enum Proven {
    /// The subject is proven.
    Proof(Proof),
    /// It is not: the caller starts a `pre-change` backup and waits for `verified`.
    NeedsBackup {
        /// Why, in words that name the fix.
        reason: String,
    },
}

/// What answers the gate (the `backups` plugin).
#[async_trait]
pub trait Prover: Send + Sync {
    /// Whether `subject` has a counted backup no older than `max_age` and a proven restore.
    ///
    /// # Errors
    /// The store's.
    async fn prove(&self, subject: &ProofSubject, max_age: Duration) -> Result<Proven, OneError>;
}

/// The gate's slot (one provider: the `backups` plugin).
#[derive(Clone, Default)]
pub struct BackupProofs {
    inner: BoundSlot<dyn Prover>,
}

ever_one_core::single_provider_slot!(BackupProofs, inner, dyn Prover);

impl std::fmt::Debug for BackupProofs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupProofs").finish_non_exhaustive()
    }
}

impl BackupProofs {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the prover.
    ///
    /// # Errors
    /// `not-the-provider` through a copy bound to a plugin that does not provide the slot.
    pub fn install(&self, prover: Arc<dyn Prover>) -> Result<(), OneError> {
        self.inner.install(prover)
    }

    /// The gate (decision 22; `max_age` 24 h by default at the callers): a proof, or
    /// [`Proven::NeedsBackup`], also when no prover is installed.
    ///
    /// # Errors
    /// The prover's.
    pub async fn prove(
        &self,
        subject: &ProofSubject,
        max_age: Duration,
    ) -> Result<Proven, OneError> {
        let prover = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match prover {
            Some(p) => p.prove(subject, max_age).await,
            None => Ok(Proven::NeedsBackup {
                reason: "backups are not part of this installation".into(),
            }),
        }
    }
}

/// A healthy point-in-time archive (H29 decisions 23-27).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalProof {
    /// The archive's name.
    pub archive: String,
    /// When its newest base backup was taken (Unix seconds).
    pub base_backup_at: i64,
    /// Whether the archive is healthy now (WAL shipping without failures).
    pub healthy: bool,
}

/// What reports a subject's physical archive (H29).
#[async_trait]
pub trait PhysicalProver: Send + Sync {
    /// The subject's archive, when it has one.
    ///
    /// # Errors
    /// The store's.
    async fn physical(&self, subject: &ProofSubject) -> Result<Option<PhysicalProof>, OneError>;
}

/// The physical provers (H29 registers; several may).
#[derive(Clone, Default)]
pub struct PhysicalProofs {
    inner: Arc<RwLock<Vec<Arc<dyn PhysicalProver>>>>,
}

impl std::fmt::Debug for PhysicalProofs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhysicalProofs").finish_non_exhaustive()
    }
}

impl PhysicalProofs {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a prover.
    pub fn register(&self, prover: Arc<dyn PhysicalProver>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(prover);
    }

    /// The first archive a prover reports for `subject`.
    ///
    /// # Errors
    /// The first prover's error.
    pub async fn physical(
        &self,
        subject: &ProofSubject,
    ) -> Result<Option<PhysicalProof>, OneError> {
        let all: Vec<Arc<dyn PhysicalProver>> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for prover in all {
            if let Some(found) = prover.physical(subject).await? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }
}
