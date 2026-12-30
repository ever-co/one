//! Durable operations. Commit a reservation *before* returning from Before(Version).
//! The database's uniqueness constraints arbitrate concurrent workers, including
//! a second proposal with a fresh hash for the same script.

use ever_one_core::Principal;
use ever_one_edge_cloud_api::{Operation, Phase, ProviderError as Error, UploadPlan};
use ulid::Ulid;

use crate::{Controller, Outcome, Reading};

pub(crate) fn db(_: sqlx::Error) -> Error {
    Error::Unavailable
}

pub(crate) fn changed(n: u64) -> Result<(), Error> {
    if n == 1 {
        Ok(())
    } else {
        Err(Error::Conflict("approval or upload changed"))
    }
}

impl Controller {
    pub(crate) async fn save_plan(&self, p: &UploadPlan, actor: &Principal) -> Result<(), Error> {
        let body = serde_json::to_value(p).map_err(|_| Error::Refused("invalid plan"))?;
        let base = serde_json::json!({
            "release":self.subject.release_id,"ledger":p.ledger,"report":p.report,
            "package":p.package,"document":p.document,
        });
        sqlx::query("INSERT INTO p_edge_cloud.plans
          (id,workspace_id,target_id,resource_id,environment,action,hash,body,created_by,created_at,expires_at,base,state)
          VALUES ($1,$2,$3,$4,$5,'deploy',$6,$7,$8,to_timestamp($9::bigint),
             to_timestamp($9::bigint)+interval '24 hours',$10,'open') ON CONFLICT(hash) DO NOTHING")
            .bind(format!("pln_{}",Ulid::new())).bind(p.workspace.to_string()).bind(&p.target)
            .bind(&p.resource).bind(&p.environment).bind(p.hash()?).bind(body)
            .bind(actor.account().ok_or(Error::Unauthorized)?.to_string()).bind(p.created).bind(base)
            .execute(&self.services.pool).await.map_err(db)?;
        Ok(())
    }

    pub(crate) async fn approve_plan(
        &self,
        p: &UploadPlan,
        actor: &Principal,
        now: i64,
    ) -> Result<(), Error> {
        let approved = sqlx::query(
            "UPDATE p_edge_cloud.plans
          SET state='approved', approved_by=$1, approved_at=to_timestamp($2::bigint)
          WHERE hash=$3 AND workspace_id=$4 AND state='open'
            AND base->>'release'=$5
            AND created_at<=to_timestamp($2::bigint) AND expires_at>to_timestamp($2::bigint)",
        )
        .bind(actor.account().ok_or(Error::Unauthorized)?.to_string())
        .bind(now)
        .bind(p.hash()?)
        .bind(p.workspace.to_string())
        .bind(&self.subject.release_id)
        .execute(&self.services.pool)
        .await
        .map_err(db)?;
        changed(approved.rows_affected())
    }

    pub(crate) async fn ensure_approved(
        &self,
        plan: &UploadPlan,
        hash: &str,
        phase: &Phase,
    ) -> Result<(), Error> {
        let open = matches!(phase, Phase::Open);
        let ok: bool = sqlx::query_scalar(
            "SELECT EXISTS (
          SELECT 1 FROM p_edge_cloud.plans AS p WHERE p.hash=$1 AND p.workspace_id=$2
          AND p.base->>'release'=$7 AND p.state='approved' AND (NOT $3 OR NOT EXISTS (
            SELECT 1 FROM p_edge_cloud.uploads
            WHERE provider=$4 AND account_id=$5 AND script=$6
              AND settled_at IS NULL)))",
        )
        .bind(hash)
        .bind(self.subject.workspace.to_string())
        .bind(open)
        .bind(&plan.provider)
        .bind(&plan.account)
        .bind(&plan.script)
        .bind(&self.subject.release_id)
        .fetch_one(&self.services.pool)
        .await
        .map_err(db)?;
        if !ok {
            return Err(Error::Conflict("approval missing, consumed or in doubt"));
        }
        Ok(())
    }

