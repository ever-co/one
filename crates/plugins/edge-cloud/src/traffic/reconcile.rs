//! A positive read-back for one crash boundary. No new upload, traffic change,
//! customer write, lease renewal or new authority is allowed on this path.
use crate::{Controller, Outcome, store::db};
use ever_one_core::Principal;
use ever_one_edge_cloud_api::{
    Deployment, EdgeUse, Operation, Phase, ProviderError as Error, Reading, UploadPlan,
};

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
        if self.bound.get().is_some()
            || self.lease.get().is_some()
            || program.is_empty()
            || plan.rollout.is_none()
        {
            return Err(Error::Unauthorized);
        }
        let hash = plan.hash()?;
        self.refresh(actor, plan).await?;
        let (holder, generation, id, version): (String, i64, String, String) = sqlx::query_as(
            "SELECT u.holder,u.fence,u.live,u.version
             FROM p_edge_cloud.plans p JOIN p_edge_cloud.uploads u ON p.hash=u.hash
             WHERE p.hash=$1 AND p.workspace_id=$2 AND p.target_id=$3 AND p.resource_id=$4
             AND p.environment=$5 AND p.base->>'release'=$6 AND p.state='approved'
             AND u.program=$7 AND u.provider=$8 AND u.account_id=$9 AND u.script=$10
             AND u.state='verified' AND u.traffic='healthy' AND u.settled_at IS NULL",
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
        // The controller is consumed and has no lease. Only the original job
        // may confirm this particular holder and fence.
        self.holder = holder;
        let expected = Deployment { id, version };
        self.confirm_successor(actor, plan, program, &hash, generation)
            .await?;
        self.prove(plan, Operation::Activate, &expected).await?;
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
