//! Gateway-role queries only. A reserved target cannot be adopted by a
//! second id, including after a lost response from the agent.

use ever_one_app_gateway_api::{GatewayWish, Waiting};
use ever_one_core::OneError;
use ever_one_crypto::es256::Es256PublicKey;
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use super::{Installer, Request, db};

/// Last committed result of the installer. Current health and release
/// promotion checks are always required independently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Reserved or between steps.
    Installing,
    /// The program is parked. The reason is safe to show to the installer.
    Waiting(Waiting),
    /// The installation completed its final authenticated checks.
    Ready,
}

impl Installer {
    /// Inspect only the approved target and scope. No claim data is returned.
    /// # Errors
    /// The request is unauthorized, unknown, changed or the store is unavailable.
    pub async fn status(&self, pool: &PgPool, request: &Request) -> Result<Status, OneError> {
        self.authorize(request).await?;
        let row: Option<(bool, Option<sqlx::types::Json<Waiting>>)> = sqlx::query_as(
            "SELECT ready, waiting FROM p_app_gateway.node_installations
             WHERE gateway_id = $1 AND workspace_id = $2 AND target_id = $3
               AND home_host = $4 AND digest = $5",
        )
        .bind(&request.gateway)
        .bind(request.workspace.to_string())
        .bind(&request.target)
        .bind(&request.home_host)
        .bind(&request.digest)
        .fetch_optional(pool)
        .await
        .map_err(db)?;
        match row {
            Some((true, None)) => Ok(Status::Ready),
            Some((false, Some(waiting))) => Ok(Status::Waiting(waiting.0)),
            Some((false, None)) => Ok(Status::Installing),
            _ => Err(conflict()),
        }
    }
}

pub(super) async fn record_wait(
    conn: &mut PgConnection,
    request: &Request,
    wait: Option<&Waiting>,
) -> Result<(), OneError> {
    let updated = sqlx::query(
        "UPDATE p_app_gateway.node_installations SET waiting = $6
         WHERE gateway_id = $1 AND workspace_id = $2 AND target_id = $3
               AND home_host = $4 AND digest = $5",
    )
    .bind(&request.gateway)
    .bind(request.workspace.to_string())
    .bind(&request.target)
    .bind(&request.home_host)
    .bind(&request.digest)
    .bind(wait.map(sqlx::types::Json))
    .execute(conn)
    .await
    .map_err(db)?;
    if updated.rows_affected() != 1 {
        return Err(conflict());
    }
    Ok(())
}

pub(super) struct Binding {
    pub wish: GatewayWish,
    pub owner: String,
    pub control: Option<Es256PublicKey>,
    pub initial: Option<i64>,
    pub confirmed: bool,
    pub installed: bool,
}

pub(super) async fn reserve(
    conn: &mut PgConnection,
    request: &Request,
    owner: &str,
    kid: &str,
) -> Result<(), OneError> {
    let reserved: Option<String> = sqlx::query_scalar(
        "INSERT INTO p_app_gateway.node_installations AS i
         (gateway_id,workspace_id,target_id,home_host,owner,digest,policy_kid)
         VALUES ($1,$2,$3,$4,$5,$6,$7)
         ON CONFLICT (gateway_id) DO UPDATE SET ready = false, waiting = NULL
         WHERE i.workspace_id = $2 AND i.target_id = $3 AND i.home_host = $4
           AND i.owner = $5 AND i.digest = $6 AND i.policy_kid = $7
         RETURNING gateway_id",
    )
    .bind(&request.gateway)
    .bind(request.workspace.to_string())
    .bind(&request.target)
    .bind(&request.home_host)
    .bind(owner)
    .bind(&request.digest)
    .bind(kid)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| {
        if error
            .as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
        {
            conflict()
        } else {
            db(error)
        }
    })?;
    if reserved.is_none() {
        return Err(conflict());
    }
    let busy: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM p_app_gateway.gateways g
             JOIN p_app_gateway.node_installations i ON i.gateway_id = $1
             WHERE (g.id = $1 OR (g.workspace_id = $2 AND g.target_id = $3
                    AND g.removed_at IS NULL))
               AND (g.id <> $1 OR i.control_kid IS NULL OR g.removed_at IS NOT NULL
                    OR g.workspace_id <> $2 OR g.target_id <> $3 OR g.form <> 'server'))",
    )
    .bind(&request.gateway)
    .bind(request.workspace.to_string())
    .bind(&request.target)
    .fetch_one(conn)
    .await
    .map_err(db)?;
    if busy {
        return Err(conflict());
    }
    Ok(())
}

