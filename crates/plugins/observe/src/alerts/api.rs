//! The alerts' REST surface, under `/v1/observe`: rules (`/alerts/rules[/{id}[/test]]`), the
//! alerts (`GET /alerts`, `POST /alerts/{rule}/{labels_hash}/ack`) and silences
//! (`/silences[/{id}]`). Reading needs `observe:read`; everything else `observe:write`.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Json, Router, routing::get, routing::post};
use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_metrics_api::{Matcher, catalogue};
use ever_one_tenancy::Access;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::evaluate::{self, Rule};
use super::rule::{Expr, MAX_RULES, MAX_SECONDS, Scope, Severity};
use crate::Deps;

/// The most silences a workspace keeps at once.
pub(crate) const MAX_SILENCES: i64 = 500;

pub(crate) fn routes() -> Router<Deps> {
    Router::new()
        .route("/alerts", get(alerts))
        .route("/alerts/rules", get(list).post(create))
        .route("/alerts/rules/{id}", get(read).put(update).delete(remove))
        .route("/alerts/rules/{id}/test", post(test))
        .route("/alerts/{rule}/{hash}/ack", post(ack))
        .route("/silences", get(silences).post(silence))
        .route("/silences/{id}", axum::routing::delete(unsilence))
}

async fn reader(deps: &Deps, p: &Principal) -> ApiResult<Access> {
    Ok(Access::require_anywhere(&deps.pool, &deps.tenancy, p, "observe:read").await?)
}

async fn writer(deps: &Deps, p: &Principal) -> ApiResult<Access> {
    Ok(Access::require(&deps.pool, &deps.tenancy, p, "observe:write").await?)
}

fn at(r: &sqlx::postgres::PgRow, c: &str) -> Result<Option<String>, sqlx::Error> {
    Ok(r.try_get::<Option<OffsetDateTime>, _>(c)?
        .and_then(|t| t.format(&Rfc3339).ok()))
}

/// A rule's row, as the API shows it.
fn view(r: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "name": r.try_get::<String, _>("name")?,
        "scope": r.try_get::<Value, _>("scope")?,
        "kind": r.try_get::<String, _>("kind")?,
        "expr": r.try_get::<Value, _>("expr")?,
        "for_s": r.try_get::<i32, _>("for_s")?,
        "resolve_for_s": r.try_get::<i32, _>("resolve_for_s")?,
        "severity": r.try_get::<String, _>("severity")?,
        "labels": r.try_get::<Value, _>("labels")?,
        "summary": r.try_get::<String, _>("summary")?,
        "runbook_url": r.try_get::<Option<String>, _>("runbook_url")?,
        "builtin": r.try_get::<Option<String>, _>("builtin")?,
        "enabled": r.try_get::<bool, _>("enabled")?,
        "updated_at": at(r, "updated_at")?,
    }))
}

const fn five_minutes() -> u32 {
    300
}

const fn a_minute() -> u32 {
    60
}

const fn yes() -> bool {
    true
}

/// A rule to create, or a rule's new definition.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleBody {
    name: String,
    #[serde(default)]
    scope: Scope,
    kind: String,
    expr: Value,
    #[serde(default = "five_minutes")]
    for_s: u32,
    #[serde(default = "a_minute")]
    resolve_for_s: u32,
    severity: Severity,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    runbook_url: Option<String>,
    #[serde(default = "yes")]
    enabled: bool,
}

/// A body checked: its expression, and the columns it is written as.
struct Checked {
    expr: Expr,
    summary: String,
}

fn label_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

impl RuleBody {
    fn check(&self) -> Result<Checked, String> {
        let name = self.name.trim();
        if name.is_empty() || name.len() > 100 {
            return Err("a rule's name is 1 to 100 characters".into());
        }
        if self.for_s > MAX_SECONDS || self.resolve_for_s > MAX_SECONDS {
            return Err("`for_s` and `resolve_for_s` are at most 86400".into());
        }
        if self.labels.len() > 10
            || self
                .labels
                .iter()
                .any(|(k, v)| !label_name(k) || v.len() > 200)
        {
            return Err("at most 10 labels, named a-z, 0-9 and _, values up to 200".into());
        }
        if let Some(label) = self
            .scope
            .labels
            .keys()
            .find(|l| !catalogue::LABELS.contains(&l.as_str()))
        {
            return Err(format!("`{label}` is not a label"));
        }
        let summary = self.summary.as_deref().unwrap_or(name).trim().to_owned();
        if summary.is_empty() || summary.len() > 500 {
            return Err("a summary is 1 to 500 characters".into());
        }
        if let Some(url) = &self.runbook_url
            && (url.len() > 500 || !(url.starts_with("https://") || url.starts_with("http://")))
        {
            return Err("a runbook is an http(s) address up to 500 characters".into());
        }
        let expr = Expr::parse(&self.kind, self.expr.clone())?;
        if matches!(expr, Expr::Log(_)) && !self.scope.labels.is_empty() {
            return Err(
                "a log rule's scope names a project, environment, resource, node or \
                 target; lines have no other labels"
                    .into(),
            );
        }
        if matches!(expr, Expr::Uptime(_))
            && (!self.scope.labels.is_empty()
                || self.scope.environment.is_some()
                || self.scope.node.is_some()
                || self.scope.target.is_some())
        {
            return Err(
                "an uptime rule's scope names a project or a resource; checks have nothing else"
                    .into(),
            );
        }
        Ok(Checked { expr, summary })
    }
}

