//! The uptime API (spec 037 / H16 decision 29): `/v1/observe/uptime[/{id}[/run|/incidents]]`
//! and the heartbeat address.
//!
//! - Reading needs `observe:read` anywhere in the workspace; making, changing, deleting and
//!   running a check now need `observe:write` on it.
//! - An http check's `headers` are sealed (`observe-uptime:{id}`) and never shown again: a read
//!   names them only. A change without `headers` keeps them; `headers: {}` clears them.
//! - A heartbeat check's token is shown once, when it is made (or a check becomes one); it is
//!   stored hashed. `POST /v1/observe/heartbeat/{token}` needs nothing else.
//! - A workspace keeps at most [`MAX_CHECKS`] checks.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Json, Router, routing::get, routing::post};
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_tenancy::Access;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::check::{
    Check, INTERVALS, Kind, MAX_CHECKS, MAX_THRESHOLD, MAX_TIMEOUT_S, ONE, check_headers,
    check_vantages, reach_of,
};
use super::probe::aad;
use super::record;
use crate::Deps;

pub(crate) fn routes() -> Router<Deps> {
    Router::new()
        .route("/uptime", get(list).post(create))
        .route("/uptime/{id}", get(read).put(update).delete(remove))
        .route("/uptime/{id}/run", post(run_now))
        .route("/uptime/{id}/incidents", get(incidents))
        .route("/heartbeat/{token}", post(heartbeat))
        .route("/uptime/auto", get(auto_list))
        .route("/uptime/auto/{resource}", axum::routing::put(auto_set))
}

async fn reader(deps: &Deps, p: &Principal) -> ApiResult<Access> {
    Ok(Access::require_anywhere(&deps.pool, &deps.tenancy, p, "observe:read").await?)
}

async fn writer(deps: &Deps, p: &Principal) -> ApiResult<Access> {
    Ok(Access::require(&deps.pool, &deps.tenancy, p, "observe:write").await?)
}

const fn a_minute() -> u32 {
    60
}

const fn ten_seconds() -> u32 {
    10
}

const fn two() -> u32 {
    2
}

const fn yes() -> bool {
    true
}

/// A check as the API takes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckBody {
    name: String,
    kind: String,
    #[serde(default)]
    config: Value,
    /// An http check's headers (sealed); absent keeps them on a change.
    #[serde(default)]
    headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    resource: Option<String>,
    #[serde(default = "a_minute")]
    interval_s: u32,
    #[serde(default = "ten_seconds")]
    timeout_s: u32,
    #[serde(default = "two")]
    failure_threshold: u32,
    #[serde(default = "yes")]
    enabled: bool,
    /// Where it runs: `one` and node target ids (`["one"]` unless set).
    #[serde(default = "only_one")]
    vantages: Vec<String>,
}

fn only_one() -> Vec<String> {
    vec![ONE.to_owned()]
}

impl CheckBody {
    fn check(&self, loopback: bool) -> Result<Kind, String> {
        let name = self.name.trim();
        if name.is_empty() || name.len() > 100 {
            return Err("a check's name is 1 to 100 characters".into());
        }
        if !INTERVALS.contains(&self.interval_s) {
            return Err(format!(
                "`interval_s` is {} to {}",
                INTERVALS.start(),
                INTERVALS.end()
            ));
        }
        if !(1..=MAX_TIMEOUT_S).contains(&self.timeout_s) || self.timeout_s > self.interval_s {
            return Err(format!(
                "`timeout_s` is 1 to {MAX_TIMEOUT_S}, and at most the interval"
            ));
        }
        if !(1..=MAX_THRESHOLD).contains(&self.failure_threshold) {
            return Err(format!("`failure_threshold` is 1 to {MAX_THRESHOLD}"));
        }
        let config = if self.config.is_null() {
            json!({})
        } else {
            self.config.clone()
        };
        check_vantages(&self.vantages)?;
        let kind = Kind::parse(&self.kind, config, reach_of(&self.vantages, loopback))?;
        let nodes = self.vantages.iter().any(|v| v != ONE);
        if nodes && matches!(kind, Kind::Heartbeat) {
            return Err("a heartbeat check runs at `one` only".into());
        }
        if let Some(headers) = &self.headers {
            if !kind.is_http() && !headers.is_empty() {
                return Err("only an http check sends headers".into());
            }
            if nodes && !headers.is_empty() {
                return Err(
                    "a check with headers runs at `one` only: a node's command never carries a \
                     secret"
                        .into(),
                );
            }
            check_headers(headers)?;
        }
        Ok(kind)
    }
}

