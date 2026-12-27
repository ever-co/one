//! Staff operations on a team's billing (spec 006 decision 8): credit grants and abuse holds.
//!
//! Served under `/v1/billing/admin/{workspace}`, guarded by the `staff` contract: a non-staff
//! caller gets 404 (the routes do not exist for them), staff who have not stepped up get 403.
//!
//! - `GET` (`admin:read`): the team's hold, prepaid credit and recent grants.
//! - `POST …/credit` (`admin:billing`): grants prepaid credit through the ledger
//!   (`credit.granted`: `platform:grants` → the team's wallet), idempotent on the caller's key.
//! - `PUT` / `DELETE …/hold` (`admin:abuse`): holds a team. While held, every gate refuses new
//!   work; reading, exporting and deleting keep working.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use ever_one_core::{Currency, Money, OneError, Principal, WorkspaceId};
use ever_one_http_api::{ApiError, ApiResult, SignedIn};
use ever_one_ledger::{NewEntry, Posting};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

use crate::{Deps, pg, store};

/// The largest single grant, in cents ($10,000).
pub(crate) const MAX_GRANT_MINOR: i64 = 1_000_000;
/// The expense account grants are drawn from.
const GRANTS_ACCOUNT: &str = "platform:grants";
/// What a held team is told (the staff reason stays with staff).
pub(crate) const HELD: &str = "this team is on hold: contact support";

pub(crate) fn router(deps: Deps) -> Router {
    Router::new()
        .route("/admin/{workspace}", get(detail))
        .route("/admin/{workspace}/credit", post(grant))
        .route("/admin/{workspace}/hold", put(hold).delete(release))
        .with_state(deps)
}

/// Whether a team is on hold.
pub(crate) async fn held(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<bool, OneError> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM p_billing.holds WHERE workspace_id = $1)")
        .bind(workspace.to_string())
        .fetch_one(&mut *conn)
        .await
        .map_err(pg)
}

async fn staff(deps: &Deps, principal: &Principal, scope: &str) -> ApiResult<()> {
    deps.staff.require(principal, scope).await?;
    Ok(())
}

/// The team, which must exist (staff act on real teams only).
async fn team(conn: &mut PgConnection, id: &str) -> ApiResult<WorkspaceId> {
    let workspace: WorkspaceId = id
        .parse()
        .map_err(|_| ApiError::from(OneError::not_found("workspace")))?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM one_workspaces WHERE id = $1 AND deleted_at IS NULL)",
    )
    .bind(workspace.to_string())
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    if exists {
        Ok(workspace)
    } else {
        Err(OneError::not_found("workspace").into())
    }
}

async fn record(
    conn: &mut PgConnection,
    principal: &Principal,
    action: &str,
    workspace: WorkspaceId,
    data: Value,
) -> Result<(), OneError> {
    record_with(conn, principal, action, workspace, data, None, None).await
}

/// [`record`] with the staff member's reason and, for a reversible change, the request that
/// undoes it (rule R133).
async fn record_with(
    conn: &mut PgConnection,
    principal: &Principal,
    action: &str,
    workspace: WorkspaceId,
    data: Value,
    reason: Option<&str>,
    undo: Option<Value>,
) -> Result<(), OneError> {
    let mut entry = ever_one_audit::Entry::new(principal, action)
        .target(format!("workspace:{workspace}"))
        .data(data);
    if let Some(reason) = reason {
        entry = entry.reason(reason);
    }
    if let Some(undo) = undo {
        entry = entry.undo(undo);
    }
    ever_one_audit::record(conn, &entry)
        .await
        .map(|_| ())
        .map_err(OneError::from)
}

