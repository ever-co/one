//! Email domains a team proves by DNS (spec 011 D4): JIT sign-up only happens for addresses in
//! them. The challenge is TXT `_ever-sso.<name>` = `ever-sso=<32 hex>`; a verified name belongs to
//! one team. Pending names are checked every 5 minutes for 72 hours, verified ones daily; a record
//! that disappears makes the name `failed`, which stops JIT for it (existing bindings stay).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_dns_api::RecordType;
use ever_one_http_api::{ApiError, ApiResult, ClientIp, CurrentPrincipal};
use ever_one_tenancy::Access;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;
use time::OffsetDateTime;

use crate::{Deps, audit, db, pg, publish, team_of};

/// A domain as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DomainView {
    id: String,
    name: String,
    record_name: String,
    record_value: String,
    status: String,
    #[serde(with = "time::serde::rfc3339::option")]
    verified_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    last_checked_at: Option<OffsetDateTime>,
    /// Pending names are re-checked for 72 hours from here.
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

const COLUMNS: &str = "id, name, record_name, record_value, status, verified_at, last_checked_at, \
                       workspace_id, created_at";

fn view(r: &sqlx::postgres::PgRow) -> Result<DomainView, sqlx::Error> {
    Ok(DomainView {
        id: r.try_get("id")?,
        name: r.try_get("name")?,
        record_name: r.try_get("record_name")?,
        record_value: r.try_get("record_value")?,
        status: r.try_get("status")?,
        verified_at: r.try_get("verified_at")?,
        last_checked_at: r.try_get("last_checked_at")?,
        created_at: r.try_get("created_at")?,
    })
}

pub(crate) async fn of_team(deps: &Deps, workspace: WorkspaceId) -> ApiResult<Vec<DomainView>> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_sso_oidc.domains WHERE workspace_id = $1 ORDER BY name"
    )))
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?
    .iter()
    .map(view)
    .collect::<Result<_, _>>()
    .map_err(pg)
}

/// Whether `email`'s domain is one this team has verified (exact match: `eng.acme.com` needs its
/// own record).
pub(crate) async fn verified_for(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    email: &str,
) -> ApiResult<bool> {
    let Some((_, domain)) = email.rsplit_once('@') else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_sso_oidc.domains
                         WHERE workspace_id = $1 AND name = $2 AND status = 'verified')",
    )
    .bind(workspace.to_string())
    .bind(domain.to_ascii_lowercase())
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

async fn manage(deps: &Deps, principal: &Principal, team: &str) -> ApiResult<Access> {
    let workspace = team_of(deps, principal, team).await?;
    Ok(Access::require_in(&deps.tenancy, principal, workspace, "sso-oidc:manage").await?)
}