/// Makes the default rules of `workspace` that it does not have, then lists its rules.
async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    Ok(Json(rules_in(&deps, access.workspace).await?))
}

/// `workspace`'s rules, the default ones made first (the REST route's and the action's).
///
/// # Errors
/// The database's failures.
pub(crate) async fn rules_in(deps: &Deps, workspace: WorkspaceId) -> Result<Value, OneError> {
    super::defaults(&deps.pool, workspace).await?;
    let rows = sqlx::query(
        "SELECT * FROM p_observe.alert_rules WHERE workspace_id = $1 ORDER BY builtin NULLS LAST, name",
    )
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::pg)?;
    let items = rows
        .iter()
        .map(view)
        .collect::<Result<Vec<_>, _>>()
        .map_err(crate::pg)?;
    Ok(json!({ "items": items }))
}

/// A `log` rule's search, checked by the counter against the workspace's stored lines (its
/// grammar, and words only where bodies are kept).
async fn check_search(deps: &Deps, workspace: WorkspaceId, expr: &Expr) -> ApiResult<()> {
    if let Expr::Log(e) = expr {
        deps.log_counts.check(workspace, &e.q).await?;
    }
    Ok(())
}

async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<RuleBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let access = writer(&deps, &p).await?;
    let checked = body.check().map_err(ApiError::invalid)?;
    check_search(&deps, access.workspace, &checked.expr).await?;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_observe.alert_rules WHERE workspace_id = $1")
            .bind(access.workspace.to_string())
            .fetch_one(&deps.pool)
            .await
            .map_err(crate::api)?;
    if count >= MAX_RULES {
        return Err(ApiError::conflict(format!(
            "a workspace keeps at most {MAX_RULES} alert rules"
        )));
    }
    let id = format!("alr_{}", ulid::Ulid::new().to_string().to_lowercase());
    let row = sqlx::query(
        "INSERT INTO p_observe.alert_rules (id, workspace_id, name, scope, kind, expr, for_s,
                resolve_for_s, severity, labels, summary, runbook_url, enabled, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT (workspace_id, name) DO NOTHING RETURNING *",
    )
    .bind(&id)
    .bind(access.workspace.to_string())
    .bind(body.name.trim())
    .bind(serde_json::to_value(&body.scope).unwrap_or_default())
    .bind(checked.expr.kind())
    .bind(checked.expr.to_value())
    .bind(i32::try_from(body.for_s).unwrap_or(i32::MAX))
    .bind(i32::try_from(body.resolve_for_s).unwrap_or(i32::MAX))
    .bind(body.severity.as_str())
    .bind(serde_json::to_value(&body.labels).unwrap_or_default())
    .bind(&checked.summary)
    .bind(&body.runbook_url)
    .bind(body.enabled)
    .bind(p.account().map(|a| a.to_string()))
    .fetch_optional(&deps.pool)
    .await
    .map_err(crate::api)?
    .ok_or_else(|| ApiError::conflict(format!("a rule named {:?} exists", body.name.trim())))?;
    super::run(&deps, access.workspace).await;
    Ok((StatusCode::CREATED, Json(view(&row).map_err(crate::api)?)))
}

async fn row(deps: &Deps, workspace: WorkspaceId, id: &str) -> ApiResult<sqlx::postgres::PgRow> {
    sqlx::query("SELECT * FROM p_observe.alert_rules WHERE id = $1 AND workspace_id = $2")
        .bind(id)
        .bind(workspace.to_string())
        .fetch_optional(&deps.pool)
        .await
        .map_err(crate::api)?
        .ok_or_else(|| OneError::not_found("alert rule").into())
}

