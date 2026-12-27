//! The audit log's reads (spec 044 / H23 decisions 23 and 24):
//! `GET /v1/teams/{team}/audit` and the `audit.list` action, through one function; and the export,
//! `GET /v1/teams/{team}/audit/export` and the `audit.export` action.
//!
//! Filters: `actor` (an account id, or `system`), `action` (a prefix), `project`, `environment`,
//! `resource`, `source`, `from` and `to` (RFC 3339; `to` excluded). Pages of at most 100 by id:
//! `before` (newest first, the default) or `after` (oldest first, which is how the console tails
//! the log). Who holds `audit:read` in the team's role reads every row; who holds it only
//! through role bindings (`view-sensitive` on a project, say) reads the rows of what those
//! bindings reach, and never a row without a scope.
//!
//! An export (`audit:export`, a team role's) streams every row the filters cover, oldest
//! first, as JSON lines (each line a row exactly as the log reads it back) or CSV, at most 30 an
//! hour for each caller in each team, each audited as `audit.exported` with its filters.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use ever_one_audit::{Entry, RECORDED_COLUMNS, Recorded, SOURCES};
use ever_one_core::{Authorizer as _, OneError, Principal, WorkspaceId};
use ever_one_db::PgPool;
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_plugin_api::actions::Scoping;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::conditions::{Columns, SqlValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::{Deps, db, pg, team_id};

/// The core token that reads the log.
const READ: &str = "audit:read";

/// The core token that exports it (decision 29).
const EXPORT: &str = "audit:export";

/// The longest page, and the default.
pub(crate) const PAGE: i64 = 100;

/// Rows an export reads at a time.
const EXPORT_PAGE: i64 = 500;

/// The most rows one `audit.export` call answers, and the default: an action's answer is held in
/// memory, so a longer export continues with `after` (or streams over REST).
const ACTION_ROWS: i64 = 1_000;

/// Exports one caller may start in one team in an hour (decision 24).
const EXPORTS_PER_HOUR: i32 = 30;

/// The log's filters, as the route's query and the action's input name them.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Filter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) limit: Option<i64>,
}

/// A value bound to the query, in placeholder order.
#[derive(Debug, Clone)]
enum Bind {
    Text(String),
    Texts(Vec<String>),
    Time(OffsetDateTime),
}

/// An id-like filter value: an id or a name, never a pattern.
fn plain(field: &str, value: &str) -> ApiResult<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 100
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        return Err(ApiError::invalid(format!(
            "`{field}` is an id of letters, digits and `_ - . :`, up to 100"
        )));
    }
    Ok(value.to_owned())
}

fn time_of(field: &str, value: &str) -> ApiResult<OffsetDateTime> {
    OffsetDateTime::parse(value.trim(), &Rfc3339)
        .map_err(|_| ApiError::invalid(format!("`{field}` is an RFC 3339 time")))
}

