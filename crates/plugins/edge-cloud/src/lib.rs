//! Durable approval and preflight for private edge app uploads (spec 087).
//!
//! A controller belongs to one app and one attempt. Recreate it for each
//! restart, including retries of the same H02 program. PostgreSQL keeps the
//! approvals and receipts. Only the customer's ledger can grant a lease.

mod binding;
pub use binding::GatewayObserver;
mod budget;
mod ledger;
mod store;
mod traffic;
pub use traffic::{PrivateProbe, ProbeEvidence};

#[cfg(test)]
mod tests;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_core::{Authorizer, Principal, WorkspaceId};
use ever_one_db::PgPool;
use ever_one_edge_cloud_api::{
    EdgeControl, EdgeUse, Fence, Operation, Phase, ProviderError as Error, UploadPlan,
};
use ever_one_plugin_api::{Migration, MigrationSet};
use ulid::Ulid;

pub use ever_one_edge_cloud_api::{CustomerLedger, LedgerCall, Reading};

/// Schema owned by `edge-cloud`. Only a host that enables the controller applies it.
pub const MIGRATIONS: MigrationSet = MigrationSet {
    schema: "p_edge_cloud",
    migrations: &[
        Migration {
            version: 20_261_229_090_000,
            name: "uploads",
            sql: include_str!("../migrations/20261229090000_uploads.sql"),
        },
        Migration {
            version: 20_261_229_100_000,
            name: "private_rollouts",
            sql: include_str!("../migrations/20261229100000_private_rollouts.sql"),
        },
    ],
};

/// The only caller-selected fields. All evidence is looked up server-side.
#[derive(Clone, Debug)]
pub struct Subject {
    /// Workspace of the action or initiating job.
    pub workspace: WorkspaceId,
    /// Existing target installation.
    pub target: String,
    /// Existing app resource.
    pub resource: String,
    /// Environment being updated.
    pub environment: String,
    /// Release record to resolve in this workspace.
    pub release_id: String,
}

/// Signature-verified facts from re-reading both artifacts under the workspace's trust policy.
/// No public constructor accepts digest strings.
#[derive(Clone)]
pub struct VerifiedRelease {
    envelope: String,
    publisher: String,
    manifest: String,
    document: String,
    retained: String,
}

impl VerifiedRelease {
    /// Bind an incoming edge release to the previously retained package.
    /// The caller resolves the keys and source from the workspace. Check both
    /// releases against the workspace policy independently before calling this.
    ///
    /// # Errors
    /// Refuses an unrelated app, an incompatible form or a missing prior version.
    pub fn pair(
        release: &ever_one_app_release::Authenticated,
        retained: &ever_one_app_release::Authenticated,
    ) -> Result<Self, Error> {
        let next = release.details();
        let old = retained.details();
        if release.repository() != retained.repository()
            || next.config.name != old.config.name
            || next.digest == old.digest
            || [next, old]
                .iter()
                .any(|a| !matches!(a.config.form.name(), "static" | "worker"))
        {
            return Err(Error::Conflict("cannot establish the previous app release"));
        }
        Ok(Self {
            envelope: release.envelope_digest().to_owned(),
            publisher: release.publisher_digest().to_owned(),
            manifest: next.digest.clone(),
            document: release.document_digest().to_owned(),
            retained: old.digest.clone(),
        })
    }
}

/// Facts from the trusted release verifier, workspace policy and installation.
/// No deserializer. A caller cannot submit an approval or a target snapshot.
#[derive(Clone)]
pub struct Evidence {
    /// Derived from the exact signed attachment, S6 parts, live settings,
    /// retained package, accepted publisher DER and current report.
    pub plan: UploadPlan,
    /// Id of the release whose retained S6 digest is `plan.rollback`.
    pub previous_release: String,
    /// The release is still accepted by the workspace and signature-verified.
    pub verified: VerifiedRelease,
    /// All required rights, quotas, settings and plan checks passed.
    pub ready: bool,
    /// Private route and external denial probes have succeeded.
    pub private: bool,
    /// Checked report time, Unix seconds from the ledger.
    pub checked_at: i64,
}

/// Trusted integration with H68, H67, accounts and the program engine.
/// Each call must use current facts for this subject, never a cached CLI plan.
#[async_trait]
pub trait Authority: Send + Sync {
    /// Resolve a checked release and live provider evidence.
    async fn current(&self, subject: &Subject) -> Result<Evidence, Error>;

