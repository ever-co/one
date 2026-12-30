use std::time::Duration;

use async_trait::async_trait;
use ever_one_account_api::{Credential, CredentialLender, LendError, LendPurpose};
use ever_one_core::Principal;

use super::{Deployment, EdgeCloudProvider, Package, ProviderError, UploadPlan, Uploaded};

/// Every provider call has this deadline. A write needs twice this left on its lease.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// Caller requesting a session. The controller checks a write against a running
/// H02 program id, independent of the person who started it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeUse<'a> {
    /// Inspect only.
    Read,
    /// Upload as this running program.
    Write(&'a str),
}

/// An individual call. Upload sessions and buckets are temporary. A version
/// reservation must be reconciled on any failure, including process loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    /// Metadata lookup.
    Read,
    /// Register a manifest or upload a requested set of file hashes.
    Assets,
    /// Upload the actual version. Never repeated on a lost response.
    Version,
    /// Deploy the candidate at zero percent.
    Stage,
    /// Promote the verified candidate to full traffic.
    Activate,
}

/// Checkpoints at which an H02 program communicates with the account ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Authorize before borrowing.
    Open,
    /// Charge the account and reserve a write before sending.
    Before(Operation),
    /// Re-read the lease even if the request failed.
    After(Operation),
    /// Persist the inactive version id on the reservation after read-back.
    Verified(String),
    /// Validate the provider's read-back against the trusted gateway.
    Probe(Operation, Deployment),
    /// Re-prove the observed deployment after an interrupted traffic change.
    Recheck(Operation, Deployment),
    /// Advance the customer ledger after the live probe.
    Commit(Deployment),
}

/// Last durable checkpoint for the same approved operation. A missing reply
/// permits observation only. The caller cannot supply a new candidate id.
#[derive(Clone, Debug)]
pub enum TrafficRecovery {
    /// Verified upload with no stage reservation yet.
    Uploaded(String),
    /// Stage reserved. The provider may or may not have applied the request.
    Staging(String),
    /// Exact stage tested. Probe it again before attempting activation.
    Tested(Deployment),
    /// Switch reserved. The previous stage identifies the candidate.
    Activating(Deployment),
    /// Live deployment previously observed. Require the exact same id.
    Healthy {
        /// Last approved stage.
        staged: Deployment,
        /// Previously observed live deployment.
        live: Deployment,
    },
}

/// Database time, current lease and approval returned by the ledger.
pub struct Fence {
    /// Hash from the stored approval. Must be recomputed against current facts.
    pub approved: String,
    /// Database time, Unix seconds.
    pub now: i64,
    /// Current lease generation, stable for the whole operation.
    pub generation: u64,
    /// Expiry of the lease held by this program, Unix seconds.
    pub until: i64,
}

/// Installed by the control plane. No permissive fallback. Implementations must
/// verify workspace permission, active program and ownership, signed release,
/// retained rollback bytes, settings drift, route isolation and report at each
/// checkpoint. A missing proof is a refusal.
///
/// At `Before`, charge the shared per-account budget (400 deployment calls per
/// five minutes). At `Before(Version)`, atomically reserve the plan hash. Reject
/// a repeat or an unfinished earlier reservation until reconciled. A cancelled
/// future leaves that reservation unresolved, never free to upload again.
#[async_trait]
pub trait EdgeControl: Send + Sync {
    /// Restore the original holder and fence on a fresh controller. Never
    /// claim a replacement lease or release an unresolved reservation.
    async fn resume(
        &mut self,
        _principal: &Principal,
        _plan: &UploadPlan,
        _program: &str,
    ) -> Result<TrafficRecovery, ProviderError> {
        Err(ProviderError::Unsupported("traffic recovery"))
    }

    /// Read live approval and lease, recording the checkpoint in this program.
    async fn check(
        &self,
        principal: &Principal,
        plan: &UploadPlan,
        usage: EdgeUse<'_>,
        phase: Phase,
    ) -> Result<Fence, ProviderError>;

    /// Block all lanes on this account until the given Unix time.
    async fn block(&self, plan: &UploadPlan, until: i64) -> Result<(), ProviderError>;
}

/// The capability handed to a provider for one operation.
pub struct Call<'a> {
    plan: &'a UploadPlan,
    principal: &'a Principal,
    control: &'a dyn EdgeControl,
    credential: Credential,
    generation: u64,
    hash: String,
    usage: EdgeUse<'a>,
}