/// The filters as SQL after `workspace_id = $1`, and their binds (from `$2`).
fn clauses(filter: &Filter) -> ApiResult<(Vec<String>, Vec<Bind>)> {
    let mut sql = Vec::new();
    let mut binds = Vec::new();
    let next = |binds: &mut Vec<Bind>, bind: Bind| {
        binds.push(bind);
        format!("${}", binds.len() + 1)
    };
    if let Some(actor) = &filter.actor {
        let actor = plain("actor", actor)?;
        if actor == "system" {
            sql.push("actor->>'kind' = 'system'".to_owned());
        } else {
            let n = next(&mut binds, Bind::Text(actor));
            sql.push(format!(
                "(actor->>'account' = {n} OR actor->>'on_behalf_of' = {n})"
            ));
        }
    }
    if let Some(action) = &filter.action {
        let action = plain("action", action)?;
        let n = next(&mut binds, Bind::Text(action));
        sql.push(format!("left(action, length({n})) = {n}"));
    }
    for (field, column, value) in [
        ("project", "project_id", &filter.project),
        ("environment", "environment_id", &filter.environment),
        ("resource", "resource_id", &filter.resource),
    ] {
        if let Some(value) = value {
            let n = next(&mut binds, Bind::Text(plain(field, value)?));
            sql.push(format!("{column} = {n}"));
        }
    }
    if let Some(source) = &filter.source {
        if !SOURCES.contains(&source.as_str()) {
            return Err(ApiError::invalid(format!(
                "`source` is one of {}",
                SOURCES.join(", ")
            )));
        }
        let n = next(&mut binds, Bind::Text(source.clone()));
        sql.push(format!("source = {n}"));
    }
    let from = filter
        .from
        .as_deref()
        .map(|v| time_of("from", v))
        .transpose()?;
    let to = filter.to.as_deref().map(|v| time_of("to", v)).transpose()?;
    if let (Some(from), Some(to)) = (from, to)
        && from >= to
    {
        return Err(ApiError::invalid("`from` is before `to`"));
    }
    if let Some(from) = from {
        let n = next(&mut binds, Bind::Time(from));
        sql.push(format!("at >= {n}"));
    }
    if let Some(to) = to {
        let n = next(&mut binds, Bind::Time(to));
        sql.push(format!("at < {n}"));
    }
    match (&filter.before, &filter.after) {
        (Some(_), Some(_)) => {
            return Err(ApiError::invalid("give `before` or `after`, not both"));
        }
        (Some(before), None) => {
            let n = next(&mut binds, Bind::Text(plain("before", before)?));
            sql.push(format!("id < {n}"));
        }
        (None, Some(after)) => {
            let n = next(&mut binds, Bind::Text(plain("after", after)?));
            sql.push(format!("id > {n}"));
        }
        (None, None) => {}
    }
    Ok((sql, binds))
}

/// The rows `principal` may read with `permission` that `filter` covers: SQL after
/// `workspace_id = $1`, and its binds (from `$2`). Answers 403 (or 404 outside the team) without
/// the permission anywhere.
async fn selection(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    filter: &Filter,
    permission: &str,
) -> ApiResult<(Vec<String>, Vec<Bind>)> {
    let (mut sql, mut binds) = clauses(filter)?;
    deps.tenancy
        .authorize_anywhere(principal, workspace, permission)
        .await?;
    let reach = deps
        .tenancy
        .visible(principal, workspace, permission)
        .await?;
    let (scope, scope_binds) = reach.sql_clause(
        &Columns {
            project: "project_id",
            environment: Some("environment_id"),
            resource: Some("resource_id"),
            ..Columns::default()
        },
        binds.len() + 2,
    );
    sql.push(scope);
    binds.extend(scope_binds.into_iter().map(|value| match value {
        SqlValue::Text(t) => Bind::Text(t),
        SqlValue::Texts(t) => Bind::Texts(t),
    }));
    Ok((sql, binds))
}

/// Up to `limit` rows of the team's log that `sql` selects, ordered by id (`order`), after the id
/// `after` when given.
async fn fetch(
    pool: &PgPool,
    workspace: WorkspaceId,
    (sql, binds): (&[String], &[Bind]),
    after: Option<&str>,
    order: &str,
    limit: i64,
) -> ApiResult<Vec<Recorded>> {
    let mut sql = sql.to_vec();
    let mut binds = binds.to_vec();
    if let Some(after) = after {
        binds.push(Bind::Text(after.to_owned()));
        sql.push(format!("id > ${}", binds.len() + 1));
    }
    let text = format!(
        "SELECT {RECORDED_COLUMNS} FROM one_audit WHERE workspace_id = $1 AND {}
          ORDER BY id {order} LIMIT ${}",
        sql.join(" AND "),
        binds.len() + 2
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(text)).bind(workspace.to_string());
    for bind in binds {
        query = match bind {
            Bind::Text(t) => query.bind(t),
            Bind::Texts(t) => query.bind(t),
            Bind::Time(t) => query.bind(t),
        };
    }
    let mut conn = pool.acquire().await.map_err(pg)?;
    let rows = query.bind(limit).fetch_all(&mut *conn).await.map_err(pg)?;
    rows.iter()
        .map(|row| ever_one_audit::recorded(row).map_err(db))
        .collect()
}

/// One page of the team's log that `principal` may read.
pub(crate) async fn read_in(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    filter: &Filter,
) -> ApiResult<Vec<Recorded>> {
    let limit = filter.limit.unwrap_or(PAGE);
    if !(1..=PAGE).contains(&limit) {
        return Err(ApiError::invalid(format!("`limit` is 1 to {PAGE}")));
    }
    let (sql, binds) = selection(deps, principal, workspace, filter, READ).await?;
    let order = if filter.after.is_some() {
        "ASC"
    } else {
        "DESC"
    };
    fetch(&deps.pool, workspace, (&sql, &binds), None, order, limit).await
}