    /// Installed, independently authenticated private gateway and external probes.
    /// Hosts without them cannot even propose a traffic change.
    fn private_probe(&self) -> Option<&dyn PrivateProbe> {
        None
    }

    /// Confirm the active H02 program, original actor, subject and approved
    /// hash match the deployment step currently being executed.
    async fn running(
        &self,
        program: &str,
        actor: &Principal,
        subject: &Subject,
        hash: &str,
    ) -> Result<(), Error>;
}

/// Host dependencies. No default ledger, permissions or evidence source.
#[derive(Clone)]
pub struct Services {
    /// The plugin's own role and pool.
    pub pool: PgPool,
    /// Installation id of this control plane.
    pub owner: String,
    /// One's workspace authorizer.
    pub auth: Arc<dyn Authorizer>,
    /// Trusted sources of live evidence.
    pub authority: Arc<dyn Authority>,
    /// The scoped SQL service for this customer's ledger.
    pub ledger: Arc<dyn CustomerLedger>,
    /// Independent runtime evidence from the installation's connected account.
    pub invocations: Arc<dyn ever_one_edge_cloud_api::InvocationSource>,
}

/// An outcome read after a restart. No outcome grants permission to activate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The platform has never reserved this plan's version upload.
    NotSent,
    /// A reservation exists. Reconcile the provider before another attempt.
    Unknown,
    /// Read-back completed and the inactive version id was recorded.
    Uploaded(String),
    /// Traffic and isolation were verified and the customer ledger advanced.
    Active(ever_one_edge_cloud_api::Deployment),
}

/// One attempt. Feed this object to the contract's `EdgeSession::open`.
pub struct Controller {
    services: Services,
    subject: Subject,
    holder: String,
    lease: OnceLock<(String, String, u64)>,
    bound: OnceLock<(String, Principal)>,
}

impl Controller {
    /// Create a unique attempt, including when a job resumes on another node.
    #[must_use]
    pub fn new(services: Services, subject: Subject) -> Self {
        Self {
            services,
            subject,
            holder: format!("attempt_{}", Ulid::new()),
            lease: OnceLock::new(),
            bound: OnceLock::new(),
        }
    }

    async fn authorize(&self, actor: &Principal) -> Result<(), Error> {
        if actor.account().is_none() {
            return Err(Error::Unauthorized);
        }
        self.services
            .auth
            .authorize(actor, self.subject.workspace, "edge-cloud:deploy")
            .await
            .map_err(|_| Error::Unauthorized)
    }

    async fn evidence(&self, actor: &Principal) -> Result<Evidence, Error> {
        self.authorize(actor).await?;
        let e = self.services.authority.current(&self.subject).await?;
        let p = &e.plan;
        if let Some(r) = &p.rollout
            && (r.release_id != self.subject.release_id || r.previous_release != e.previous_release)
        {
            return Err(Error::Conflict("private deployment evidence unavailable"));
        }
        if p.rollout.is_some() {
            self.services
                .authority
                .private_probe()
                .ok_or(Error::Unauthorized)?
                .validate(&self.services.owner, p)?;
        }
        if e.verified.manifest != p.package
            || e.verified.envelope != p.release
            || e.verified.publisher != p.publisher
            || e.verified.document != p.document
            || e.verified.retained != p.rollback
            || i64::try_from(p.ledger).is_err()
            || !e.ready
            || !e.private
            || e.previous_release.is_empty()
            || self.subject.release_id.is_empty()
            || self.services.owner.is_empty()
            || p.workspace != self.subject.workspace
            || p.target != self.subject.target
            || p.resource != self.subject.resource
            || p.environment != self.subject.environment
            || p.resource.contains(':')
            || p.environment.contains(':')
        {
            return Err(Error::Conflict(
                "required release evidence missing or changed",
            ));
        }
        p.hash()?;
        Ok(e)
    }

    /// Build and record the plan from trusted evidence, using account time.
    /// No customer state changes.
    ///
    /// # Errors
    /// Refuses unowned resources, unverified inputs and stale reports.
    pub async fn propose(&self, actor: &Principal) -> Result<UploadPlan, Error> {
        let mut evidence = self.evidence(actor).await?;
        evidence.plan.created = 0;
        let reading = self
            .observe(&evidence, actor, EdgeUse::Read, &Phase::Open)
            .await?;
        evidence.plan.created = reading.now;
        self.save_plan(&evidence.plan, actor).await?;
        Ok(evidence.plan)
    }

