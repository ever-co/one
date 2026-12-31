//! The App document plugin owns the stage ledger. No target response
//! bodies, raw errors, URLs, credentials or application data are persisted.
use crate::store::pg;
use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_db::PgPool;
use ever_one_deploy_api::{
    pipeline::stages::{Attempt, Continue, Facts, Operation, Stage, StageError, StageJournal},
    workload::valid_digest,
};
use serde_json::json;

pub(super) struct Store(pub(super) PgPool);

fn conflict() -> OneError {
    OneError::conflict("unexpected App stage, release identity or attempt")
}

fn identified(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|s| {
        s.len() == 26
            && s.as_bytes()[0] <= b'7'
            && s.bytes()
                .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b.to_ascii_uppercase()))
    })
}

fn valid(facts: &Facts, op: &Operation<'_>) -> bool {
    facts.key == op.key && valid_digest(&facts.digest)
}

#[async_trait]
impl StageJournal for Store {
    async fn begin(&self, op: &Operation<'_>) -> Result<Attempt, OneError> {
        if !identified(op.resource, "res_")
            || !identified(op.environment, "env_")
            || !identified(op.release, "rel_")
            || !identified(op.deployment, "dpl_")
            || !valid_digest(op.key)
            || !valid_digest(op.identity)
        {
            return Err(conflict());
        }
        let previous = Stage::ALL
            .iter()
            .take_while(|s| **s != op.stage)
            .last()
            .map(|s| s.name());
        let (generation, observed) = sqlx::query_as::<_, (i64, Option<String>)>(
            "INSERT INTO p_app_document.stages AS h
               (workspace_id,resource_id,environment,release_id,deployment_id,
                identity_hash,stage,operation_key,attempt,state)
             SELECT $1,$2,$3,$4,$5,$6,$7,$8,1,'running'
              WHERE $9::text IS NULL OR EXISTS(
                 SELECT 1 FROM p_app_document.stages p
                  WHERE p.workspace_id=$1 AND p.resource_id=$2 AND p.environment=$3
                    AND p.release_id=$4 AND p.deployment_id=$5 AND p.identity_hash=$6
                    AND p.stage=$9 AND p.state='done')
             ON CONFLICT (release_id, environment, stage) DO UPDATE
                SET attempt=h.attempt+1, state='running', ended_at=NULL, started_at=now()
              WHERE h.workspace_id=$1 AND h.resource_id=$2 AND h.deployment_id=$5
                AND h.identity_hash=$6 AND h.operation_key=$8
                AND (h.detail->>'go_on') IS DISTINCT FROM 'never'
             RETURNING attempt,observed",
        )
        .bind(op.workspace.to_string())
        .bind(op.resource)
        .bind(op.environment)
        .bind(op.release)
        .bind(op.deployment)
        .bind(op.identity)
        .bind(op.stage.name())
        .bind(op.key)
        .bind(previous)
        .fetch_optional(&self.0)
        .await
        .map_err(pg)?
        .ok_or_else(conflict)?;
        Ok(Attempt {
            generation,
            observed,
        })
    }

    async fn finish(
        &self,
        op: &Operation<'_>,
        attempt: &Attempt,
        result: Result<&Facts, &StageError>,
    ) -> Result<(), OneError> {
        let (state, digest, detail) = match result {
            Ok(facts) if valid(facts, op) => ("done", Some(facts.digest.as_str()), json!({})),
            Err(error)
                if !error.code.is_empty()
                    && error.code.len() <= 64
                    && error
                        .code
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c == b'_' || c.is_ascii_digit())
                    && error.what_exists.as_ref().is_none_or(|f| valid(f, op)) =>
            {
                let state = match error.go_on {
                    Continue::Person | Continue::Settings => "waiting",
                    Continue::Retry | Continue::Never => "failed",
                };
                (
                    state,
                    None,
                    serde_json::to_value(error).map_err(OneError::internal)?,
                )
            }
            _ => return Err(conflict()),
        };
        // Preserve the last confirmed digest even if revalidation fails.
        let result=sqlx::query(
            "UPDATE p_app_document.stages SET state=$10,observed=COALESCE($11,observed),detail=$12,ended_at=now()
              WHERE workspace_id=$1 AND resource_id=$2 AND environment=$3 AND release_id=$4
                AND deployment_id=$5 AND identity_hash=$6 AND stage=$7 AND operation_key=$8
                AND attempt=$9 AND state='running'
                AND ($11::text IS NULL OR observed IS NULL OR observed=$11)"
        ).bind(op.workspace.to_string()).bind(op.resource).bind(op.environment)
         .bind(op.release).bind(op.deployment).bind(op.identity).bind(op.stage.name())
         .bind(op.key).bind(attempt.generation).bind(state).bind(digest).bind(detail)
         .execute(&self.0).await.map_err(pg)?;
        if result.rows_affected() != 1 {
            return Err(conflict());
        }
        Ok(())
    }
}