async fn read(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    let row = row(&deps, access.workspace, &id).await?;
    Ok(Json(view(&row).map_err(crate::api)?))
}

/// Appends `events` in `tx`.
async fn append(tx: &mut sqlx::PgConnection, events: &[PendingEvent]) -> ApiResult<()> {
    Ok(append_in(tx, events).await?)
}

async fn append_in(tx: &mut sqlx::PgConnection, events: &[PendingEvent]) -> Result<(), OneError> {
    for e in events {
        ever_one_db::OutboxWriter::append(tx, e)
            .await
            .map_err(OneError::from)?;
    }
    Ok(())
}

/// Replaces a rule's definition. A rule that is disabled, or reads differently, ends its
/// alerts first (a firing one that was told is told resolved); a default rule stays one.
async fn update(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<RuleBody>,
) -> ApiResult<Json<Value>> {
    let access = writer(&deps, &p).await?;
    let checked = body.check().map_err(ApiError::invalid)?;
    check_search(&deps, access.workspace, &checked.expr).await?;
    let before = row(&deps, access.workspace, &id).await?;
    let mut tx = deps.pool.begin().await.map_err(crate::api)?;
    let reads_differently = before.try_get::<String, _>("kind").ok().as_deref()
        != Some(checked.expr.kind())
        || before.try_get::<Value, _>("expr").ok() != Some(checked.expr.to_value())
        || before.try_get::<Value, _>("scope").ok()
            != Some(serde_json::to_value(&body.scope).unwrap_or_default());
    if (!body.enabled || reads_differently)
        && let Some(old) = Rule::from_row(&before)
    {
        let events = evaluate::close(&mut tx, &old, access.workspace).await?;
        append(&mut tx, &events).await?;
    }
    let row = sqlx::query(
        "UPDATE p_observe.alert_rules SET name = $3, scope = $4, kind = $5, expr = $6, for_s = $7,
                resolve_for_s = $8, severity = $9, labels = $10, summary = $11, runbook_url = $12,
                enabled = $13, updated_at = now()
          WHERE id = $1 AND workspace_id = $2 RETURNING *",
    )
    .bind(&id)
    .bind(access.workspace.to_string())
    .bind(body.name.trim())
    .bind(serde_json::to_value(&body.scope).unwrap_or_default())
    .bind(checked.expr.kind())
    .bind(checked.expr.to_value())
    .bind(i32::try_from(body.for_s).unwrap_or(i32::MAX))
    .bind(i32::try_from(body.resolve_for_s).unwrap_or(i32::MAX))
    .bind(body.severity.as_str())
    .bind(serde_json::to_value(&body.labels).unwrap_or_default())
    .bind(&checked.summary)
    .bind(&body.runbook_url)
    .bind(body.enabled)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            ApiError::conflict(format!("a rule named {:?} exists", body.name.trim()))
        }
        e => crate::api(e),
    })?;
    tx.commit().await.map_err(crate::api)?;
    super::run(&deps, access.workspace).await;
    Ok(Json(view(&row).map_err(crate::api)?))
}

/// Deletes a rule (a default rule is disabled instead, so it is not made again).
async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let access = writer(&deps, &p).await?;
    let before = row(&deps, access.workspace, &id).await?;
    if before
        .try_get::<Option<String>, _>("builtin")
        .map_err(crate::api)?
        .is_some()
    {
        return Err(ApiError::conflict(
            "a default rule is disabled, not deleted",
        ));
    }
    let mut tx = deps.pool.begin().await.map_err(crate::api)?;
    if let Some(old) = Rule::from_row(&before) {
        let events = evaluate::close(&mut tx, &old, access.workspace).await?;
        append(&mut tx, &events).await?;
    }
    sqlx::query("DELETE FROM p_observe.alert_rules WHERE id = $1 AND workspace_id = $2")
        .bind(&id)
        .bind(access.workspace.to_string())
        .execute(&mut *tx)
        .await
        .map_err(crate::api)?;
    tx.commit().await.map_err(crate::api)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Each group's value now and whether the condition holds, without changing any state.
async fn test(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let access = writer(&deps, &p).await?;
    let row = row(&deps, access.workspace, &id).await?;
    let rule =
        Rule::from_row(&row).ok_or_else(|| ApiError::conflict("this rule cannot be evaluated"))?;
    let store = deps
        .stores
        .get()
        .ok_or_else(|| ApiError::conflict("no metrics store is installed"))?;
    let groups = evaluate::test(
        (store.as_ref(), &deps.log_counts, &deps.pool),
        access.workspace,
        &rule,
        OffsetDateTime::now_utc(),
    )
    .await?;
    Ok(Json(json!({ "groups": groups })))
}

