//! Typed journal for H68 App release stages. The deployments controller
//! reconciles target observations. Only the App document plugin stores them.
use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde::Serialize;
use std::sync::Arc;

/// The nine stages of an App release, independent of the target adapter.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Build and retain the signed artifact.
    Built,
    /// Check the package and target capabilities.
    Checked,
    /// Determine resources, costs, rights and exposure.
    Planned,
    /// Confirm the exact plan and rights.
    Approved,
    /// Recheck authority and create or recover needs in the ledger.
    Created,
    /// Confirm the applied migration prefix and migrate under a lease.
    Migrated,
    /// Stage the new version without traffic.
    Uploaded,
    /// Prove health, authorized access and the required anonymous denial.
    Verified,
    /// Switch traffic and confirm the exact release is serving.
    Live,
}

impl Stage {
    /// Stable spelling used in stage keys and the release history.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Built => "built",
            Self::Checked => "checked",
            Self::Planned => "planned",
            Self::Approved => "approved",
            Self::Created => "created",
            Self::Migrated => "migrated",
            Self::Uploaded => "uploaded",
            Self::Verified => "verified",
            Self::Live => "live",
        }
    }

    /// The order is shared by all hosts. A no-op needs evidence too.
    pub const ALL: [Self; 9] = [
        Self::Built,
        Self::Checked,
        Self::Planned,
        Self::Approved,
        Self::Created,
        Self::Migrated,
        Self::Uploaded,
        Self::Verified,
        Self::Live,
    ];
}

/// Target-observed evidence, without customer data or provider credentials.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Facts {
    /// The key observed at the target, independent of this request.
    pub key: String,
    /// Hash of the stable evidence, excluding poll times and attempt IDs.
    pub digest: String,
}

/// What is needed before another attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Continue {
    /// Check again after backoff. Never assume a write failed.
    Retry,
    /// An owner must supply missing settings.
    Settings,
    /// A human decision is required.
    Person,
    /// This release cannot proceed unchanged.
    Never,
}

/// A failure or an explicit waiting state. Omit sensitive provider messages.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StageError {
    /// Stable diagnostic code.
    pub code: &'static str,
    /// Known remaining effect, if the host can identify it.
    pub what_exists: Option<Facts>,
    /// What should happen next.
    pub go_on: Continue,
}

/// One operation of one signed release. No document, customer values or URLs.
#[derive(Clone, Copy, Debug)]
pub struct Operation<'a> {
    /// Owning workspace.
    pub workspace: WorkspaceId,
    /// App resource ID.
    pub resource: &'a str,
    /// Stable environment ID.
    pub environment: &'a str,
    /// Immutable release ID.
    pub release: &'a str,
    /// Deployment resuming the operation.
    pub deployment: &'a str,
    /// Hash of the publisher, package, envelope, document and placement pins.
    pub identity: &'a str,
    /// Current step.
    pub stage: Stage,
    /// Idempotency key derived from the identity and stage.
    pub key: &'a str,
}

/// Attempt fencing is for recording observations only. The H02 lease is
/// mandatory at the target, including after any journal access.
#[derive(Debug)]
pub struct Attempt {
    /// Only this generation may settle the current attempt.
    pub generation: i64,
    /// Prior independently confirmed digest. Recovery must observe it again.
    pub observed: Option<String>,
}

/// Storage owned by the App document plugin.
#[async_trait]
pub trait StageJournal: Send + Sync {
    /// Start a new attempt, fencing stale completions.
    ///
    /// # Errors
    /// Different deployment, out of order, incompatible identity or storage failure.
    async fn begin(&self, op: &Operation<'_>) -> Result<Attempt, OneError>;

    /// Record the independently observed digest or a safe diagnostic.
    ///
    /// # Errors
    /// Stale attempt, invalid evidence or storage failure.
    async fn finish(
        &self,
        op: &Operation<'_>,
        attempt: &Attempt,
        result: Result<&Facts, &StageError>,
    ) -> Result<(), OneError>;
}

/// Slot bound to one provider. Only the deployment pipeline can write.
#[derive(Clone, Default, Debug)]
pub struct AppStages {
    inner: ever_one_core::BoundSlot<dyn StageJournal>,
}
ever_one_core::single_provider_slot!(AppStages, inner, dyn StageJournal);
impl AppStages {
    /// Register the store, only when App documents are enabled.
    ///
    /// # Errors
    /// The caller does not provide this slot.
    pub fn install(&self, provider: Arc<dyn StageJournal>) -> Result<(), OneError> {
        self.inner.install(provider)
    }

    /// Get the controller's journal before doing any work.
    ///
    /// # Errors
    /// A different plugin asked, or the feature is disabled.
    pub fn journal(&self) -> Result<Arc<dyn StageJournal>, OneError> {
        self.inner
            .binding()
            .speaks_for("AppStages", "deployments")?;
        self.inner
            .get()
            .ok_or_else(|| OneError::forbidden("App stage journal unavailable"))
    }
}
