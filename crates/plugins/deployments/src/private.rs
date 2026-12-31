//! The operator's placement decision for a first private App on a workspace
//! target. A gateway rights decision is independent of this reservation.
//!
//! Only the deployment controller can present a live rollout claim. The
//! browser approves a digest and publisher, never a caller-provided route.

pub(crate) mod actions;
pub(crate) mod bundle;
pub(crate) mod order;
mod state;

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_app_gateway_api::GatewayApps;
use ever_one_app_release::private::{
    Approval, Authority, Deployment, Pending, PublisherProof, Target, digest,
};
use ever_one_core::{OneError, Principal};
use ever_one_db::PgPool;
use ever_one_programs::{LeaseScope, StepCx, StepLease};
use serde_json::json;

use crate::{DeploymentsPlugin, store::pg};

/// Ordinary rollouts, release commands and promotions share this boundary.
/// Never turn a private bundle into an unguarded image-only rollout.
pub(crate) fn ordinary(
    release: ever_one_resources_api::slots::ReleaseInfo,
) -> Result<ever_one_resources_api::slots::ReleaseInfo, OneError> {
    if release.private_app.is_some() {
        return Err(OneError::conflict(
            "private-app: use the reviewed App deployment controller",
        ));
    }
    Ok(release)
}

/// Check again when a queued rollout resolves its resource.
pub(crate) async fn ordinary_current(
    deps: &crate::Deps,
    r: &ever_one_resources_api::slots::ResourceSnapshot,
) -> Result<(), OneError> {
    if r.kind == "app"
        && let Some(id) = &r.current_release_id
    {
        let current = deps
            .catalog
            .release(r.workspace, id)
            .await?
            .filter(|v| v.resource_id == r.id)
            .ok_or_else(|| OneError::conflict("the current release is unavailable"))?;
        ordinary(current)?;
    }
    Ok(())
}

/// Durable identifiers from the pipeline and the generation it reviewed.
#[derive(Clone)]
pub struct Reservation {
    /// Deployment row owned by the pipeline.
    pub deployment: String,
    /// Parent program holding the resource-deploy slot.
    pub pipeline: String,
    /// Immutable release cut by the pipeline.
    pub release: String,
    /// Resource generation the operator saw.
    pub generation: i64,
}

impl Reservation {
    /// Show this digest to the operator together with the verified proposal.
    #[must_use]
    pub fn hash(&self, proposal: &Approval) -> String {
        digest(&json!([
            "one.private-placement.v1",
            self.deployment,
            self.pipeline,
            self.release,
            self.generation,
            proposal.hash()
        ]))
    }
}

/// A decision from an authenticated browser. The publisher fingerprint must
/// come from a trusted source independent of the attachment.
pub struct Decision<'a> {
    /// Browser principal, supplied by the controller.
    pub operator: &'a Principal,
    /// Approved publisher public-key digest.
    pub publisher: &'a str,
    /// Exact reviewed reservation digest.
    pub hash: &'a str,
}

fn denied() -> OneError {
    OneError::forbidden("a current private App deployment and confirmed placement are required")
}

#[async_trait]
trait Current: Send + Sync {
    async fn check(
        &self,
        actor: &Principal,
        row: &Reservation,
        app: &Approval,
    ) -> Result<(), OneError>;
}

/// Controller-side access, with the deployments plugin's own database role.
#[derive(Clone)]
pub struct PrivateApps {
    pool: PgPool,
    current: Arc<dyn Current>,
    signers: ever_one_deploy_api::pipeline::AppSigners,
    stages: ever_one_deploy_api::pipeline::stages::AppStages,
}

impl DeploymentsPlugin {
    /// Obtain the initialized controller. No public install route is registered.
    ///
    /// # Errors
    /// The deployments plugin has not been initialized.
    pub fn private_apps(&self) -> Result<PrivateApps, OneError> {
        let deps = self.deps.get().ok_or_else(denied)?;
        Ok(PrivateApps::from_deps(deps))
    }
}

impl PrivateApps {
    fn from_deps(deps: &crate::Deps) -> Self {
        Self {
            pool: deps.pool.clone(),
            current: Arc::new(deps.clone()),
            signers: deps.app_signers.clone(),
            stages: deps.app_stages.clone(),
        }
    }
    async fn authorize(
        &self,
        operator: &Principal,
        row: &Reservation,
        app: &Approval,
        proof: &PublisherProof,
    ) -> Result<(), OneError> {
        self.current.check(operator, row, app).await?;
        // Independent issuer policy is read after the other live checks.
        // Never reuse a local CLI selection or a previous rollout's answer.
        let key = self
            .signers
            .approved(app.subject.workspace, &app.publisher)
            .await?;
        proof.recheck(app, &key)
    }