/// The alerts that are not inactive, newest first (resolved ones for a day).
async fn alerts(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    Ok(Json(alerts_in(&deps, access.workspace).await?))
}

/// `workspace`'s alerts that are not inactive, newest first (the REST route's and the action's).
///
/// # Errors
/// The database's failures.
pub(crate) async fn alerts_in(deps: &Deps, workspace: WorkspaceId) -> Result<Value, OneError> {
    let rows = sqlx::query(
        "SELECT s.rule_id, s.labels_hash, s.labels, s.state, s.since, s.value, s.acked_by, s.acked_at,
                r.name, r.severity, r.summary
           FROM p_observe.alert_states s JOIN p_observe.alert_rules r ON r.id = s.rule_id
          WHERE r.workspace_id = $1 AND s.state <> 'inactive'
            AND (s.state <> 'resolved' OR s.since > now() - interval '1 day')
          ORDER BY s.since DESC LIMIT 500",
    )
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::pg)?;
    let items = rows
        .iter()
        .map(|r| -> Result<Value, sqlx::Error> {
            Ok(json!({
                "rule_id": r.try_get::<String, _>("rule_id")?,
                "rule": r.try_get::<String, _>("name")?,
                "severity": r.try_get::<String, _>("severity")?,
                "labels_hash": r.try_get::<String, _>("labels_hash")?,
                "labels": r.try_get::<Value, _>("labels")?,
                "state": r.try_get::<String, _>("state")?,
                "since": at(r, "since")?,
                "value": r.try_get::<Option<f64>, _>("value")?,
                "acked_by": r.try_get::<Option<String>, _>("acked_by")?,
                "acked_at": at(r, "acked_at")?,
            }))
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(crate::pg)?;
    Ok(json!({ "items": items }))
}

/// Acknowledges a firing alert with H17's `notify.acknowledged` (keyed like `alert.firing`, by
/// rule and label hash): H17 holds its repeats until it resolves.
async fn ack(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((rule, hash)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let access = writer(&deps, &p).await?;
    ack_in(&deps, access.workspace, &p, &rule, &hash).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Acknowledges the firing alert `rule`/`hash` of `workspace` as `p` (the REST route's and the action's).
///
/// # Errors
/// `conflict` when it is not firing; the database's failures.
pub(crate) async fn ack_in(
    deps: &Deps,
    workspace: WorkspaceId,
    p: &Principal,
    rule: &str,
    hash: &str,
) -> Result<(), OneError> {
    let by = p.account().map(|a| a.to_string());
    let mut tx = deps.pool.begin().await.map_err(crate::pg)?;
    let acked = sqlx::query(
        "UPDATE p_observe.alert_states s SET acked_by = $4, acked_at = now()
           FROM p_observe.alert_rules r
          WHERE s.rule_id = r.id AND r.workspace_id = $1 AND s.rule_id = $2 AND s.labels_hash = $3
            AND s.state IN ('firing', 'flapping')
          RETURNING r.name",
    )
    .bind(workspace.to_string())
    .bind(rule)
    .bind(hash)
    .bind(&by)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::pg)?;
    let Some(acked) = acked else {
        return Err(OneError::conflict("only a firing alert is acknowledged"));
    };
    let name: String = acked.try_get("name").map_err(crate::pg)?;
    append_in(
        &mut tx,
        &[PendingEvent::new(
            format!("observe:{workspace}"),
            ever_one_notify_api::ACKNOWLEDGED_EVENT,
            json!({
                "workspace_id": workspace.to_string(),
                "event_type": "alert.firing",
                "rule_id": rule,
                "rule": name,
                "labels_hash": hash,
                "acked_by": by,
            }),
        )],
    )
    .await?;
    tx.commit().await.map_err(crate::pg)?;
    Ok(())
}

/// A silence to create.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SilenceBody {
    matchers: Vec<Matcher>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    starts_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    ends_at: OffsetDateTime,
    reason: String,
}

async fn silences(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let access = reader(&deps, &p).await?;
    let rows = sqlx::query(
        "SELECT * FROM p_observe.silences WHERE workspace_id = $1 AND ends_at > now()
          ORDER BY starts_at",
    )
    .bind(access.workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::api)?;
    let items = rows
        .iter()
        .map(silence_view)
        .collect::<Result<Vec<_>, _>>()
        .map_err(crate::api)?;
    Ok(Json(json!({ "items": items })))
}

fn silence_view(r: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "matchers": r.try_get::<Value, _>("matchers")?,
        "starts_at": at(r, "starts_at")?,
        "ends_at": at(r, "ends_at")?,
        "reason": r.try_get::<String, _>("reason")?,
        "created_by": r.try_get::<Option<String>, _>("created_by")?,
    }))
}