pub(super) fn conflict() -> OneError {
    OneError::conflict("gateway enrollment differs from this approved installation")
}

/// Reconstruct the public binding from the installation and the *active* key.
/// Never accept an owner, key or proof from a program input.
pub(super) async fn binding(pool: &PgPool, request: &Request) -> Result<Option<Binding>, OneError> {
    let row = sqlx::query(
        "SELECT i.owner, i.policy_kid, i.control_kid, i.initial_version,
                i.installed_at IS NOT NULL AS installed, k.public_jwk,
                g.id, g.control_key_jwk, g.policy_version,
                COALESCE(
                    g.confirmed_version = g.policy_version
                    AND g.policy_version >= i.initial_version
                    AND g.report #>> '{program,digest}' = i.digest
                    AND g.report #>> '{policy,stored}' = g.policy_version::text
                    AND g.last_seen_at >= now() - interval '2 minutes', false
                ) AS confirmed
         FROM p_app_gateway.node_installations i
         JOIN p_app_gateway.installation o ON o.owner = i.owner
         JOIN p_app_gateway.policy_keys k ON k.workspace_id = i.workspace_id
             AND k.kid = i.policy_kid AND k.state = 'signing'
         LEFT JOIN p_app_gateway.gateways g ON g.id = i.gateway_id
         WHERE i.gateway_id = $1 AND i.workspace_id = $2 AND i.target_id = $3
           AND i.home_host = $4 AND i.digest = $5
           AND (g.id IS NULL OR (g.workspace_id = $2 AND g.target_id = $3
                 AND g.form = 'server' AND g.removed_at IS NULL))",
    )
    .bind(&request.gateway)
    .bind(request.workspace.to_string())
    .bind(&request.target)
    .bind(&request.home_host)
    .bind(&request.digest)
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let jwk: Value = row.try_get("public_jwk").map_err(db)?;
    let kid: String = row.try_get("policy_kid").map_err(db)?;
    let Some(policy) = Es256PublicKey::from_jwk(&jwk).filter(|k| k.thumbprint() == kid) else {
        return Ok(None);
    };
    let id: Option<String> = row.try_get("id").map_err(db)?;
    let key: Option<String> = row.try_get("control_kid").map_err(db)?;
    let jwk: Option<Value> = row.try_get("control_key_jwk").map_err(db)?;
    let control = match (id, key, jwk) {
        (None, None, None) => None,
        (Some(_), Some(kid), Some(jwk)) => {
            let Some(public) = Es256PublicKey::from_jwk(&jwk).filter(|k| k.thumbprint() == kid)
            else {
                return Ok(None);
            };
            Some(public)
        }
        _ => return Ok(None),
    };
    let initial: Option<i64> = row.try_get("initial_version").map_err(db)?;
    let version: Option<i64> = row.try_get("policy_version").map_err(db)?;
    if initial.is_none() && version.unwrap_or_default() != 0 {
        return Ok(None);
    }
    Ok(Some(Binding {
        wish: request.wish(&policy),
        owner: row.try_get("owner").map_err(db)?,
        control,
        initial,
        confirmed: row.try_get("confirmed").map_err(db)?,
        installed: row.try_get("installed").map_err(db)?,
    }))
}