fn at(r: &sqlx::postgres::PgRow, c: &str) -> Result<Option<String>, sqlx::Error> {
    Ok(r.try_get::<Option<OffsetDateTime>, _>(c)?
        .and_then(|t| t.format(&Rfc3339).ok()))
}

/// A check as the API shows it: never its headers' values, never its token.
fn view(r: &sqlx::postgres::PgRow, deps: &Deps) -> Result<Value, sqlx::Error> {
    let id: String = r.try_get("id")?;
    let sealed: Option<String> = r.try_get("secret_sealed")?;
    let headers: Vec<String> = sealed
        .as_deref()
        .and_then(|s| deps.sealer.as_ref()?.open_str(s, &aad(&id)).ok())
        .and_then(|text| serde_json::from_str::<BTreeMap<String, String>>(&text).ok())
        .map(|h| h.into_keys().collect())
        .unwrap_or_default();
    Ok(json!({
        "id": id,
        "name": r.try_get::<String, _>("name")?,
        "kind": r.try_get::<String, _>("kind")?,
        "target": r.try_get::<String, _>("target")?,
        "config": r.try_get::<Value, _>("config")?,
        "headers": headers,
        "project": r.try_get::<Option<String>, _>("project_id")?,
        "resource": r.try_get::<Option<String>, _>("resource_id")?,
        "interval_s": r.try_get::<i32, _>("interval_s")?,
        "timeout_s": r.try_get::<i32, _>("timeout_s")?,
        "failure_threshold": r.try_get::<i32, _>("failure_threshold")?,
        "vantages": r.try_get::<Value, _>("vantages")?,
        "state": r.try_get::<String, _>("state")?,
        "failures": r.try_get::<i32, _>("failures")?,
        "last_run_at": at(r, "last_run_at")?,
        "last_result": r.try_get::<Option<Value>, _>("last_result")?,
        "last_beat_at": at(r, "last_beat_at")?,
        "enabled": r.try_get::<bool, _>("enabled")?,
        "auto": r.try_get::<bool, _>("auto")?,
        "created_at": at(r, "created_at")?,
        "updated_at": at(r, "updated_at")?,
    }))
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    Ok(Json(listing(&deps, access.workspace).await?))
}

/// `workspace`'s checks with their uptime (the REST route's and the action's).
///
/// # Errors
/// The database's failures.
pub(crate) async fn listing(deps: &Deps, workspace: WorkspaceId) -> Result<Value, OneError> {
    let rows = sqlx::query(
        "SELECT * FROM p_observe.uptime_checks WHERE workspace_id = $1 ORDER BY name LIMIT 1000",
    )
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::pg)?;
    let mut uptimes = record::uptimes(&deps.pool, workspace, OffsetDateTime::now_utc()).await?;
    let mut items = Vec::with_capacity(rows.len());
    for r in &rows {
        let mut item = view(r, deps).map_err(crate::pg)?;
        if let Some(id) = item["id"].as_str() {
            item["uptime"] = uptimes.remove(id).unwrap_or(Value::Null);
        }
        items.push(item);
    }
    Ok(json!({ "items": items }))
}

async fn row(deps: &Deps, workspace: WorkspaceId, id: &str) -> ApiResult<sqlx::postgres::PgRow> {
    Ok(row_in(deps, workspace, id).await?)
}