impl Call<'_> {
    /// Immutable approved request.
    #[must_use]
    pub const fn plan(&self) -> &UploadPlan {
        self.plan
    }

    /// The authorized hash, also the version reservation key.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.hash
    }

    /// Credential for this operation. Never retain or log a field.
    #[must_use]
    pub const fn credential(&self) -> &Credential {
        &self.credential
    }

    /// # Errors
    /// Returns the ledger's refusal or a stale approval or lease.
    pub async fn check(&self, phase: Phase) -> Result<(), ProviderError> {
        if self.plan.rollout.is_none()
            && matches!(
                phase,
                Phase::Before(Operation::Stage | Operation::Activate)
                    | Phase::After(Operation::Stage | Operation::Activate)
                    | Phase::Probe(_, _)
                    | Phase::Recheck(_, _)
                    | Phase::Commit(_)
            )
        {
            return Err(ProviderError::Refused("upload-only approval"));
        }
        let write = self.usage != EdgeUse::Read;
        if !write && !matches!(phase, Phase::Before(Operation::Read)) {
            return Err(ProviderError::Refused("read-only session"));
        }
        let fence = self
            .control
            .check(self.principal, self.plan, self.usage, phase)
            .await?;
        validate(&fence, self.plan, &self.hash, write)?;
        if fence.generation != self.generation {
            return Err(ProviderError::Conflict("lease changed"));
        }
        Ok(())
    }

    /// # Errors
    /// Reports failure to persist the account-wide wait.
    pub async fn block(&self, until: i64) -> Result<(), ProviderError> {
        self.control.block(self.plan, until).await
    }
}

fn validate(
    fence: &Fence,
    plan: &UploadPlan,
    hash: &str,
    write: bool,
) -> Result<(), ProviderError> {
    if fence.approved != hash || !(0..86_400).contains(&fence.now.saturating_sub(plan.created)) {
        return Err(ProviderError::Conflict("approval changed or expired"));
    }
    if write
        && (fence.generation == 0
            || fence.until.saturating_sub(fence.now) < 2 * TIMEOUT.as_secs().cast_signed())
    {
        return Err(ProviderError::Conflict("lease too short"));
    }
    Ok(())
}

/// A single-use session. The caller must pass the `edge-cloud` plugin's own
/// bound lender and the principal that requested the operation.
pub struct EdgeSession<'a> {
    provider: &'a dyn EdgeCloudProvider,
    call: Call<'a>,
}

impl<'a> EdgeSession<'a> {
    /// Open with an active H02 program's control for uploads. A read-only
    /// session can preflight an approved plan without a write lease.
    ///
    /// # Errors
    /// Refuses missing accounts, provider or owner mismatches and stale approvals.
    pub async fn open(
        provider: &'a dyn EdgeCloudProvider,
        lender: &CredentialLender,
        principal: &'a Principal,
        control: &'a dyn EdgeControl,
        plan: &'a UploadPlan,
        usage: EdgeUse<'a>,
    ) -> Result<Self, ProviderError> {
        Self::borrow(
            provider,
            lender,
            principal,
            control,
            plan,
            usage,
            Phase::Open,
        )
        .await
    }

    async fn borrow(
        provider: &'a dyn EdgeCloudProvider,
        lender: &CredentialLender,
        principal: &'a Principal,
        control: &'a dyn EdgeControl,
        plan: &'a UploadPlan,
        usage: EdgeUse<'a>,
        phase: Phase,
    ) -> Result<Self, ProviderError> {
        let hash = plan.hash()?;
        if provider.id() != plan.provider {
            return Err(ProviderError::Conflict("provider mismatch"));
        }
        if matches!(usage, EdgeUse::Write("")) {
            return Err(ProviderError::Refused("missing program"));
        }
        let fence = control.check(principal, plan, usage, phase).await?;
        validate(&fence, plan, &hash, usage != EdgeUse::Read)?;
        let lent = lender
            .lend(
                principal,
                plan.workspace,
                &plan.connection,
                LendPurpose::EdgeCloud,
            )
            .await
            .map_err(|e| match e {
                LendError::Off | LendError::Internal => ProviderError::Unavailable,
                _ => ProviderError::Unauthorized,
            })?;
        if lent.provider != plan.provider || lent.external_id != plan.account {
            return Err(ProviderError::Conflict("connected account changed"));
        }
        Ok(Self {
            provider,
            call: Call {
                plan,
                principal,
                control,
                credential: lent.credential,
                generation: fence.generation,
                hash,
                usage,
            },
        })
    }

    /// # Errors
    /// Returns a validation, authorization or provider failure.
    pub async fn preflight(mut self, package: Package<'_>) -> Result<(), ProviderError> {
        self.call.usage = EdgeUse::Read;
        self.provider.preflight(&self.call, package).await
    }

    /// Upload, stage privately, test the exact version, activate and test again.
    /// No mutation is repeated on a missing or ambiguous receipt.
    ///
    /// # Errors
    /// Refuses upload-only approval, deployment drift or missing probe evidence.
    pub async fn deploy(self, package: Package<'_>) -> Result<Deployment, ProviderError> {
        if self.call.plan.rollout.is_none() {
            return Err(ProviderError::Refused("upload-only approval"));
        }
        let uploaded = self.upload(package).await?;
        self.stage(&uploaded.version).await
    }