/// Never replace any existing key, including on repair. The link still needs
/// a proof signed by this key before it can confirm even the empty policy.
pub(super) async fn pin(
    conn: &mut PgConnection,
    binding: &Binding,
    control: Es256PublicKey,
) -> Result<bool, OneError> {
    let wish = &binding.wish;
    let kid = control.thumbprint();
    let inserted = sqlx::query(
        "INSERT INTO p_app_gateway.gateways (id,workspace_id,target_id,form,control_key_jwk)
         VALUES ($1,$2,$3,'server',$4) ON CONFLICT DO NOTHING",
    )
    .bind(&wish.gateway)
    .bind(wish.workspace.to_string())
    .bind(&wish.target)
    .bind(control.jwk(&kid))
    .execute(&mut *conn)
    .await
    .map_err(db)?;
    if inserted.rows_affected() != 1 {
        return Ok(false);
    }
    let pinned = sqlx::query(
        "UPDATE p_app_gateway.node_installations SET control_kid = $2
         WHERE gateway_id = $1 AND control_kid IS NULL AND owner = $3",
    )
    .bind(&wish.gateway)
    .bind(kid)
    .bind(&binding.owner)
    .execute(conn)
    .await
    .map_err(db)?;
    if pinned.rows_affected() != 1 {
        return Err(conflict());
    }
    Ok(true)
}

// Keep the pinned signer active through publication. A key rotated since
// the pre-transaction read must never trigger key creation here.
pub(super) async fn lock_signer(
    conn: &mut PgConnection,
    binding: &Binding,
    kid: &str,
) -> Result<bool, OneError> {
    let current: Option<String> = sqlx::query_scalar(
        "SELECT k.kid FROM p_app_gateway.node_installations i
         JOIN p_app_gateway.policy_keys k ON k.workspace_id = i.workspace_id
           AND k.kid = i.policy_kid AND k.state = 'signing'
         WHERE i.gateway_id = $1 AND i.owner = $2 AND k.kid = $3
           AND i.initial_version IS NULL AND i.control_kid IS NOT NULL
         FOR SHARE OF k",
    )
    .bind(&binding.wish.gateway)
    .bind(&binding.owner)
    .bind(kid)
    .fetch_optional(conn)
    .await
    .map_err(db)?;
    Ok(current.is_some())
}

pub(super) async fn note_initial(conn: &mut PgConnection, gateway: &str) -> Result<(), OneError> {
    let set = sqlx::query(
        "UPDATE p_app_gateway.node_installations SET initial_version = 1
         WHERE gateway_id = $1 AND initial_version IS NULL AND control_kid IS NOT NULL",
    )
    .bind(gateway)
    .execute(conn)
    .await
    .map_err(db)?;
    if set.rows_affected() != 1 {
        return Err(conflict());
    }
    Ok(())
}

pub(super) async fn finish(conn: &mut PgConnection, binding: &Binding) -> Result<(), OneError> {
    let control = binding.control.ok_or_else(conflict)?;
    let set = sqlx::query(
        "UPDATE p_app_gateway.node_installations i
         SET installed_at = COALESCE(installed_at, now()), ready = true, waiting = NULL
         FROM p_app_gateway.gateways g
         WHERE i.gateway_id = $1 AND g.id = i.gateway_id AND g.removed_at IS NULL
           AND i.control_kid = $2 AND g.control_key_jwk = $3 AND i.owner = $4
           AND g.policy_version = g.confirmed_version AND g.policy_version >= i.initial_version
           AND g.report #>> '{program,digest}' = i.digest
           AND g.report #>> '{policy,stored}' = g.policy_version::text
           AND g.last_seen_at >= now() - interval '2 minutes'",
    )
    .bind(&binding.wish.gateway)
    .bind(control.thumbprint())
    .bind(control.jwk(&control.thumbprint()))
    .bind(&binding.owner)
    .execute(conn)
    .await
    .map_err(db)?;
    if set.rows_affected() != 1 {
        return Err(conflict());
    }
    Ok(())
}