/// Check `id` of `workspace`.
///
/// # Errors
/// `not-found`; the database's failures.
async fn row_in(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<sqlx::postgres::PgRow, OneError> {
    sqlx::query("SELECT * FROM p_observe.uptime_checks WHERE id = $1 AND workspace_id = $2")
        .bind(id)
        .bind(workspace.to_string())
        .fetch_optional(&deps.pool)
        .await
        .map_err(crate::pg)?
        .ok_or_else(|| OneError::not_found("uptime check"))
}

/// A project or resource named in a body must be one of the workspace's.
async fn owned(deps: &Deps, workspace: WorkspaceId, body: &CheckBody) -> ApiResult<()> {
    if let Some(project) = &body.project {
        let found = deps.projects.by_id(project).await;
        if !found.is_ok_and(|p| p.workspace == workspace) {
            return Err(ApiError::invalid(
                "`project` is not one of this workspace's",
            ));
        }
    }
    if body.resource.is_some() && body.project.is_none() {
        return Err(ApiError::invalid(
            "a check of a resource names its project too",
        ));
    }
    if body
        .resource
        .as_deref()
        .is_some_and(|r| r.is_empty() || r.len() > 64)
    {
        return Err(ApiError::invalid("`resource` is a resource id"));
    }
    Ok(())
}

/// The node vantage points must be node targets of the workspace.
async fn nodes(deps: &Deps, workspace: WorkspaceId, vantages: &[String]) -> ApiResult<()> {
    for v in vantages.iter().filter(|v| v.as_str() != ONE) {
        let row = deps.directory.resolve(v).await?;
        let ours = row.is_some_and(|r| {
            r.workspace == Some(workspace)
                && r.kind == ever_one_deploy_api::workload_target::TargetKind::Node
        });
        if !ours {
            return Err(ApiError::invalid(format!(
                "{v:?} is not one of this workspace's node targets"
            )));
        }
    }
    Ok(())
}

/// The headers sealed for check `id`, when there are any.
fn seal(deps: &Deps, id: &str, headers: &BTreeMap<String, String>) -> ApiResult<Option<String>> {
    if headers.is_empty() {
        return Ok(None);
    }
    let sealer = deps
        .sealer
        .as_ref()
        .ok_or_else(|| ApiError::conflict("this installation cannot seal a check's headers"))?;
    let text = serde_json::to_string(headers).map_err(|_| ApiError::internal())?;
    sealer
        .seal_str(&text, &aad(id))
        .map(Some)
        .map_err(|_| ApiError::internal())
}

async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<CheckBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let access = writer(&deps, &p).await?;
    let kind = body.check(deps.loopback).map_err(ApiError::invalid)?;
    owned(&deps, access.workspace, &body).await?;
    nodes(&deps, access.workspace, &body.vantages).await?;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_observe.uptime_checks WHERE workspace_id = $1")
            .bind(access.workspace.to_string())
            .fetch_one(&deps.pool)
            .await
            .map_err(crate::api)?;
    if count >= MAX_CHECKS {
        return Err(ApiError::conflict(format!(
            "a workspace keeps at most {MAX_CHECKS} uptime checks"
        )));
    }
    let id = format!("upc_{}", ulid::Ulid::new().to_string().to_lowercase());
    let sealed = seal(
        &deps,
        &id,
        body.headers.as_ref().unwrap_or(&BTreeMap::new()),
    )?;
    let token = matches!(kind, Kind::Heartbeat).then(ever_one_auth::tokens::generate);
    let row = sqlx::query(
        "INSERT INTO p_observe.uptime_checks (id, workspace_id, project_id, resource_id, name, kind,
                target, config, secret_sealed, interval_s, timeout_s, failure_threshold,
                heartbeat_token_hash, enabled, created_by, vantages)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         ON CONFLICT (workspace_id, name) DO NOTHING RETURNING *",
    )
    .bind(&id)
    .bind(access.workspace.to_string())
    .bind(&body.project)
    .bind(&body.resource)
    .bind(body.name.trim())
    .bind(kind.name())
    .bind(kind.target())
    .bind(kind.config())
    .bind(&sealed)
    .bind(i32::try_from(body.interval_s).unwrap_or(i32::MAX))
    .bind(i32::try_from(body.timeout_s).unwrap_or(i32::MAX))
    .bind(i32::try_from(body.failure_threshold).unwrap_or(i32::MAX))
    .bind(token.as_deref().map(ever_one_auth::tokens::hash))
    .bind(body.enabled)
    .bind(p.account().map(|a| a.to_string()))
    .bind(serde_json::to_value(&body.vantages).unwrap_or_default())
    .fetch_optional(&deps.pool)
    .await
    .map_err(crate::api)?
    .ok_or_else(|| ApiError::conflict(format!("a check named {:?} exists", body.name.trim())))?;
    super::run(&deps, access.workspace).await;
    let mut out = view(&row, &deps).map_err(crate::api)?;
    if let Some(token) = token {
        out["heartbeat_token"] = Value::from(token.as_str());
        out["heartbeat_path"] = Value::from(format!("/v1/observe/heartbeat/{token}"));
    }
    Ok((StatusCode::CREATED, Json(out)))
}