    /// Bind one decision to an authentic, fully rendered proposal. Replaying
    /// the identical decision is safe. Revocation is permanent for this deploy.
    ///
    /// # Errors
    /// Missing operator permission, changed placement, publisher mismatch,
    /// a conflicting decision, or database failure.
    pub async fn confirm<T: Target>(
        &self,
        row: &Reservation,
        plan: &Deployment<T>,
        decision: Decision<'_>,
    ) -> Result<(), OneError> {
        let app = plan.proposal();
        let operator = decision.operator;
        let account = operator.account().ok_or_else(denied)?.to_string();
        let session = operator.session().ok_or_else(denied)?.to_string();
        let team = matches!(operator, Principal::WorkspaceSession { .. });
        if row.generation <= 0
            || decision.publisher != app.publisher
            || decision.hash != row.hash(app)
        {
            return Err(denied());
        }
        self.authorize(operator, row, app, plan.publisher_proof())
            .await?;
        let mut tx = self.pool.begin().await.map_err(pg)?;
        // Serialize against status changes on the deployment row. No I/O
        // through a provider or another plugin while this lock is held.
        let active = sqlx::query_scalar::<_, String>(
            "SELECT id FROM p_deployments.deployments
              WHERE id=$1 AND program_id=$2 AND release_id=$3 AND workspace_id=$4
                AND resource_id=$5 AND project_id=$6 AND env=$7 AND target=$8
                AND status='deploying' AND created_by=$9 FOR UPDATE",
        )
        .bind(&row.deployment)
        .bind(&row.pipeline)
        .bind(&row.release)
        .bind(app.subject.workspace.to_string())
        .bind(&app.subject.resource)
        .bind(&app.subject.project)
        .bind(&app.route.app.environment)
        .bind(&app.route.target)
        .bind(&account)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        if active.is_none() {
            return Err(denied());
        }
        let inserted = sqlx::query(
            "INSERT INTO p_deployments.private_app_claims
                (deployment_id, rollout_id, decision_hash, account_id, session_id, team_session)
             VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
        )
        .bind(&row.deployment)
        .bind(&app.program)
        .bind(decision.hash)
        .bind(&account)
        .bind(&session)
        .bind(team)
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected();
        if Self::operator(&mut tx, row, app).await? != *operator {
            return Err(denied());
        }
        if inserted == 1 {
            crate::audit(
                &mut tx,
                operator,
                app.subject.workspace,
                "deployment.private_confirmed",
                &row.deployment,
                json!({"decision":decision.hash,"release":row.release}),
            )
            .await?;
        }
        tx.commit().await.map_err(pg)
    }

    /// Withdraw this operator's decision before a later step can use it.
    ///
    /// # Errors
    /// Missing browser identity, no matching decision, or a storage error.
    pub async fn revoke(
        &self,
        operator: &Principal,
        workspace: ever_one_core::WorkspaceId,
        deployment: &str,
    ) -> Result<(), OneError> {
        let account = operator.account().ok_or_else(denied)?.to_string();
        let session = operator.session().ok_or_else(denied)?.to_string();
        let mut tx = self.pool.begin().await.map_err(pg)?;
        let changed = sqlx::query(
            "UPDATE p_deployments.private_app_claims c SET revoked_at=now()
               FROM p_deployments.deployments d
              WHERE d.id=$1 AND d.workspace_id=$2 AND c.deployment_id=d.id AND d.status='deploying'
                AND c.account_id=$3 AND c.session_id=$4 AND c.revoked_at IS NULL",
        )
        .bind(deployment)
        .bind(workspace.to_string())
        .bind(account)
        .bind(session)
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected();
        if changed != 1 {
            return Err(denied());
        }
        crate::audit(
            &mut tx,
            operator,
            workspace,
            "deployment.private_revoked",
            deployment,
            json!({}),
        )
        .await?;
        tx.commit().await.map_err(pg)
    }

