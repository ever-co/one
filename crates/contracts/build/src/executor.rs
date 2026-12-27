//! The seam builders implement (decision 6): a [`BuildExecutor`] starts a [`BuildJob`] on a
//! builder, reports its events after a cursor, cancels it, and prunes its cache. Providers:
//! `builder-node` (the node agent's `build.*` commands), `builder-kubernetes` (a pod per build),
//! `builder-fake`. They register into the [`BuildExecutors`] slot by kind.
//!
//! Events are read by cursor rather than pushed: the build program (H02) survives restarts, and
//! a cursor it keeps in its state resumes exactly where it stopped.

use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::{BuildJob, BuilderInfo, EventPage};

/// A started build, as its executor knows it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BuildHandle {
    /// The executor kind (`node`, `kubernetes`, `fake`).
    pub executor: String,
    /// The executor's id for the build.
    pub id: String,
    /// The builder it runs on (a target id), when the executor has several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder: Option<String>,
}

/// Where the scheduler placed a build (decision 4): the builder and the slot on it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    /// The builder target (a node or pool target id; none for executors with one builder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder: Option<String>,
    /// The slot claimed on it.
    #[serde(default)]
    pub slot: u32,
    /// The build runs on the target node itself, capped (decision 2's fallback).
    #[serde(default)]
    pub target_fallback: bool,
}

/// What a cache prune covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum PruneScope {
    /// One workspace's cache.
    Workspace {
        /// The workspace.
        workspace: WorkspaceId,
    },
    /// The cache of one resource's builds.
    Resource {
        /// The workspace.
        workspace: WorkspaceId,
        /// The resource.
        resource: String,
    },
    /// Everything older than the builder's own policy (the weekly `builds.cache_gc`).
    Policy,
}

/// What a prune freed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReport {
    /// Bytes freed.
    pub freed_bytes: u64,
}

/// Why an executor said no.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExecutorError {
    /// The build (or the builder) is unknown.
    #[error("not found: {0}")]
    NotFound(String),
    /// The job is not one a builder may run.
    #[error("invalid: {0}")]
    Invalid(String),
    /// The builder has no free slot now; asking again later may work.
    #[error("the builder is busy: {0}")]
    Busy(String),
    /// The builder cannot be reached now; asking again later may work.
    #[error("the builder is unavailable: {0}")]
    Unavailable(String),
    /// The executor cannot do this.
    #[error("not supported by this builder: {0}")]
    Unsupported(String),
    /// The executor failed at its own work.
    #[error("the builder failed: {0}")]
    Failed(String),
}

impl From<crate::JobError> for ExecutorError {
    fn from(e: crate::JobError) -> Self {
        Self::Invalid(e.0)
    }
}

impl From<ExecutorError> for OneError {
    fn from(e: ExecutorError) -> Self {
        match e {
            ExecutorError::NotFound(what) => Self::NotFound(what),
            ExecutorError::Invalid(why) => Self::Invalid(why),
            ExecutorError::Busy(why) => Self::TooMany(why),
            ExecutorError::Unsupported(what) => {
                Self::NotConfigured(format!("not supported by this builder: {what}"))
            }
            e @ (ExecutorError::Unavailable(_) | ExecutorError::Failed(_)) => Self::Upstream {
                service: "builder".into(),
                message: e.to_string(),
            },
        }
    }
}

/// A kind of builder.
#[async_trait]
pub trait BuildExecutor: Send + Sync {
    /// The kind (`node`, `kubernetes`, `fake`).
    fn kind(&self) -> &str;

    /// Starts `job` where `on` says, once per `key`: the same key answers the same handle and
    /// starts nothing new (the build program may ask again after a restart).
    ///
    /// # Errors
    /// `Invalid` for a job that fails [`BuildJob::validate`]; `Busy`, `Unavailable`.
    async fn start(
        &self,
        job: BuildJob,
        on: &Assignment,
        key: &str,
    ) -> Result<BuildHandle, ExecutorError>;

    /// The events of `build` after the cursor `after` (0 for all).
    ///
    /// # Errors
    /// `NotFound` for an unknown handle; `Unavailable`.
    async fn events(&self, build: &BuildHandle, after: u64) -> Result<EventPage, ExecutorError>;

    /// Stops `build` and nothing else (decision 21): its session ends, its client container
    /// stops, its slot frees. Cancelling an ended build changes nothing.
    ///
    /// # Errors
    /// `NotFound` for an unknown handle; `Unavailable`.
    async fn cancel(&self, build: &BuildHandle) -> Result<(), ExecutorError>;

    /// Frees cache. Not supported by default.
    ///
    /// # Errors
    /// `Unsupported` by default; `Unavailable`.
    async fn prune_cache(&self, scope: &PruneScope) -> Result<PruneReport, ExecutorError> {
        let _ = scope;
        Err(ExecutorError::Unsupported("cache pruning".into()))
    }

    /// The builders this executor offers `workspace` now (decision 2's tiers): the scheduler
    /// chooses among every executor's builders. None by default.
    ///
    /// # Errors
    /// `Unavailable` when the executor cannot tell now.
    async fn builders(&self, workspace: WorkspaceId) -> Result<Vec<BuilderInfo>, ExecutorError> {
        let _ = workspace;
        Ok(Vec::new())
    }
}

/// The executors this build composes (a slot every builder registers into).
#[derive(Clone, Default)]
pub struct BuildExecutors {
    inner: Arc<RwLock<Vec<Arc<dyn BuildExecutor>>>>,
}

impl fmt::Debug for BuildExecutors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuildExecutors")
            .field("kinds", &self.kinds())
            .finish()
    }
}

impl BuildExecutors {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an executor (replacing one of the same kind).
    pub fn register(&self, executor: Arc<dyn BuildExecutor>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|e| e.kind() != executor.kind());
        list.push(executor);
    }

    /// The executor of `kind`.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<Arc<dyn BuildExecutor>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|e| e.kind() == kind)
            .cloned()
    }

    /// Every executor kind, sorted.
    #[must_use]
    pub fn kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|e| e.kind().to_owned())
            .collect();
        kinds.sort();
        kinds
    }

    /// Every executor's builders for `workspace`, and the executors that could not tell now (by
    /// kind, with why): their builders wait for the next look, so one unreachable executor never
    /// stops the rest.
    pub async fn builders(
        &self,
        workspace: WorkspaceId,
    ) -> (Vec<BuilderInfo>, Vec<(String, ExecutorError)>) {
        let executors: Vec<Arc<dyn BuildExecutor>> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut out = Vec::new();
        let mut failed = Vec::new();
        for executor in executors {
            match executor.builders(workspace).await {
                Ok(builders) => out.extend(builders),
                Err(e) => failed.push((executor.kind().to_owned(), e)),
            }
        }
        (out, failed)
    }
}