async fn read(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    let row = row(&deps, access.workspace, &id).await?;
    let mut out = view(&row, &deps).map_err(crate::api)?;
    let mut uptimes =
        record::uptimes(&deps.pool, access.workspace, OffsetDateTime::now_utc()).await?;
    out["uptime"] = uptimes.remove(&id).unwrap_or(Value::Null);
    Ok(Json(out))
}

async fn update(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<CheckBody>,
) -> ApiResult<Json<Value>> {
    let access = writer(&deps, &p).await?;
    let kind = body.check(deps.loopback).map_err(ApiError::invalid)?;
    owned(&deps, access.workspace, &body).await?;
    nodes(&deps, access.workspace, &body.vantages).await?;
    let before = row(&deps, access.workspace, &id).await?;
    let was_heartbeat = before.try_get::<String, _>("kind").map_err(crate::api)? == "heartbeat";
    let sealed = match &body.headers {
        Some(headers) => seal(&deps, &id, headers)?,
        None if kind.is_http() => before
            .try_get::<Option<String>, _>("secret_sealed")
            .map_err(crate::api)?,
        None => None,
    };
    // A check that becomes a heartbeat gets its token now; one that stops being one loses it.
    let token =
        (matches!(kind, Kind::Heartbeat) && !was_heartbeat).then(ever_one_auth::tokens::generate);
    let row = sqlx::query(
        "UPDATE p_observe.uptime_checks
            SET name = $3, kind = $4, target = $5, config = $6, secret_sealed = $7,
                interval_s = $8, timeout_s = $9, failure_threshold = $10, project_id = $11,
                resource_id = $12, enabled = $13, vantages = $15,
                heartbeat_token_hash = CASE WHEN $4 <> 'heartbeat' THEN NULL
                                            ELSE coalesce($14, heartbeat_token_hash) END,
                next_run_at = least(next_run_at, now() + make_interval(secs => $8)),
                updated_at = now()
          WHERE id = $1 AND workspace_id = $2 RETURNING *",
    )
    .bind(&id)
    .bind(access.workspace.to_string())
    .bind(body.name.trim())
    .bind(kind.name())
    .bind(kind.target())
    .bind(kind.config())
    .bind(&sealed)
    .bind(i32::try_from(body.interval_s).unwrap_or(i32::MAX))
    .bind(i32::try_from(body.timeout_s).unwrap_or(i32::MAX))
    .bind(i32::try_from(body.failure_threshold).unwrap_or(i32::MAX))
    .bind(&body.project)
    .bind(&body.resource)
    .bind(body.enabled)
    .bind(token.as_deref().map(ever_one_auth::tokens::hash))
    .bind(serde_json::to_value(&body.vantages).unwrap_or_default())
    .fetch_one(&deps.pool)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            ApiError::conflict(format!("a check named {:?} exists", body.name.trim()))
        }
        e => crate::api(e),
    })?;
    super::run(&deps, access.workspace).await;
    let mut out = view(&row, &deps).map_err(crate::api)?;
    if let Some(token) = token {
        out["heartbeat_token"] = Value::from(token.as_str());
        out["heartbeat_path"] = Value::from(format!("/v1/observe/heartbeat/{token}"));
    }
    Ok(Json(out))
}