/// `GET /v1/teams/{team}/audit`.
pub(crate) async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Vec<Recorded>>> {
    let workspace = team_id(&deps, &principal, &team).await?;
    Ok(Json(read_in(&deps, &principal, workspace, &filter).await?))
}

// ── export ──────────────────────────────────────────────────────────────────

/// An export's format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    /// One JSON object per line, each a row as the log reads it back.
    Jsonl,
    /// A header line, then one line per row; `actor`, `undo` and `data` hold JSON.
    Csv,
}

impl Format {
    fn parse(raw: Option<&str>) -> ApiResult<Self> {
        match raw.unwrap_or("jsonl") {
            "jsonl" => Ok(Self::Jsonl),
            "csv" => Ok(Self::Csv),
            _ => Err(ApiError::invalid("`format` is `jsonl` or `csv`")),
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::Csv => "csv",
        }
    }

    const fn content_type(self) -> &'static str {
        match self {
            Self::Jsonl => "application/x-ndjson",
            Self::Csv => "text/csv; charset=utf-8",
        }
    }
}

/// What an export takes: the log's filters, `after` (to resume) and a format. The REST stream has
/// no page size; the action's `limit` is 1 to [`ACTION_ROWS`].
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExportQuery {
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    environment: Option<String>,
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

impl ExportQuery {
    fn split(self) -> ApiResult<(Format, Filter, Option<i64>)> {
        let format = Format::parse(self.format.as_deref())?;
        let filter = Filter {
            actor: self.actor,
            action: self.action,
            project: self.project,
            environment: self.environment,
            resource: self.resource,
            source: self.source,
            from: self.from,
            to: self.to,
            before: None,
            after: self.after,
            limit: None,
        };
        Ok((format, filter, self.limit))
    }
}

/// Starts an export: `audit:export` (403, or 404 outside the team, without it), within the
/// caller's hourly budget in this team (429 past it), audited as `audit.exported` with its
/// format and filters. Answers the rows it covers, as [`selection`] does.
async fn start_export(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    format: Format,
    filter: &Filter,
) -> ApiResult<(Vec<String>, Vec<Bind>)> {
    let selected = selection(deps, principal, workspace, filter, EXPORT).await?;
    let caller = principal
        .account()
        .map_or_else(|| "unknown".to_owned(), |a| a.to_string());
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let within = ever_one_auth::rate::hit_sliding(
        &mut tx,
        &format!("audit_export:{workspace}:{caller}"),
        3_600,
        EXPORTS_PER_HOUR,
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(db)?;
    if !within {
        // The refused hit still counts: the caller is over the budget either way.
        tx.commit().await.map_err(pg)?;
        return Err(ApiError::too_many(format!(
            "at most {EXPORTS_PER_HOUR} audit exports an hour; try again later"
        )));
    }
    ever_one_audit::record(
        &mut tx,
        &Entry::new(principal, "audit.exported")
            .in_workspace(workspace)
            .data(json!({ "format": format.name(), "filter": filter })),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok(selected)
}

/// The CSV columns, in order.
const CSV_COLUMNS: [&str; 15] = [
    "id",
    "at",
    "actor",
    "action",
    "target",
    "reason",
    "project_id",
    "environment_id",
    "resource_id",
    "source",
    "support_grant_id",
    "request_id",
    "client_net",
    "undo",
    "data",
];

/// One CSV cell, always quoted. A cell a spreadsheet would read as a formula (it begins with
/// `= + - @`, a tab or a carriage return) gets a leading `'`, so it shows as text; the JSON
/// lines export keeps every value exactly.
fn cell(value: &str) -> String {
    let guard = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        "'"
    } else {
        ""
    };
    format!("\"{guard}{}\"", value.replace('"', "\"\""))
}

fn csv_line(cells: impl IntoIterator<Item = String>) -> String {
    let mut line = cells.into_iter().collect::<Vec<_>>().join(",");
    line.push_str("\r\n");
    line
}

/// `rows` in `format`, each on its own line.
fn render(format: Format, rows: &[Recorded]) -> ApiResult<String> {
    let mut out = String::new();
    for row in rows {
        match format {
            Format::Jsonl => {
                out.push_str(&serde_json::to_string(row).map_err(|e| {
                    ApiError::from(OneError::internal(format!("audit export: {e}")))
                })?);
                out.push('\n');
            }
            Format::Csv => {
                let text = |v: &Option<String>| v.as_deref().map_or_else(String::new, cell);
                let json = |v: &Value| cell(&v.to_string());
                let at = row.at.format(&Rfc3339).unwrap_or_default();
                out.push_str(&csv_line([
                    cell(&row.id),
                    cell(&at),
                    json(&row.actor),
                    cell(&row.action),
                    text(&row.target),
                    text(&row.reason),
                    text(&row.project_id),
                    text(&row.environment_id),
                    text(&row.resource_id),
                    text(&row.source),
                    text(&row.support_grant_id),
                    text(&row.request_id),
                    text(&row.client_net),
                    row.undo.as_ref().map_or_else(String::new, json),
                    json(&row.data),
                ]));
            }
        }
    }
    Ok(out)
}

fn csv_header() -> String {
    csv_line(CSV_COLUMNS.iter().map(|c| (*c).to_owned()))
}

/// Where a streamed export is.
struct Cursor {
    pool: PgPool,
    workspace: WorkspaceId,
    sql: Vec<String>,
    binds: Vec<Bind>,
    format: Format,
    /// The last id written.
    after: Option<String>,
    /// The CSV header is still to write.
    header: bool,
    done: bool,
}

/// The next piece of a streamed export: the CSV header, then a page of rows at a time, oldest
/// first. Each page is its own query, so a long export holds no connection between pages and
/// stops reading when the client goes away (the stream is dropped).
async fn piece(mut at: Cursor) -> Option<(Result<Bytes, std::io::Error>, Cursor)> {
    if at.done {
        return None;
    }
    if at.header {
        at.header = false;
        return Some((Ok(Bytes::from(csv_header())), at));
    }
    let page = fetch(
        &at.pool,
        at.workspace,
        (&at.sql, &at.binds),
        at.after.as_deref(),
        "ASC",
        EXPORT_PAGE,
    )
    .await;
    // A failure ends the body in an error, so the client sees a broken download, never a short one.
    let failed = || std::io::Error::other("the audit export failed");
    let Ok(rows) = page else {
        at.done = true;
        return Some((Err(failed()), at));
    };
    at.done = i64::try_from(rows.len()).unwrap_or(i64::MAX) < EXPORT_PAGE;
    let last = rows.last()?;
    at.after = Some(last.id.clone());
    if let Ok(text) = render(at.format, &rows) {
        Some((Ok(Bytes::from(text)), at))
    } else {
        at.done = true;
        Some((Err(failed()), at))
    }
}

/// `GET /v1/teams/{team}/audit/export?format=jsonl|csv&…`: every row the filters cover, oldest
/// first, streamed.
pub(crate) async fn export(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Query(query): Query<ExportQuery>,
) -> ApiResult<Response> {
    let workspace = team_id(&deps, &principal, &team).await?;
    let (format, filter, limit) = query.split()?;
    if limit.is_some() {
        return Err(ApiError::invalid(
            "an export streams every row the filters cover; `limit` is for `audit.export`",
        ));
    }
    let (sql, binds) = start_export(&deps, &principal, workspace, format, &filter).await?;
    let stream = futures_util::stream::unfold(
        Cursor {
            pool: deps.pool.clone(),
            workspace,
            sql,
            binds,
            format,
            after: filter.after.clone(),
            header: format == Format::Csv,
            done: false,
        },
        piece,
    );
    let stamp = OffsetDateTime::now_utc().unix_timestamp();
    let name = format!("audit-{workspace}-{stamp}.{}", format.name());
    Ok((
        [
            (CONTENT_TYPE, format.content_type().to_owned()),
            (
                CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

// ── actions ─────────────────────────────────────────────────────────────────

/// `audit.list`.
pub(crate) struct AuditList(pub(crate) Deps);

fn filter_properties() -> serde_json::Map<String, Value> {
    let id = json!({ "type": "string", "maxLength": 100 });
    let time = json!({ "type": "string", "format": "date-time" });
    let Value::Object(properties) = json!({
        "actor": { "type": "string", "maxLength": 100,
                   "description": "An account id, or `system`." },
        "action": { "type": "string", "maxLength": 100,
                    "description": "A prefix of the action, e.g. `access.` or `deployments.deploy`." },
        "project": id, "environment": id, "resource": id,
        "source": { "type": "string", "enum": SOURCES },
        "from": time, "to": time
    }) else {
        return serde_json::Map::new();
    };
    properties
}

#[async_trait]
impl Action for AuditList {
    fn name(&self) -> &'static str {
        "audit.list"
    }
    fn description(&self) -> &'static str {
        "Read the team's audit log, newest first, filtered by actor, action prefix, project, environment, resource, source or time."
    }
    fn input_schema(&self) -> Value {
        let mut properties = filter_properties();
        properties.insert(
            "before".into(),
            json!({ "type": "string", "description": "The last id of the previous page (newest first)." }),
        );
        properties.insert(
            "after".into(),
            json!({ "type": "string", "description": "Entries after this id, oldest first (a live tail)." }),
        );
        properties.insert(
            "limit".into(),
            json!({ "type": "integer", "minimum": 1, "maximum": PAGE }),
        );
        json!({ "type": "object", "properties": properties, "additionalProperties": false })
    }
    fn permission(&self) -> &'static str {
        READ
    }
    fn scoping(&self) -> Scoping {
        Scoping::Filtered
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let filter: Filter =
            serde_json::from_value(input).map_err(|e| OneError::invalid(e.to_string()))?;
        let entries = read_in(&self.0, &cx.principal, cx.workspace, &filter)
            .await
            .map_err(crate::actions::api_to_one)?;
        let full = i64::try_from(entries.len()).unwrap_or(i64::MAX) == filter.limit.unwrap_or(PAGE);
        let next = if full {
            entries.last().map(|e| e.id.clone())
        } else {
            None
        };
        Ok(json!({ "entries": entries, "next": next }))
    }
}

/// `audit.export`.
pub(crate) struct AuditExport(pub(crate) Deps);

#[async_trait]
impl Action for AuditExport {
    fn name(&self) -> &'static str {
        "audit.export"
    }
    fn description(&self) -> &'static str {
        "Export the team's audit log, oldest first, as JSON lines or CSV: up to 1,000 rows a call, continued with `after`. At most 30 exports an hour."
    }
    fn input_schema(&self) -> Value {
        let mut properties = filter_properties();
        properties.insert(
            "format".into(),
            json!({ "type": "string", "enum": ["jsonl", "csv"], "default": "jsonl" }),
        );
        properties.insert(
            "after".into(),
            json!({ "type": "string", "description": "The `next` of the previous call." }),
        );
        properties.insert(
            "limit".into(),
            json!({ "type": "integer", "minimum": 1, "maximum": ACTION_ROWS }),
        );
        json!({ "type": "object", "properties": properties, "additionalProperties": false })
    }
    fn permission(&self) -> &'static str {
        EXPORT
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let query: ExportQuery =
            serde_json::from_value(input).map_err(|e| OneError::invalid(e.to_string()))?;
        let run = async {
            let (format, filter, limit) = query.split()?;
            let limit = limit.unwrap_or(ACTION_ROWS);
            if !(1..=ACTION_ROWS).contains(&limit) {
                return Err(ApiError::invalid(format!("`limit` is 1 to {ACTION_ROWS}")));
            }
            let (sql, binds) =
                start_export(&self.0, &cx.principal, cx.workspace, format, &filter).await?;
            let rows = fetch(
                &self.0.pool,
                cx.workspace,
                (&sql, &binds),
                filter.after.as_deref(),
                "ASC",
                limit,
            )
            .await?;
            let mut content = if format == Format::Csv {
                csv_header()
            } else {
                String::new()
            };
            content.push_str(&render(format, &rows)?);
            let full = i64::try_from(rows.len()).unwrap_or(i64::MAX) == limit;
            let next = if full {
                rows.last().map(|e| e.id.clone())
            } else {
                None
            };
            Ok::<_, ApiError>(json!({ "format": format.name(), "count": rows.len(),
                                      "content": content, "next": next }))
        };
        run.await.map_err(crate::actions::api_to_one)
    }
}

/// The log's actions.
pub(crate) fn actions(deps: &Deps) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(AuditList(deps.clone())),
        Arc::new(AuditExport(deps.clone())),
    ]
}

