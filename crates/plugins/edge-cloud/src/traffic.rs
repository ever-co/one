//! One-way reservations for an already-owned private script. Each attempted
//! traffic change survives loss of its worker or an ambiguous provider reply.
mod reconcile;

use crate::{
    Controller,
    store::{changed, db},
};
use async_trait::async_trait;
use ever_one_edge_cloud_api::{
    Deployment, Operation, Phase, ProviderError as Error, Reading, UploadPlan,
};

/// Observations from the trusted gateway and independent external checks.
/// A client or App response cannot construct a proof on behalf of the host.
pub struct ProbeEvidence {
    /// Actual deployment and served version, independently identified.
    pub serving: Deployment,
    /// Gateway release that handled the authenticated and anonymous probes.
    pub gateway_version: String,
    /// Exact reviewed route tested on that gateway.
    pub route: String,
    /// Effective settings after reading the provider.
    pub settings: String,
    /// The built-in test identity reached the reviewed release.
    pub authenticated_status: u16,
    /// Anonymous access failed at the gateway.
    pub anonymous_denied: bool,
    /// A check from outside confirmed the public address cannot serve the App.
    pub public_denied: bool,
    /// An independent check confirmed the preview cannot serve the App.
    pub preview_denied: bool,
}

/// Only installed by the host. A 200 response, a requested version or a
/// header reflected by the App cannot prove what served a request.
#[async_trait]
pub trait PrivateProbe: Send + Sync {
    /// Test the staged version through an internal binding or test the live
    /// deployment without an override. Include both external denial probes.
    async fn observe(
        &self,
        plan: &UploadPlan,
        op: Operation,
        expected: &Deployment,
    ) -> Result<ProbeEvidence, Error>;
}

impl Controller {
    pub(crate) async fn confirm_live(&self, hash: &str, live: &Deployment) -> Result<(), Error> {
        let (program, _, fence) = self.lease.get().ok_or(Error::Unauthorized)?;
        let ok: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM p_edge_cloud.uploads
             WHERE hash=$1 AND holder=$2 AND fence=$3 AND program=$4
             AND traffic='healthy' AND version=$5 AND live=$6 AND settled_at IS NULL)",
        )
        .bind(hash)
        .bind(&self.holder)
        .bind(i64::try_from(*fence).map_err(|_| Error::Unauthorized)?)
        .bind(program)
        .bind(&live.version)
        .bind(&live.id)
        .fetch_one(&self.services.pool)
        .await
        .map_err(db)?;
        if !ok {
            return Err(Error::Conflict("verified live deployment required"));
        }
        Ok(())
    }

    async fn prove(
        &self,
        plan: &UploadPlan,
        op: Operation,
        expected: &Deployment,
    ) -> Result<(), Error> {
        let intent = plan.rollout.as_ref().ok_or(Error::Unauthorized)?;
        let agent = self
            .services
            .authority
            .private_probe()
            .ok_or(Error::Unsupported("private probe"))?;
        let proof = agent.observe(plan, op, expected).await?;
        if proof.serving != *expected
            || proof.gateway_version != plan.gateway_version
            || proof.route != intent.route
            || proof.settings != plan.settings
            || !(200..300).contains(&proof.authenticated_status)
            || !proof.anonymous_denied
            || !proof.public_denied
            || !proof.preview_denied
        {
            return Err(Error::Conflict("missing proof of the private version"));
        }
        Ok(())
    }

    pub(crate) async fn traffic(
        &self,
        p: &UploadPlan,
        hash: &str,
        program: &str,
        phase: &Phase,
        reading: Reading,
    ) -> Result<(), Error> {
        if p.rollout.is_none() {
            return Err(Error::Unauthorized);
        }
        let (prior, next) = match phase {
            Phase::Before(Operation::Stage) => (None, "staging"),
            Phase::After(Operation::Stage) => (Some("staging"), "stage_reply"),
            Phase::Probe(Operation::Stage, _) => (Some("stage_reply"), "tested"),
            Phase::Before(Operation::Activate) => (Some("tested"), "activating"),
            Phase::After(Operation::Activate) => (Some("activating"), "live_reply"),
            Phase::Probe(Operation::Activate, _) => (Some("live_reply"), "healthy"),
            Phase::Recheck(Operation::Stage, _) => (Some("recover_stage"), "tested"),
            Phase::Recheck(Operation::Activate, _) => (Some("recover_live"), "healthy"),
            Phase::Commit(_) => (Some("healthy"), "settled"),
            _ => return Err(Error::Conflict("unexpected traffic step")),
        };
        let observed = if let Phase::Probe(op, report) | Phase::Recheck(op, report) = phase {
            if report.id.is_empty() || report.id.len() > 255 || report.id == p.deployment {
                return Err(Error::Conflict("invalid deployment"));
            }
            self.prove(p, *op, report).await?;
            Some(report)
        } else {
            None
        };
        let mut tx = self.services.pool.begin().await.map_err(db)?;
        let row = sqlx::query(
            "UPDATE p_edge_cloud.uploads u SET traffic=$6,
                staged=CASE WHEN $6='tested' THEN $7 ELSE staged END,
                live=CASE WHEN $6='healthy' THEN $7 ELSE live END,
                settled_at=CASE WHEN $6='settled' THEN $9::bigint ELSE NULL END
             WHERE hash=$1 AND holder=$2 AND fence=$3 AND program=$4 AND state='verified'
               AND settled_at IS NULL AND (
                  traffic IS NOT DISTINCT FROM $5
                  OR ($5='recover_stage' AND traffic IN ('staging','stage_reply','tested')
                      AND (staged IS NULL OR staged=$7))
                  OR ($5='recover_live' AND traffic IN ('activating','live_reply','healthy')
                      AND (live IS NULL OR live=$7)))
               AND ($8::text IS NULL OR version=$8) AND ($6<>'healthy' OR staged<>$7)
               AND EXISTS(SELECT 1 FROM p_edge_cloud.plans p WHERE p.hash=u.hash AND p.state='approved')")
            .bind(hash)
            .bind(&self.holder)
            .bind(i64::try_from(reading.generation).map_err(|_| Error::Unauthorized)?)
            .bind(program)
            .bind(prior)
            .bind(next)
            .bind(observed.map(|d| &d.id))
            .bind(observed.map(|d| &d.version))
            .bind(reading.now)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        changed(row.rows_affected())?;
        if next == "settled" {
            let row = sqlx::query(
                "UPDATE p_edge_cloud.plans SET state='used' WHERE hash=$1 AND state='approved'",
            )
            .bind(hash)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            changed(row.rows_affected())?;
        }
        tx.commit().await.map_err(db)
    }
}