async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let access = writer(&deps, &p).await?;
    let before = row(&deps, access.workspace, &id).await?;
    if before.try_get::<bool, _>("auto").map_err(crate::api)? {
        return Err(ApiError::conflict(
            "an automatic check is not deleted: opt its resource out (PUT /v1/observe/uptime/auto/{resource})",
        ));
    }
    let gone =
        sqlx::query("DELETE FROM p_observe.uptime_checks WHERE id = $1 AND workspace_id = $2")
            .bind(&id)
            .bind(access.workspace.to_string())
            .execute(&deps.pool)
            .await
            .map_err(crate::api)?
            .rows_affected();
    if gone == 0 {
        return Err(OneError::not_found("uptime check").into());
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The resources opted out of automatic checks.
async fn auto_list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    let off: Vec<String> = sqlx::query_scalar(
        "SELECT resource_id FROM p_observe.uptime_auto_off WHERE workspace_id = $1
          ORDER BY resource_id",
    )
    .bind(access.workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::api)?;
    Ok(Json(json!({ "opted_out": off })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AutoBody {
    enabled: bool,
}

/// Opts a resource out of automatic checks (deleting its own), or back in (the next sweep makes
/// them again).
async fn auto_set(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(resource): Path<String>,
    Json(body): Json<AutoBody>,
) -> ApiResult<Json<Value>> {
    let access = writer(&deps, &p).await?;
    if !resource.starts_with("res_") || resource.len() > 64 {
        return Err(ApiError::invalid("a resource id is `res_…`"));
    }
    let workspace = access.workspace.to_string();
    if body.enabled {
        sqlx::query(
            "DELETE FROM p_observe.uptime_auto_off WHERE workspace_id = $1 AND resource_id = $2",
        )
        .bind(&workspace)
        .bind(&resource)
        .execute(&deps.pool)
        .await
        .map_err(crate::api)?;
        super::auto::reconcile(&deps, access.workspace).await?;
    } else {
        let mut tx = deps.pool.begin().await.map_err(crate::api)?;
        sqlx::query(
            "INSERT INTO p_observe.uptime_auto_off (workspace_id, resource_id, created_by)
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(&workspace)
        .bind(&resource)
        .bind(p.account().map(|a| a.to_string()))
        .execute(&mut *tx)
        .await
        .map_err(crate::api)?;
        sqlx::query(
            "DELETE FROM p_observe.uptime_checks
              WHERE workspace_id = $1 AND resource_id = $2 AND auto",
        )
        .bind(&workspace)
        .bind(&resource)
        .execute(&mut *tx)
        .await
        .map_err(crate::api)?;
        tx.commit().await.map_err(crate::api)?;
    }
    Ok(Json(
        json!({ "resource": resource, "enabled": body.enabled }),
    ))
}

/// Runs a check now from One's probe role and answers its round; nothing is written.
async fn run_now(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let access = writer(&deps, &p).await?;
    Ok(Json(run_in(&deps, access.workspace, &id).await?))
}

/// Runs check `id` of `workspace` now at its vantage points; nothing is written.
///
/// # Errors
/// `not-found`, `conflict` for a check that no longer reads; the database's failures.
pub(crate) async fn run_in(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Value, OneError> {
    let row = row_in(deps, workspace, id).await?;
    let check = Check::from_row(&row, deps.loopback)
        .ok_or_else(|| OneError::conflict("this check cannot be run"))?;
    let now = OffsetDateTime::now_utc();
    let rounds = super::rounds(&deps.probe(), std::slice::from_ref(&check), now).await;
    let round = rounds
        .first()
        .ok_or_else(|| OneError::internal("no round"))?;
    Ok(round.to_value(now))
}

async fn incidents(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    Ok(Json(incidents_in(&deps, access.workspace, &id).await?))
}

/// Check `id`'s last 100 incidents, newest first.
///
/// # Errors
/// `not-found`; the database's failures.
pub(crate) async fn incidents_in(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Value, OneError> {
    row_in(deps, workspace, id).await?;
    let rows = sqlx::query(
        "SELECT id, started_at, ended_at, cause FROM p_observe.uptime_incidents
          WHERE check_id = $1 AND workspace_id = $2 ORDER BY started_at DESC LIMIT 100",
    )
    .bind(id)
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::pg)?;
    let items = rows
        .iter()
        .map(|r| -> Result<Value, sqlx::Error> {
            Ok(json!({
                "id": r.try_get::<String, _>("id")?,
                "started_at": at(r, "started_at")?,
                "ended_at": at(r, "ended_at")?,
                "cause": r.try_get::<String, _>("cause")?,
            }))
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(crate::pg)?;
    Ok(json!({ "items": items }))
}

/// A heartbeat: the token is the only credential. An unknown token, or a disabled check's, is
/// not found.
async fn heartbeat(State(deps): State<Deps>, Path(token): Path<String>) -> ApiResult<StatusCode> {
    if token.is_empty() || token.len() > 200 {
        return Err(OneError::not_found("heartbeat").into());
    }
    let beat = sqlx::query(
        "UPDATE p_observe.uptime_checks SET last_beat_at = now()
          WHERE heartbeat_token_hash = $1 AND kind = 'heartbeat' AND enabled",
    )
    .bind(ever_one_auth::tokens::hash(&token))
    .execute(&deps.pool)
    .await
    .map_err(crate::api)?
    .rows_affected();
    if beat == 0 {
        return Err(OneError::not_found("heartbeat").into());
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::CheckBody;

    fn body(v: serde_json::Value) -> CheckBody {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_check_body_is_checked() {
        let ok =
            json!({ "name": "shop", "kind": "http", "config": { "url": "https://shop.example/" } });
        assert!(body(ok.clone()).check(false).is_ok());
        assert_eq!(body(ok.clone()).interval_s, 60);
        for (change, why) in [
            (json!({ "name": "" }), "name"),
            (json!({ "interval_s": 10 }), "interval_s"),
            (json!({ "timeout_s": 90 }), "timeout_s"),
            (json!({ "failure_threshold": 0 }), "failure_threshold"),
            (
                json!({ "kind": "tcp", "headers": { "X-A": "b" } }),
                "only an http check",
            ),
            (json!({ "headers": { "Host": "x" } }), "header"),
            (
                json!({ "config": { "url": "https://192.168.0.2/" } }),
                "url",
            ),
        ] {
            let mut v = ok.clone();
            for (k, x) in change.as_object().unwrap() {
                v[k] = x.clone();
            }
            if v["kind"] == "tcp" {
                v["config"] = json!({ "host": "shop.example", "port": 443 });
            }
            let e = body(v).check(false).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
        let beat = body(json!({ "name": "cron", "kind": "heartbeat" }));
        assert!(beat.check(false).is_ok(), "a heartbeat reads nothing");
        let at_node = body(json!({ "name": "cron", "kind": "heartbeat", "vantages": ["tgt_a"] }));
        assert!(at_node.check(false).unwrap_err().contains("`one` only"));
        // From nodes only, a check reaches the workspace's own network.
        let inside = body(json!({
            "name": "db", "kind": "tcp", "vantages": ["tgt_a"],
            "config": { "host": "10.0.0.5", "port": 5432 },
        }));
        assert!(inside.check(false).is_ok());
    }
}