    pub(crate) async fn checkpoint(
        &self,
        p: &UploadPlan,
        hash: &str,
        program: &str,
        phase: &Phase,
        reading: Reading,
    ) -> Result<(), Error> {
        let fence =
            i64::try_from(reading.generation).map_err(|_| Error::Conflict("invalid generation"))?;
        match phase {
            Phase::Before(Operation::Version) => {
                let row = sqlx::query(
                    "INSERT INTO p_edge_cloud.uploads
                  (hash, provider, account_id, script, holder, fence, program, reserved_at, state)
                  SELECT hash,$2,$3,$4,$5,$6,$7,$8,'reserved' FROM p_edge_cloud.plans
                  WHERE hash=$1 AND state='approved' ON CONFLICT DO NOTHING",
                )
                .bind(hash)
                .bind(&p.provider)
                .bind(&p.account)
                .bind(&p.script)
                .bind(&self.holder)
                .bind(fence)
                .bind(program)
                .bind(reading.now)
                .execute(&self.services.pool)
                .await
                .map_err(db)?;
                changed(row.rows_affected())
            }
            Phase::After(Operation::Version) => {
                // A reply (even success) is not evidence that the version can
                // be used. Only the provider's separate read-back settles it.
                let row = sqlx::query(
                    "UPDATE p_edge_cloud.uploads SET state='unknown'
                  WHERE hash=$1 AND holder=$2 AND fence=$3 AND program=$4 AND state='reserved'",
                )
                .bind(hash)
                .bind(&self.holder)
                .bind(fence)
                .bind(program)
                .execute(&self.services.pool)
                .await
                .map_err(db)?;
                changed(row.rows_affected())
            }
            Phase::Verified(version) => {
                if version.is_empty() || version.len() > 255 || *version == p.version {
                    return Err(Error::Conflict("invalid uploaded version"));
                }
                let mut tx = self.services.pool.begin().await.map_err(db)?;
                let row = sqlx::query(
                    "UPDATE p_edge_cloud.uploads
                   SET state='verified',version=$5,checked_at=$6
                   WHERE hash=$1 AND holder=$2 AND fence=$3 AND program=$4 AND state='unknown'",
                )
                .bind(hash)
                .bind(&self.holder)
                .bind(fence)
                .bind(program)
                .bind(version)
                .bind(reading.now)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
                changed(row.rows_affected())?;
                if p.rollout.is_some() {
                    return tx.commit().await.map_err(db);
                }
                let row = sqlx::query(
                    "UPDATE p_edge_cloud.plans SET state='used'
                   WHERE hash=$1 AND state='approved'",
                )
                .bind(hash)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
                changed(row.rows_affected())?;
                tx.commit().await.map_err(db)
            }
            Phase::Before(Operation::Stage | Operation::Activate)
            | Phase::After(Operation::Stage | Operation::Activate)
            | Phase::Probe(_, _)
            | Phase::Recheck(_, _)
            | Phase::Commit(_) => self.traffic(p, hash, program, phase, reading).await,
            _ => Ok(()),
        }
    }

    pub(crate) async fn load_outcome(&self, hash: &str) -> Result<Outcome, Error> {
        let scope = &self.subject;
        let (state, version, live): (Option<String>,Option<String>,Option<String>) = sqlx::query_as(
            "SELECT CASE WHEN u.traffic IS NOT NULL THEN u.traffic
                       WHEN u.state='verified' AND p.state='approved' THEN 'unfinished'
                       ELSE u.state END,u.version,u.live FROM p_edge_cloud.plans p
             LEFT JOIN p_edge_cloud.uploads u ON p.hash=u.hash
             WHERE p.hash=$1 AND p.workspace_id=$2 AND p.target_id=$3 AND p.resource_id=$4 AND p.environment=$5
               AND p.base->>'release'=$6")
            .bind(hash).bind(scope.workspace.to_string()).bind(&scope.target)
            .bind(&scope.resource).bind(&scope.environment).bind(&scope.release_id)
            .fetch_optional(&self.services.pool).await.map_err(db)?.ok_or(Error::NotFound)?;
        Ok(match (state.as_deref(), version, live) {
            (None, None, None) => Outcome::NotSent,
            (Some("verified"), Some(id), None) => Outcome::Uploaded(id),
            (Some("settled"), Some(version), Some(id)) => {
                Outcome::Active(ever_one_edge_cloud_api::Deployment { id, version })
            }
            _ => Outcome::Unknown,
        })
    }
}
