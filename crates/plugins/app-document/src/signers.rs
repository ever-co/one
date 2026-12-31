//! H68 workspace signer decisions. Resolve the public key from independently
//! approved workspace state, never from an attachment, checkout or CLI profile.
mod actions;

use crate::store::pg;
pub(super) use actions::register;
use async_trait::async_trait;
use ever_one_app_release::publisher_digest;
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_crypto::ecdsa::public_pem_from_jwk;
use ever_one_db::{OutboxWriter, PgPool};
use ever_one_deploy_api::pipeline::AppSigner;
use serde_json::{Value, json};
use time::OffsetDateTime;

pub(super) struct Registry(pub(super) PgPool);

fn denied() -> OneError {
    OneError::forbidden("a current workspace App signer is required")
}

#[async_trait]
impl AppSigner for Registry {
    async fn approved(
        &self,
        workspace: WorkspaceId,
        fingerprint: &str,
    ) -> Result<String, OneError> {
        let jwk = sqlx::query_scalar::<_, Value>(
            "SELECT public_jwk FROM p_app_document.signers
             WHERE workspace_id=$1 AND fingerprint=$2 AND withdrawn_at IS NULL
               AND from_at<=statement_timestamp() AND until_at>statement_timestamp()",
        )
        .bind(workspace.to_string())
        .bind(fingerprint)
        .fetch_optional(&self.0)
        .await
        .map_err(pg)?
        .ok_or_else(denied)?;
        let pem = public_pem_from_jwk(&jwk).ok_or_else(denied)?;
        if publisher_digest(&pem).map_err(|_| denied())? != fingerprint {
            return Err(denied());
        }
        Ok(pem)
    }
}

struct Signer<'a> {
    name: &'a str,
    jwk: Value,
    from: OffsetDateTime,
    until: OffsetDateTime,
}

async fn list(pool: &PgPool, workspace: WorkspaceId, after: &str) -> Result<Value, OneError> {
    // Only the internal provider may retrieve the key material.
    let mut records = sqlx::query_scalar::<_, Value>(
        "SELECT jsonb_build_object('name',name,'kid',kid,'fingerprint',fingerprint,
            'valid_from',from_at,'valid_until',until_at,'added_at',added_at,'withdrawn_at',withdrawn_at,
            'state',CASE WHEN withdrawn_at IS NOT NULL THEN 'withdrawn'
                         WHEN until_at<=statement_timestamp() THEN 'expired'
                         WHEN from_at>statement_timestamp() THEN 'scheduled' ELSE 'active' END)
         FROM p_app_document.signers WHERE workspace_id=$1 AND fingerprint>$2
         ORDER BY fingerprint LIMIT 101",
    )
    .bind(workspace.to_string())
    .bind(after)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let more = records.len() > 100;
    records.truncate(100);
    let next = if more {
        records.last().and_then(|v| v.get("fingerprint"))
    } else {
        None
    };
    Ok(json!({"signers":records,"next":next}))
}

async fn change(
    pool: &PgPool,
    workspace: WorkspaceId,
    actor: String,
    digest: &str,
    add: Option<&Signer<'_>>,
) -> Result<Value, OneError> {
    let ws = workspace.to_string();
    let mut tx = pool.begin().await.map_err(pg)?;
    let (kind, changed) = if let Some(row) = add {
        let inserted = sqlx::query(
            "INSERT INTO p_app_document.signers
                 (workspace_id,fingerprint,name,public_jwk,from_at,until_at,added_by,kid)
             SELECT $1,$2,$3,$4,$5,$6,$7,$8 WHERE $6::timestamptz>statement_timestamp()
             ON CONFLICT DO NOTHING",
        )
        .bind(&ws)
        .bind(digest)
        .bind(row.name)
        .bind(&row.jwk)
        .bind(row.from)
        .bind(row.until)
        .bind(&actor)
        .bind(row.jwk["kid"].as_str().ok_or_else(denied)?)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        let added = inserted.rows_affected() == 1;
        if !added {
            // An exact live registration is idempotent. No replacement,
            // extension or reactivation through a delayed duplicate command.
            let same = sqlx::query_scalar::<_, Value>(
                "SELECT public_jwk FROM p_app_document.signers
                 WHERE workspace_id=$1 AND fingerprint=$2 AND name=$3
                   AND from_at=$4 AND until_at=$5 AND withdrawn_at IS NULL
                   AND until_at>statement_timestamp() FOR UPDATE",
            )
            .bind(&ws)
            .bind(digest)
            .bind(row.name)
            .bind(row.from)
            .bind(row.until)
            .fetch_optional(&mut *tx)
            .await
            .map_err(pg)?;
            if same.as_ref() != Some(&row.jwk) {
                return Err(OneError::conflict(
                    "the signer registration conflicts, expired or was withdrawn",
                ));
            }
        }
        ("app_document.signer_added", added)
    } else {
        let withdrawn = sqlx::query(
            "UPDATE p_app_document.signers SET withdrawn_by=$3,withdrawn_at=statement_timestamp()
             WHERE workspace_id=$1 AND fingerprint=$2 AND withdrawn_at IS NULL",
        )
        .bind(&ws)
        .bind(digest)
        .bind(&actor)
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected()
            == 1;
        if !withdrawn {
            let exists = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM p_app_document.signers
                WHERE workspace_id=$1 AND fingerprint=$2 AND withdrawn_at IS NOT NULL)",
            )
            .bind(&ws)
            .bind(digest)
            .fetch_one(&mut *tx)
            .await
            .map_err(pg)?;
            if !exists {
                return Err(OneError::not_found("workspace App signer"));
            }
        }
        ("app_document.signer_withdrawn", withdrawn)
    };
    if changed {
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("app-document:{workspace}"),
                kind,
                json!({"workspace_id":ws,"actor":actor,"fingerprint":digest}),
            ),
        )
        .await
        .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(json!({"fingerprint":digest,"changed":changed}))
}