#[cfg(test)]
mod tests {
    use ever_one_audit::Recorded;
    use serde_json::json;
    use time::OffsetDateTime;

    use super::{ExportQuery, Filter, Format, cell, clauses, csv_header, render};

    #[test]
    fn filters_become_clauses_with_their_binds() {
        let filter = Filter {
            actor: Some("acc_1".into()),
            action: Some("access.".into()),
            project: Some("prj_1".into()),
            source: Some("console".into()),
            from: Some("2026-11-01T00:00:00Z".into()),
            to: Some("2026-11-02T00:00:00Z".into()),
            before: Some("01jabc".into()),
            ..Filter::default()
        };
        let (sql, binds) = clauses(&filter).unwrap();
        assert_eq!(binds.len(), 7);
        assert_eq!(
            sql[0],
            "(actor->>'account' = $2 OR actor->>'on_behalf_of' = $2)"
        );
        assert_eq!(sql[1], "left(action, length($3)) = $3");
        assert_eq!(sql.last().unwrap(), "id < $8");
    }

    #[test]
    fn bad_filters_are_refused() {
        for bad in [
            Filter {
                action: Some("access.%".into()),
                ..Filter::default()
            },
            Filter {
                source: Some("email".into()),
                ..Filter::default()
            },
            Filter {
                from: Some("yesterday".into()),
                ..Filter::default()
            },
            Filter {
                from: Some("2026-11-02T00:00:00Z".into()),
                to: Some("2026-11-01T00:00:00Z".into()),
                ..Filter::default()
            },
            Filter {
                before: Some("a".into()),
                after: Some("b".into()),
                ..Filter::default()
            },
        ] {
            assert!(clauses(&bad).is_err(), "{bad:?}");
        }
        let (sql, _) = clauses(&Filter {
            actor: Some("system".into()),
            ..Filter::default()
        })
        .unwrap();
        assert_eq!(sql, ["actor->>'kind' = 'system'"]);
    }

