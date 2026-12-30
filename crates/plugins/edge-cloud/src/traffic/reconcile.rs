//! Resume only the original signed operation and its exact reservation.
//! Settlement read-back never opens a write session or renews the lease.
use crate::{Controller, Outcome, store::db};
use ever_one_core::Principal;
use ever_one_edge_cloud_api::{
    Deployment, EdgeUse, Operation, Phase, ProviderError as Error, Reading, TrafficRecovery,
    UploadPlan,
};

type Stored = (
    String,
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

impl Controller {
    /// Recover the local receipt after a verified traffic switch and a lost
    /// reply to the customer's final ledger write. Use a fresh controller for
    /// the original job. The original signed inputs must still be available.
    ///
    /// # Errors
    /// Refuses unconfirmed switches, superseded generations, a different
    /// program or principal, expired approvals and stale external evidence.
    pub async fn reconcile_settlement(
        mut self,
        actor: &Principal,
        plan: &UploadPlan,
        program: &str,
    ) -> Result<Outcome, Error> {
        let (generation, TrafficRecovery::Healthy { live: expected, .. }) =
            self.reservation(actor, plan, program).await?
        else {
            return Err(Error::Conflict("verified switch reservation required"));
        };
        let hash = plan.hash()?;
        self.confirm_successor(actor, plan, program, &hash, generation)
            .await?;
        self.prove(actor, program, plan, Operation::Activate, &expected)
            .await?;
        let observation = self
            .confirm_successor(actor, plan, program, &hash, generation)
            .await?;
        self.traffic(
            plan,
            &hash,
            program,
            &Phase::Commit(expected.clone()),
            observation,
        )
        .await?;
        Ok(Outcome::Active(expected))
    }

    pub(crate) async fn reservation(
        &mut self,
        actor: &Principal,
        plan: &UploadPlan,
        program: &str,
    ) -> Result<(u64, TrafficRecovery), Error> {
        if self.bound.get().is_some()
            || self.lease.get().is_some()
            || program.is_empty()
            || plan.rollout.is_none()
        {
            return Err(Error::Unauthorized);
        }
        let hash = plan.hash()?;
        self.refresh(actor, plan).await?;
        self.services
            .authority
            .running(program, actor, &self.subject, &hash)
            .await?;
        let (holder, generation, version, traffic, stage, live): Stored = sqlx::query_as(
            "SELECT u.holder,u.fence,u.version,u.traffic,u.staged,u.live
             FROM p_edge_cloud.plans p JOIN p_edge_cloud.uploads u ON p.hash=u.hash
             WHERE p.hash=$1 AND p.workspace_id=$2 AND p.target_id=$3 AND p.resource_id=$4
             AND p.environment=$5 AND p.base->>'release'=$6 AND p.state='approved'
             AND u.program=$7 AND u.provider=$8 AND u.account_id=$9 AND u.script=$10
             AND u.state='verified' AND u.settled_at IS NULL",
        )
        .bind(&hash)
        .bind(self.subject.workspace.to_string())
        .bind(&self.subject.target)
        .bind(&self.subject.resource)
        .bind(&self.subject.environment)
        .bind(&self.subject.release_id)
        .bind(program)
        .bind(&plan.provider)
        .bind(&plan.account)
        .bind(&plan.script)
        .fetch_optional(&self.services.pool)
        .await
        .map_err(db)?
        .ok_or(Error::Conflict("verified switch reservation required"))?;
        let generation = u64::try_from(generation).map_err(|_| Error::Unauthorized)?;
        if generation == 0 || version.is_empty() || version == plan.version || holder.is_empty() {
            return Err(Error::Conflict("invalid reservation"));
        }
        let checkpoint = match (traffic.as_deref(), stage, live) {
            (None, None, None) => TrafficRecovery::Uploaded(version),
            (Some("staging" | "stage_reply"), None, None) => TrafficRecovery::Staging(version),
            (Some("tested"), Some(id), None) => TrafficRecovery::Tested(Deployment { id, version }),
            (Some("activating" | "live_reply"), Some(id), None) => {
                TrafficRecovery::Activating(Deployment { id, version })
            }
            (Some("healthy"), Some(id), Some(live)) if id != live => TrafficRecovery::Healthy {
                staged: Deployment {
                    id,
                    version: version.clone(),
                },
                live: Deployment { id: live, version },
            },
            _ => return Err(Error::Conflict("inconsistent reservation")),
        };
        self.holder = holder;
        Ok((generation, checkpoint))
    }

    async fn confirm_successor(
        &self,
        actor: &Principal,
        plan: &UploadPlan,
        program: &str,
        hash: &str,
        generation: u64,
    ) -> Result<Reading, Error> {
        let mut current = self.refresh(actor, plan).await?;
        self.services
            .authority
            .running(program, actor, &self.subject, hash)
            .await?;
        self.ensure_approved(plan, hash, &Phase::Before(Operation::Read))
            .await?;
        current.plan.ledger = plan
            .ledger
            .checked_add(1)
            .filter(|n| *n <= 9_007_199_254_740_991)
            .ok_or(Error::Conflict("invalid successor revision"))?;
        current
            .previous_release
            .clone_from(&self.subject.release_id);
        let reading = self
            .read_ledger(
                &current,
                actor,
                EdgeUse::Read,
                &Phase::Open,
                Some(generation),
            )
            .await?;
        if reading.generation != generation || reading.until != 0 {
            return Err(Error::Conflict("expected original settlement evidence"));
        }
        Ok(reading)
    }
}