pub(crate) async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<Vec<DomainView>>> {
    let a = manage(&deps, &p, &team).await?;
    Ok(Json(of_team(&deps, a.workspace).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Add {
    name: String,
}

pub(crate) async fn add(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<Add>,
) -> ApiResult<(StatusCode, Json<DomainView>)> {
    let a = manage(&deps, &p, &team).await?;
    let name = ever_one_dns_api::check_claimable_name(&body.name, &deps.reserved())
        .map_err(|why| ApiError::invalid(format!("invalid-name: {why}")))?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let token: [u8; 16] = rand::random();
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO p_sso_oidc.domains (id, workspace_id, name, record_name, record_value, created_by)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (workspace_id, name) DO UPDATE SET name = EXCLUDED.name
         RETURNING {COLUMNS}"
    )))
    .bind(ulid::Ulid::new().to_string())
    .bind(a.workspace.to_string())
    .bind(&name)
    .bind(format!("_ever-sso.{name}"))
    .bind(format!("ever-sso={}", hex::encode(token)))
    .bind(a.account.to_string())
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    let domain = view(&row).map_err(pg)?;
    audit(
        &mut tx,
        &p,
        a.workspace,
        "sso.domain_added",
        Some(format!("sso-domain:{}", domain.id)),
        json!({ "domain": name }),
    )
    .await?;
    publish(
        &mut tx,
        a.workspace,
        "sso.domain_changed",
        json!({ "name": name, "status": domain.status }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok((StatusCode::CREATED, Json(domain)))
}

/// What one look at a domain's record found.
enum Check {
    Found,
    Missing,
    Unavailable,
}

async fn look(deps: &Deps, record_name: &str, record_value: &str) -> Check {
    let Some(resolver) = deps.dns.current() else {
        return Check::Unavailable;
    };
    match resolver.lookup(record_name, RecordType::Txt).await {
        Ok(records) if records.iter().any(|r| r.trim() == record_value) => Check::Found,
        Ok(_) => Check::Missing,
        // Unavailable, or any failure the error enum grows: try again later, never "missing".
        Err(_) => Check::Unavailable,
    }
}

/// Marks a domain verified. The unique index lets one team at a time hold a verified name.
async fn mark(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    id: &str,
    found: bool,
    from: &str,
) -> ApiResult<()> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let status = if found {
        "verified"
    } else if from == "verified" {
        "failed"
    } else {
        from
    };
    let updated = sqlx::query(
        "UPDATE p_sso_oidc.domains
            SET status = $3, last_checked_at = now(),
                verified_at = CASE WHEN $3 = 'verified' THEN COALESCE(verified_at, now())
                                   ELSE verified_at END
          WHERE id = $1 AND workspace_id = $2
          RETURNING name",
    )
    .bind(id)
    .bind(workspace.to_string())
    .bind(status)
    .fetch_optional(&mut *tx)
    .await;
    let name: String = match updated {
        Ok(Some(r)) => r.try_get("name").map_err(pg)?,
        Ok(None) => return Err(ApiError::not_found("domain")),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(ApiError::conflict(
                "another team already verified this domain",
            ));
        }
        Err(e) => return Err(pg(e)),
    };
    if status != from {
        let action = match status {
            "verified" => "sso.domain_verified",
            "failed" => "sso.domain_failed",
            _ => "sso.domain_checked",
        };
        audit(
            &mut tx,
            principal,
            workspace,
            action,
            Some(format!("sso-domain:{id}")),
            json!({ "domain": name }),
        )
        .await?;
        publish(
            &mut tx,
            workspace,
            "sso.domain_changed",
            json!({ "name": name, "status": status }),
        )
        .await?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(())
}

pub(crate) async fn verify(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    _ip: ClientIp,
    Path((team, id)): Path<(String, String)>,
) -> ApiResult<Json<DomainView>> {
    let a = manage(&deps, &p, &team).await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    if !ever_one_auth::rate::hit(
        &mut conn,
        &format!("sso:verify:ws:{}", a.workspace),
        3600,
        30,
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(db)?
    {
        return Err(ApiError::too_many("too many checks; try again later"));
    }
    let row = sqlx::query(
        "SELECT record_name, record_value, status FROM p_sso_oidc.domains
          WHERE id = $1 AND workspace_id = $2",
    )
    .bind(&id)
    .bind(a.workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .ok_or_else(|| ApiError::not_found("domain"))?;
    drop(conn);
    let (record_name, record_value, status): (String, String, String) = (
        row.try_get("record_name").map_err(pg)?,
        row.try_get("record_value").map_err(pg)?,
        row.try_get("status").map_err(pg)?,
    );
    match look(&deps, &record_name, &record_value).await {
        Check::Found => mark(&deps, &p, a.workspace, &id, true, &status).await?,
        Check::Missing => mark(&deps, &p, a.workspace, &id, false, &status).await?,
        Check::Unavailable => {
            return Err(ApiError::from(OneError::NotConfigured(
                "verification-unavailable: the DNS lookup could not be made; try again shortly"
                    .into(),
            )));
        }
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_sso_oidc.domains WHERE id = $1"
    )))
    .bind(&id)
    .fetch_one(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(Json(view(&row).map_err(pg)?))
}

pub(crate) async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((team, id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let a = manage(&deps, &p, &team).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let name: Option<String> = sqlx::query_scalar(
        "DELETE FROM p_sso_oidc.domains WHERE id = $1 AND workspace_id = $2 RETURNING name",
    )
    .bind(&id)
    .bind(a.workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(name) = name else {
        return Err(ApiError::not_found("domain"));
    };
    audit(
        &mut tx,
        &p,
        a.workspace,
        "sso.domain_removed",
        Some(format!("sso-domain:{id}")),
        json!({ "domain": name }),
    )
    .await?;
    publish(
        &mut tx,
        a.workspace,
        "sso.domain_changed",
        json!({ "name": name, "status": "removed" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

/// The scheduled re-check: pending names every 5 minutes for 72 hours, verified ones daily.
pub(crate) async fn recheck_due(deps: &Deps) -> Result<(), OneError> {
    let due = sqlx::query(
        "SELECT id, workspace_id, record_name, record_value, status FROM p_sso_oidc.domains
          WHERE (status = 'pending' AND created_at > now() - interval '72 hours'
                 AND (last_checked_at IS NULL OR last_checked_at < now() - interval '5 minutes'))
             OR (status = 'verified'
                 AND (last_checked_at IS NULL OR last_checked_at < now() - interval '1 day'))
          ORDER BY last_checked_at NULLS FIRST LIMIT 100",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(|e| OneError::from(ever_one_db::DbError::sql(e)))?;
    for r in &due {
        let (Ok(id), Ok(ws), Ok(name), Ok(value), Ok(status)) = (
            r.try_get::<String, _>("id"),
            r.try_get::<String, _>("workspace_id"),
            r.try_get::<String, _>("record_name"),
            r.try_get::<String, _>("record_value"),
            r.try_get::<String, _>("status"),
        ) else {
            continue;
        };
        let Ok(workspace) = ws.parse::<WorkspaceId>() else {
            continue;
        };
        let found = match look(deps, &name, &value).await {
            Check::Found => true,
            Check::Missing => false,
            // An unanswerable lookup changes nothing.
            Check::Unavailable => continue,
        };
        if let Err(e) = mark(deps, &Principal::System, workspace, &id, found, &status).await {
            tracing::warn!(domain = %id, error = ?e, "sso-oidc: domain re-check not recorded");
        }
    }
    Ok(())
}