    fn row(reason: &str) -> Recorded {
        Recorded {
            id: "01jexport".into(),
            at: OffsetDateTime::UNIX_EPOCH,
            actor: json!({ "kind": "system" }),
            action: "resource.updated".into(),
            target: None,
            reason: Some(reason.into()),
            undo: None,
            data: json!({ "name": "a \"quoted\" name" }),
            project_id: Some("prj_1".into()),
            environment_id: None,
            resource_id: None,
            source: Some("system".into()),
            support_grant_id: None,
            request_id: None,
            client_net: None,
        }
    }

    #[test]
    fn an_export_renders_each_row_on_its_line() {
        let rows = [row("first"), row("=HYPERLINK(\"x\")")];
        let jsonl = render(Format::Jsonl, &rows).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[1]["reason"], "=HYPERLINK(\"x\")",
            "JSON lines are exact"
        );
        let csv = render(Format::Csv, &rows).unwrap();
        let lines: Vec<&str> = csv.split("\r\n").filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("\"01jexport\",\"1970-01-01T00:00:00Z\","));
        assert!(
            lines[0].contains(r#""{""name"":""a \""quoted\"" name""}""#),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("\"'=HYPERLINK(\"\"x\"\")\""),
            "a formula is quoted: {}",
            lines[1]
        );
        assert_eq!(csv_header().matches(',').count(), 14);
        assert_eq!(cell("-1"), "\"'-1\"");
        assert_eq!(cell("plain"), "\"plain\"");
    }

    #[test]
    fn an_export_takes_a_format_and_no_cursor_back() {
        let query: ExportQuery =
            serde_json::from_value(json!({ "format": "csv", "after": "01j" })).unwrap();
        let (format, filter, limit) = query.split().unwrap();
        assert_eq!(format, Format::Csv);
        assert_eq!(filter.after.as_deref(), Some("01j"));
        assert!(filter.before.is_none() && limit.is_none());
        let bad: ExportQuery = serde_json::from_value(json!({ "format": "xml" })).unwrap();
        assert!(bad.split().is_err());
        assert!(serde_json::from_value::<ExportQuery>(json!({ "before": "01j" })).is_err());
    }
}
