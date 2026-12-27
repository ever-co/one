//! `GET /v1/observe/events` and the action `observe.events.list` (spec 037 / H16 decision 31):
//! a workspace's timeline, newest first, keyset by `(occurred_at, id)` (`before` is the last
//! page's `next`), at most [`MAX_PAGE`] a page, filtered by `resource`, `project`,
//! `environment`, `node`, `kind` (an event type, or a prefix ending in `.` such as
//! `deployment.`), `severity`, `since` and `until`. Reading needs `observe:read` anywhere in the
//! workspace. Charts draw deploys from it as markers.

use axum::extract::{Query, State};
use axum::{Json, Router, routing::get};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_tenancy::Access;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::Deps;

/// The most events a page holds.
pub(crate) const MAX_PAGE: i64 = 200;

pub(crate) fn routes() -> Router<Deps> {
    Router::new().route("/events", get(list))
}

/// What a page of the timeline asks for (the REST query and the action's input).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ask {
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    environment: Option<String>,
    #[serde(default)]
    node: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    before: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

fn moment(name: &str, value: Option<&str>) -> Result<Option<OffsetDateTime>, OneError> {
    value
        .map(|v| {
            OffsetDateTime::parse(v, &Rfc3339)
                .map_err(|_| OneError::invalid(format!("invalid-{name}: an RFC 3339 time")))
        })
        .transpose()
}

/// A page's cursor: `<occurred_at unix nanos>_<id>`.
fn cursor(at: OffsetDateTime, id: &str) -> String {
    format!("{}_{id}", at.unix_timestamp_nanos())
}

fn read_cursor(text: &str) -> Result<(OffsetDateTime, String), OneError> {
    let bad = || OneError::invalid("invalid-before: a cursor from a page");
    let (at, id) = text.split_once('_').ok_or_else(bad)?;
    let at = OffsetDateTime::from_unix_timestamp_nanos(at.parse().map_err(|_| bad())?)
        .map_err(|_| bad())?;
    if !id.starts_with("evt_") {
        return Err(bad());
    }
    Ok((at, id.to_owned()))
}

/// The `kind` filter as a `LIKE` pattern: an exact type, or a prefix ending in `.`.
fn kind_pattern(kind: &str) -> Result<String, OneError> {
    let ok = !kind.is_empty()
        && kind.len() <= 64
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_');
    if !ok {
        return Err(OneError::invalid(
            "invalid-kind: an event type or a prefix like `deployment.`",
        ));
    }
    let escaped = kind.replace('_', "\\_");
    Ok(if kind.ends_with('.') {
        format!("{escaped}%")
    } else {
        escaped
    })
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(ask): Query<Ask>,
) -> ApiResult<Json<Value>> {
    let access = Access::require_anywhere(&deps.pool, &deps.tenancy, &p, "observe:read").await?;
    Ok(Json(page(&deps, access.workspace, ask).await?))
}

/// A page of `workspace`'s timeline (the REST route's and the action's).
///
/// # Errors
/// A bad filter or cursor; the database's failures.
pub(crate) async fn page(deps: &Deps, workspace: WorkspaceId, ask: Ask) -> Result<Value, OneError> {
    if let Some(s) = ask.severity.as_deref()
        && !matches!(s, "info" | "success" | "warning" | "critical")
    {
        return Err(OneError::invalid(
            "invalid-severity: info, success, warning or critical",
        ));
    }
    let kind = ask.kind.as_deref().map(kind_pattern).transpose()?;
    let since = moment("since", ask.since.as_deref())?;
    let until = moment("until", ask.until.as_deref())?;
    let before = ask.before.as_deref().map(read_cursor).transpose()?;
    let limit = ask.limit.unwrap_or(50).clamp(1, MAX_PAGE);
    let rows = sqlx::query(
        "SELECT id, occurred_at, kind, severity, title, detail, actor, source, audit_id,
                project_id, environment_id, resource_id, node_id
           FROM p_observe.events
          WHERE workspace_id = $1
            AND ($2::text IS NULL OR resource_id = $2)
            AND ($3::text IS NULL OR project_id = $3)
            AND ($4::text IS NULL OR environment_id = $4)
            AND ($5::text IS NULL OR node_id = $5)
            AND ($6::text IS NULL OR kind LIKE $6)
            AND ($7::text IS NULL OR severity = $7)
            AND ($8::timestamptz IS NULL OR occurred_at >= $8)
            AND ($9::timestamptz IS NULL OR occurred_at < $9)
            AND ($10::timestamptz IS NULL OR (occurred_at, id) < ($10, $11))
          ORDER BY occurred_at DESC, id DESC
          LIMIT $12",
    )
    .bind(workspace.to_string())
    .bind(&ask.resource)
    .bind(&ask.project)
    .bind(&ask.environment)
    .bind(&ask.node)
    .bind(&kind)
    .bind(&ask.severity)
    .bind(since)
    .bind(until)
    .bind(before.as_ref().map(|(at, _)| *at))
    .bind(before.as_ref().map(|(_, id)| id.as_str()))
    .bind(limit)
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::pg)?;
    let mut items = Vec::with_capacity(rows.len());
    let mut next = None;
    for r in &rows {
        let id: String = r.try_get("id").map_err(crate::pg)?;
        let at: OffsetDateTime = r.try_get("occurred_at").map_err(crate::pg)?;
        next = Some(cursor(at, &id));
        items.push(json!({
            "id": id,
            "occurred_at": at.format(&Rfc3339).unwrap_or_default(),
            "kind": r.try_get::<String, _>("kind").map_err(crate::pg)?,
            "severity": r.try_get::<String, _>("severity").map_err(crate::pg)?,
            "title": r.try_get::<String, _>("title").map_err(crate::pg)?,
            "detail": r.try_get::<Value, _>("detail").map_err(crate::pg)?,
            "actor": r.try_get::<Option<String>, _>("actor").map_err(crate::pg)?,
            "audit_id": r.try_get::<Option<String>, _>("audit_id").map_err(crate::pg)?,
            "source": r.try_get::<String, _>("source").map_err(crate::pg)?,
            "project": r.try_get::<Option<String>, _>("project_id").map_err(crate::pg)?,
            "environment": r.try_get::<Option<String>, _>("environment_id").map_err(crate::pg)?,
            "resource": r.try_get::<Option<String>, _>("resource_id").map_err(crate::pg)?,
            "node": r.try_get::<Option<String>, _>("node_id").map_err(crate::pg)?,
        }));
    }
    let full = i64::try_from(items.len()).unwrap_or(i64::MAX) == limit;
    Ok(json!({
        "items": items,
        "next": if full { next } else { None },
    }))
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::{cursor, kind_pattern, read_cursor};

    #[test]
    fn a_cursor_reads_back_and_a_kind_is_a_type_or_a_prefix() {
        let at = datetime!(2026-12-01 10:00:00.123456789 UTC);
        let c = cursor(at, "evt_01abc");
        assert_eq!(read_cursor(&c).unwrap(), (at, "evt_01abc".to_owned()));
        assert!(read_cursor("nonsense").is_err());
        assert!(read_cursor("12_dep_1").is_err());
        assert_eq!(kind_pattern("deployment.").unwrap(), "deployment.%");
        assert_eq!(kind_pattern("uptime.down").unwrap(), "uptime.down");
        assert_eq!(kind_pattern("job.run_x").unwrap(), "job.run\\_x");
        for bad in ["", "Deploy%", "a b"] {
            assert!(kind_pattern(bad).is_err(), "{bad}");
        }
    }
}