async fn detail(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    staff(&deps, &signed_in.principal, "admin:read").await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    let workspace = team(&mut conn, &id).await?;
    let hold = sqlx::query(
        "SELECT reason, placed_by, placed_at FROM p_billing.holds WHERE workspace_id = $1",
    )
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| ApiError::from(pg(e)))?
    .map(|r| -> Result<Value, sqlx::Error> {
        Ok(json!({
            "reason": r.try_get::<String, _>("reason")?,
            "by": r.try_get::<String, _>("placed_by")?,
            "at": r.try_get::<OffsetDateTime, _>("placed_at")?
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
        }))
    })
    .transpose()
    .map_err(|e| ApiError::from(pg(e)))?;
    let credit_minor = store::ledger_credit(&mut conn, workspace).await?;
    let grants = sqlx::query(
        "SELECT data, at FROM one_audit
          WHERE action = 'admin.credit_granted' AND target = $1
          ORDER BY at DESC LIMIT 20",
    )
    .bind(format!("workspace:{workspace}"))
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| ApiError::from(pg(e)))?
    .iter()
    .map(|r| {
        let mut data: Value = r.try_get("data").unwrap_or(Value::Null);
        if let (Some(obj), Ok(at)) = (data.as_object_mut(), r.try_get::<OffsetDateTime, _>("at")) {
            obj.insert(
                "at".into(),
                json!(
                    at.format(&time::format_description::well_known::Rfc3339)
                        .unwrap_or_default()
                ),
            );
        }
        data
    })
    .collect::<Vec<_>>();
    // This period, in enough detail to explain a charge (spec 013): the lines, the builders and
    // their active minutes (aggregate only), the clusters, and rows the provider has not taken.
    // The view takes connections of its own: this one is given back first (under per-plugin
    // database roles the plugin may have only one).
    drop(conn);
    let v = crate::view(&deps, workspace).await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    let clusters = store::clusters(&mut conn, workspace, v.account.period_end).await?;
    let counts = sqlx::query(
        "SELECT
             (SELECT count(*) FROM p_billing.builder_minutes
               WHERE workspace_id = $1 AND minute >= $2 AND minute < $3) AS active_minutes,
             (SELECT count(*) FROM p_billing.usage
               WHERE workspace_id = $1 AND billable AND reported_at IS NULL) AS unreported,
             (SELECT count(*) FROM p_billing.usage
               WHERE workspace_id = $1 AND report_error IS NOT NULL) AS refused",
    )
    .bind(workspace.to_string())
    .bind(v.account.period_start)
    .bind(v.account.period_end)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    let count = |name: &str| -> ApiResult<i64> {
        counts
            .try_get::<i64, _>(name)
            .map_err(|e| ApiError::from(pg(e)))
    };
    let rfc3339 = |t: OffsetDateTime| {
        t.format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default()
    };
    let builders = deps.tenancy.builder_count(workspace).await?;
    Ok(Json(json!({
        "workspace": workspace.to_string(),
        "hold": hold,
        "credit_minor": credit_minor,
        "grants": grants,
        "plan": v.plan.key,
        "period": { "start": rfc3339(v.account.period_start), "end": rfc3339(v.account.period_end) },
        "lines": v.lines,
        "spent_minor": v.full_spent_minor,
        "builders": { "count": builders, "active_minutes": count("active_minutes")? },
        "clusters": clusters,
        "unreported": count("unreported")?,
        "refused": count("refused")?,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantBody {
    amount_minor: i64,
    reason: String,
    /// The caller's idempotency key (a retry with the same key grants once).
    key: String,
}

fn valid_reason(reason: &str) -> Result<&str, ApiError> {
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > 500 {
        return Err(ApiError::invalid(
            "a reason of 1–500 characters is required",
        ));
    }
    Ok(reason)
}

async fn grant(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
    Json(body): Json<GrantBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    staff(&deps, &signed_in.principal, "admin:billing").await?;
    if !(1..=MAX_GRANT_MINOR).contains(&body.amount_minor) {
        return Err(ApiError::invalid("a grant is between $0.01 and $10,000"));
    }
    let reason = valid_reason(&body.reason)?;
    let key = body.key.trim();
    if key.is_empty()
        || key.len() > 64
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(ApiError::invalid("`key` is 1–64 of [A-Za-z0-9_-]"));
    }
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    let workspace = team(&mut tx, &id).await?;
    let amount = Money::from_minor(body.amount_minor, Currency::Usd);
    let code = Currency::Usd.code();
    let wallet = store::wallet_key(workspace);
    ever_one_ledger::ensure_account(&mut tx, &wallet, "liability", code).await?;
    ever_one_ledger::ensure_account(&mut tx, GRANTS_ACCOUNT, "expense", code).await?;
    // The reference names the team, so a key is scoped to that team: the same key on another
    // team is a different grant.
    let entry = NewEntry::new(
        "credit.granted",
        deps.entity.clone(),
        vec![
            Posting::debit(GRANTS_ACCOUNT, amount),
            Posting::credit(wallet, amount)?,
        ],
    )
    .with_reference(format!("grant:{workspace}:{key}"));
    let posted = ever_one_ledger::post(&mut tx, &entry)
        .await
        .map_err(|e| match e {
            // The ledger refuses one reference for two different movements.
            OneError::Money(_) => OneError::Conflict(
                "this grant key was already used for a different amount; use a new key".into(),
            ),
            other => other,
        })?;
    let fresh: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM one_audit
                             WHERE action = 'admin.credit_granted' AND target = $1
                               AND data->>'entry' = $2)",
    )
    .bind(format!("workspace:{workspace}"))
    .bind(posted.ulid.to_string())
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    if fresh {
        record_with(
            &mut tx,
            &signed_in.principal,
            "admin.credit_granted",
            workspace,
            json!({ "amount_minor": body.amount_minor, "reason": reason,
                    "entry": posted.ulid.to_string(), "by": signed_in.account.to_string() }),
            Some(reason),
            None,
        )
        .await?;
    }
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    let credit_minor = store::ledger_credit(&mut conn, workspace).await?;
    Ok((
        if fresh {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(json!({ "entry": posted.ulid.to_string(), "credit_minor": credit_minor })),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldBody {
    reason: String,
}

async fn hold(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
    Json(body): Json<HoldBody>,
) -> ApiResult<StatusCode> {
    staff(&deps, &signed_in.principal, "admin:abuse").await?;
    let reason = valid_reason(&body.reason)?;
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    let workspace = team(&mut tx, &id).await?;
    // The undo puts back what stood before: no hold (lift it), or the earlier reason.
    let earlier: Option<String> =
        sqlx::query_scalar("SELECT reason FROM p_billing.holds WHERE workspace_id = $1 FOR UPDATE")
            .bind(workspace.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| ApiError::from(pg(e)))?;
    sqlx::query(
        "INSERT INTO p_billing.holds (workspace_id, reason, placed_by) VALUES ($1, $2, $3)
         ON CONFLICT (workspace_id) DO UPDATE SET reason = EXCLUDED.reason,
             placed_by = EXCLUDED.placed_by, placed_at = now()",
    )
    .bind(workspace.to_string())
    .bind(reason)
    .bind(signed_in.account.to_string())
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    record_with(
        &mut tx,
        &signed_in.principal,
        "admin.hold_set",
        workspace,
        json!({ "reason": reason }),
        Some(reason),
        Some(match earlier {
            None => {
                json!({ "method": "DELETE", "path": format!("/v1/billing/admin/{workspace}/hold") })
            }
            Some(before) => json!({
                "method": "PUT",
                "path": format!("/v1/billing/admin/{workspace}/hold"),
                "body": { "reason": before },
            }),
        }),
    )
    .await?;
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn release(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    staff(&deps, &signed_in.principal, "admin:abuse").await?;
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    let workspace = team(&mut tx, &id).await?;
    let removed = sqlx::query("DELETE FROM p_billing.holds WHERE workspace_id = $1")
        .bind(workspace.to_string())
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::from(pg(e)))?
        .rows_affected()
        > 0;
    if removed {
        record(
            &mut tx,
            &signed_in.principal,
            "admin.hold_released",
            workspace,
            json!({}),
        )
        .await?;
    }
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    Ok(StatusCode::NO_CONTENT)
}