    /// Record a person's approval of the exact hash already displayed.
    ///
    /// # Errors
    /// Requires a browser session, fresh evidence and an unchanged open plan.
    pub async fn approve(&self, actor: &Principal, plan: &UploadPlan) -> Result<(), Error> {
        if actor.session().is_none()
            || matches!(actor, Principal::WorkspaceSession { workspace, .. } if *workspace != self.subject.workspace)
        {
            return Err(Error::Unauthorized);
        }
        let e = self.refresh(actor, plan).await?;
        let reading = self.observe(&e, actor, EdgeUse::Read, &Phase::Open).await?;
        self.approve_plan(plan, actor, reading.now).await
    }

    async fn refresh(&self, actor: &Principal, plan: &UploadPlan) -> Result<Evidence, Error> {
        if plan.created <= 0 {
            return Err(Error::Conflict("invalid plan time"));
        }
        let mut e = self.evidence(actor).await?;
        e.plan.created = plan.created;
        if e.plan.hash()? != plan.hash()? {
            return Err(Error::Conflict("plan inputs changed"));
        }
        Ok(e)
    }

    /// Read the durable provider receipt, including after process loss.
    ///
    /// # Errors
    /// Requires deployment permission and a plan in this workspace and scope.
    pub async fn outcome(&self, actor: &Principal, hash: &str) -> Result<Outcome, Error> {
        self.authorize(actor).await?;
        self.load_outcome(hash).await
    }
}

#[async_trait]
impl EdgeControl for Controller {
    async fn resume(
        &mut self,
        actor: &Principal,
        plan: &UploadPlan,
        program: &str,
    ) -> Result<ever_one_edge_cloud_api::TrafficRecovery, Error> {
        let (generation, checkpoint) = self.reservation(actor, plan, program).await?;
        let hash = plan.hash()?;
        self.lease
            .set((program.to_owned(), hash.clone(), generation))
            .map_err(|_| Error::Conflict("attempt already opened"))?;
        self.bound
            .set((hash, actor.clone()))
            .map_err(|_| Error::Conflict("attempt already opened"))?;
        // The session must pass the normal write checks and renew exactly
        // this fence before a credential can be borrowed.
        Ok(checkpoint)
    }

    async fn check(
        &self,
        actor: &Principal,
        plan: &UploadPlan,
        usage: EdgeUse<'_>,
        phase: Phase,
    ) -> Result<Fence, Error> {
        let e = self.refresh(actor, plan).await?;
        let hash = plan.hash()?;
        if phase == Phase::Open && self.bound.get().is_some() {
            return Err(Error::Conflict("attempt already opened"));
        }
        if phase != Phase::Open
            && self
                .bound
                .get()
                .is_none_or(|(key, who)| key != &hash || who != actor)
        {
            return Err(Error::Unauthorized);
        }
        if let EdgeUse::Write(program) = usage {
            if program.is_empty() {
                return Err(Error::Unauthorized);
            }
            self.services
                .authority
                .running(program, actor, &self.subject, &hash)
                .await?;
        } else if !matches!(phase, Phase::Open | Phase::Before(Operation::Read)) {
            return Err(Error::Unauthorized);
        }
        self.ensure_approved(plan, &hash, &phase).await?;
        if let Phase::Commit(live) = &phase {
            self.confirm_live(&hash, live).await?;
        }
        let started = std::time::Instant::now();
        let reading = self.observe(&e, actor, usage, &phase).await?;
        if phase == Phase::Open {
            self.bound
                .set((hash.clone(), actor.clone()))
                .map_err(|_| Error::Conflict("attempt already opened"))?;
        }
        if let EdgeUse::Write(program) = usage {
            self.checkpoint(plan, &hash, program, &phase, reading)
                .await?;
            // A wait on a local database lock can consume the remote lease.
            // Stop even if a reservation did commit. Never send a late write.
            let remaining = reading.until.saturating_sub(reading.now);
            let elapsed = i64::try_from(started.elapsed().as_secs()).unwrap_or(i64::MAX);
            if remaining.saturating_sub(elapsed)
                < 2 * ever_one_edge_cloud_api::TIMEOUT.as_secs().cast_signed()
            {
                return Err(Error::Conflict("lease too short after checkpoint"));
            }
        }
        Ok(Fence {
            approved: hash,
            now: reading.now,
            generation: reading.generation,
            until: reading.until,
        })
    }

    async fn block(&self, plan: &UploadPlan, until: i64) -> Result<(), Error> {
        let hash = plan.hash()?;
        if self.bound.get().is_none_or(|(key, _)| key != &hash) {
            return Err(Error::Unauthorized);
        }
        self.block_account(plan, until).await
    }
}