    async fn stage(&self, version: &str) -> Result<Deployment, ProviderError> {
        let staged = self.provider.stage(&self.call, version).await?;
        self.probe(
            Operation::Stage,
            &staged,
            version,
            &self.call.plan.deployment,
        )
        .await?;
        self.activate(&staged).await
    }

    async fn activate(&self, staged: &Deployment) -> Result<Deployment, ProviderError> {
        let live = self.provider.activate(&self.call, staged).await?;
        self.probe(Operation::Activate, &live, &staged.version, &staged.id)
            .await?;
        self.call.check(Phase::Commit(live.clone())).await?;
        Ok(live)
    }

    async fn probe(
        &self,
        op: Operation,
        deployment: &Deployment,
        version: &str,
        previous: &str,
    ) -> Result<(), ProviderError> {
        self.validate_deployment(deployment, version, previous)?;
        self.call.check(Phase::Probe(op, deployment.clone())).await
    }

    fn validate_deployment(
        &self,
        deployment: &Deployment,
        version: &str,
        previous: &str,
    ) -> Result<(), ProviderError> {
        if version.is_empty()
            || version == self.call.plan.version
            || deployment.version != version
            || deployment.id.is_empty()
            || deployment.id.len() > 255
            || deployment.id == previous
            || deployment.id == self.call.plan.deployment
        {
            return Err(ProviderError::Conflict("unexpected deployment"));
        }
        Ok(())
    }

    /// Resolve a lost traffic reply on the original, still-live lease. The
    /// provider is never asked to repeat a previously reserved operation.
    ///
    /// # Errors
    /// Refuses expired or superseded operations and ambiguous observations.
    pub async fn recover_traffic(
        provider: &'a dyn EdgeCloudProvider,
        lender: &CredentialLender,
        principal: &'a Principal,
        control: &'a mut dyn EdgeControl,
        plan: &'a UploadPlan,
        program: &'a str,
    ) -> Result<Deployment, ProviderError> {
        if plan.rollout.is_none() || program.is_empty() || provider.id() != plan.provider {
            return Err(ProviderError::Refused("invalid recovery request"));
        }
        let checkpoint = control.resume(principal, plan, program).await?;
        let session = Self::borrow(
            provider,
            lender,
            principal,
            control,
            plan,
            EdgeUse::Write(program),
            Phase::Before(Operation::Read),
        )
        .await?;
        match checkpoint {
            TrafficRecovery::Uploaded(version) => session.stage(&version).await,
            TrafficRecovery::Staging(version) => session.resume_stage(&version, None).await,
            TrafficRecovery::Tested(stage) => {
                session.resume_stage(&stage.version, Some(&stage)).await
            }
            TrafficRecovery::Activating(stage) => session.resume_switch(&stage, None).await,
            TrafficRecovery::Healthy { staged, live } => {
                session.resume_switch(&staged, Some(&live)).await
            }
        }
    }

    async fn resume_stage(
        &self,
        version: &str,
        prior: Option<&Deployment>,
    ) -> Result<Deployment, ProviderError> {
        let staged = self
            .recheck(Operation::Stage, version, &self.call.plan.deployment, prior)
            .await?;
        self.activate(&staged).await
    }

    async fn resume_switch(
        &self,
        staged: &Deployment,
        prior: Option<&Deployment>,
    ) -> Result<Deployment, ProviderError> {
        self.validate_deployment(staged, &staged.version, &self.call.plan.deployment)?;
        let live = self
            .recheck(Operation::Activate, &staged.version, &staged.id, prior)
            .await?;
        self.call.check(Phase::Commit(live.clone())).await?;
        Ok(live)
    }

    async fn recheck(
        &self,
        op: Operation,
        version: &str,
        previous: &str,
        prior: Option<&Deployment>,
    ) -> Result<Deployment, ProviderError> {
        let found = self
            .provider
            .observe_traffic(&self.call, op, version)
            .await?;
        self.validate_deployment(&found, version, previous)?;
        if prior.is_some_and(|known| *known != found) {
            return Err(ProviderError::Conflict(
                "deployment changed during recovery",
            ));
        }
        self.call.check(Phase::Recheck(op, found.clone())).await?;
        Ok(found)
    }

    /// # Errors
    /// Returns a validation, authorization, lease or provider failure.
    pub async fn code_upload(self, package: Package<'_>) -> Result<Uploaded, ProviderError> {
        if self.call.plan.rollout.is_some() {
            return Err(ProviderError::Refused("rollout requires deploy"));
        }
        self.upload(package).await
    }

    async fn upload(&self, package: Package<'_>) -> Result<Uploaded, ProviderError> {
        if self.call.usage == EdgeUse::Read {
            return Err(ProviderError::Refused("read-only session"));
        }
        let uploaded = self.provider.code_upload(&self.call, package).await?;
        self.call
            .check(Phase::Verified(uploaded.version.clone()))
            .await?;
        Ok(uploaded)
    }
}