async fn silence(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<SilenceBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let access = writer(&deps, &p).await?;
    let now = OffsetDateTime::now_utc();
    let starts = body.starts_at.unwrap_or(now);
    let reason = body.reason.trim();
    if body.matchers.is_empty() || body.matchers.len() > 20 {
        return Err(ApiError::invalid("a silence has 1 to 20 matchers"));
    }
    if body
        .matchers
        .iter()
        .any(|m| m.label.is_empty() || m.value.len() > 200)
    {
        return Err(ApiError::invalid(
            "a matcher names a label, its value up to 200 characters",
        ));
    }
    if body.ends_at <= starts
        || body.ends_at <= now
        || body.ends_at - now > time::Duration::days(366)
    {
        return Err(ApiError::invalid(
            "a silence ends after it starts, in the coming year",
        ));
    }
    if reason.is_empty() || reason.len() > 500 {
        return Err(ApiError::invalid("a reason is 1 to 500 characters"));
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_observe.silences WHERE workspace_id = $1 AND ends_at > now()",
    )
    .bind(access.workspace.to_string())
    .fetch_one(&deps.pool)
    .await
    .map_err(crate::api)?;
    if count >= MAX_SILENCES {
        return Err(ApiError::conflict(format!(
            "a workspace keeps at most {MAX_SILENCES} silences"
        )));
    }
    let row = sqlx::query(
        "INSERT INTO p_observe.silences (id, workspace_id, matchers, starts_at, ends_at, reason, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
    )
    .bind(format!("sil_{}", ulid::Ulid::new().to_string().to_lowercase()))
    .bind(access.workspace.to_string())
    .bind(serde_json::to_value(&body.matchers).unwrap_or_default())
    .bind(starts)
    .bind(body.ends_at)
    .bind(reason)
    .bind(p.account().map(|a| a.to_string()))
    .fetch_one(&deps.pool)
    .await
    .map_err(crate::api)?;
    Ok((
        StatusCode::CREATED,
        Json(silence_view(&row).map_err(crate::api)?),
    ))
}

async fn unsilence(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let access = writer(&deps, &p).await?;
    let gone = sqlx::query("DELETE FROM p_observe.silences WHERE id = $1 AND workspace_id = $2")
        .bind(&id)
        .bind(access.workspace.to_string())
        .execute(&deps.pool)
        .await
        .map_err(crate::api)?
        .rows_affected();
    if gone == 0 {
        return Err(OneError::not_found("silence").into());
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::RuleBody;

    fn body(v: serde_json::Value) -> RuleBody {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_rule_body_is_checked() {
        let ok = json!({
            "name": "CPU", "kind": "metric", "severity": "warning",
            "expr": { "series": "proc_cpu_percent", "op": ">", "threshold": 80 }
        });
        let checked = body(ok.clone()).check().unwrap();
        assert_eq!(checked.summary, "CPU");
        assert_eq!(body(ok.clone()).for_s, 300);
        for (change, why) in [
            (json!({ "name": "" }), "name"),
            (json!({ "for_s": 90_000 }), "at most 86400"),
            (json!({ "labels": { "Team": "x" } }), "labels"),
            (
                json!({ "scope": { "labels": { "colour": "red" } } }),
                "not a label",
            ),
            (json!({ "runbook_url": "ftp://x" }), "runbook"),
            (json!({ "kind": "log", "expr": {} }), "missing field"),
            (
                json!({
                    "kind": "log",
                    "scope": { "labels": { "mount": "/" } },
                    "expr": { "q": "level:error", "op": ">", "threshold": 1 }
                }),
                "a log rule's scope",
            ),
            (
                json!({ "kind": "uptime", "scope": { "node": "srv_1" }, "expr": {} }),
                "an uptime rule's scope",
            ),
        ] {
            let mut v = ok.clone();
            for (k, x) in change.as_object().unwrap() {
                v[k] = x.clone();
            }
            let e = body(v).check().err().unwrap();
            assert!(e.contains(why), "{e}");
        }
    }
}