    async fn operator(
        conn: &mut sqlx::PgConnection,
        row: &Reservation,
        app: &Approval,
    ) -> Result<Principal, OneError> {
        let found: Option<(String, String, bool)> = sqlx::query_as(
            "SELECT c.account_id, c.session_id, c.team_session
               FROM p_deployments.private_app_claims c
               JOIN p_deployments.deployments d ON d.id=c.deployment_id
               JOIN one_sessions s ON s.id=c.session_id AND s.account_id=c.account_id
              WHERE d.id=$1 AND d.program_id=$2 AND d.release_id=$3 AND d.workspace_id=$4
                AND d.resource_id=$5 AND d.project_id=$6 AND d.env=$7 AND d.target=$8
                AND d.status='deploying' AND d.created_by=c.account_id
                AND c.rollout_id=$9 AND c.decision_hash=$10 AND c.revoked_at IS NULL
                AND s.revoked_at IS NULL AND s.expires_at > now()
                AND s.active_workspace_id=d.workspace_id
                AND ((c.team_session AND s.scope_workspace_id=d.workspace_id)
                    OR (NOT c.team_session AND s.scope_workspace_id IS NULL))",
        )
        .bind(&row.deployment)
        .bind(&row.pipeline)
        .bind(&row.release)
        .bind(app.subject.workspace.to_string())
        .bind(&app.subject.resource)
        .bind(&app.subject.project)
        .bind(&app.route.app.environment)
        .bind(&app.route.target)
        .bind(&app.program)
        .bind(row.hash(app))
        .fetch_optional(conn)
        .await
        .map_err(pg)?;
        let (account, session, team) = found.ok_or_else(denied)?;
        let account = account.parse().map_err(|_| denied())?;
        let session = session.parse().map_err(|_| denied())?;
        Ok(if team {
            Principal::WorkspaceSession {
                account,
                session,
                workspace: app.subject.workspace,
            }
        } else {
            Principal::Account { account, session }
        })
    }

    /// Reopen the approval and stage journal for a single scheduled attempt.
    /// The caller re-authenticates the original bytes and re-renders the plan.
    /// No durable step holds an open database transaction or a target handle.
    ///
    /// # Errors
    /// Missing journal, invalid live lease or unapproved private deployment.
    pub async fn advance<T: ever_one_app_release::private::ObservedTarget>(
        &self,
        cx: &StepCx<'_>,
        row: &Reservation,
        package: &ever_one_app_release::Authenticated,
        plan: Deployment<T>,
        apps: &GatewayApps,
    ) -> Result<ever_one_app_release::stages::Advance, OneError> {
        let journal = self.stages.journal()?;
        let pending = self.review(cx, row.clone(), plan, apps).await?;
        Ok(pending
            .advance(package, &row.release, &row.deployment, journal.as_ref())
            .await)
    }

    /// Reconstruct the controller's authority for this attempt only, then
    /// open or resume the gateway's separate review.
    ///
    /// # Errors
    /// Missing claim, wrong release, stale authority or a refused review.
    pub async fn review<T: Target>(
        &self,
        cx: &StepCx<'_>,
        row: Reservation,
        plan: Deployment<T>,
        apps: &GatewayApps,
    ) -> Result<Pending<T>, OneError> {
        let guard = Guard {
            lease: cx.lease(),
            proof: plan.publisher_proof().clone(),
            controller: self.clone(),
            row,
        };
        plan.review(Arc::new(guard), apps).await
    }
}

struct Guard {
    lease: StepLease,
    proof: PublisherProof,
    controller: PrivateApps,
    row: Reservation,
}

impl Guard {
    async fn live(&self, app: &Approval) -> Result<(), OneError> {
        let child = LeaseScope {
            program: &app.program,
            subject: &app.subject.resource,
            workspace: app.subject.workspace,
            kind: "deployments.bundle",
            group: "resource-lifecycle",
            label: "apply",
        };
        let parent = LeaseScope {
            program: &self.row.pipeline,
            kind: "deployments.pipeline",
            group: "resource-deploy",
            label: "rollout",
            ..child
        };
        if !self.lease.current_child(child, parent).await? {
            return Err(denied());
        }
        Ok(())
    }

    async fn operator(&self, app: &Approval) -> Result<Principal, OneError> {
        let mut conn = self.controller.pool.acquire().await.map_err(pg)?;
        PrivateApps::operator(&mut conn, &self.row, app).await
    }
}

#[async_trait]
impl Authority for Guard {
    async fn check(&self, app: &Approval) -> Result<(), OneError> {
        self.live(app).await?;
        let operator = self.operator(app).await?;
        self.controller
            .authorize(&operator, &self.row, app, &self.proof)
            .await?;
        if self.operator(app).await? != operator {
            return Err(denied());
        }
        self.live(app).await
    }
}

#[cfg(test)]
mod tests;
