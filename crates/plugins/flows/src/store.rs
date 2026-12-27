//! `p_flows`: workflows, their versions and trigger rows, hooks, and the views every surface shows.
//!
//! Every query names the workspace: a workflow, a run or a hook of another workspace is not found
//! (404), so existence never leaks across teams.

use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::Deps;

/// A storage failure as the workspace's error, keeping its SQLSTATE when the database gave one
/// (`… (SQLSTATE 23505)`): a trigger's firing reads it to tell a failure that would repeat from
/// one that may clear (`DbError::sql` dropped it), as the
/// programs engine's errors already do.
#[allow(clippy::needless_pass_by_value, reason = "the shape `map_err` passes")]
pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::from_sqlx(&e))
}

/// RFC 3339, or `None`.
pub(crate) fn ts(t: Option<OffsetDateTime>) -> Option<String> {
    t.and_then(|t| {
        t.format(&time::format_description::well_known::Rfc3339)
            .ok()
    })
}

/// The topic every event of a workspace's workflows is published on.
pub(crate) fn topic(workspace: WorkspaceId) -> String {
    format!("flows:{workspace}")
}

/// The fields of `flows.saved` subscribers may see.
pub(crate) const SAVED_FIELDS: &[&str] = &["id", "version", "at"];
/// The fields of `flows.paused`, `flows.resumed` and `flows.deleted` subscribers may see.
pub(crate) const STATE_FIELDS: &[&str] = &["id", "state", "at"];
/// The fields of the `flows.run.*` events subscribers may see: never inputs or outputs.
pub(crate) const RUN_FIELDS: &[&str] = &[
    "id",
    "workflow",
    "step",
    "status",
    "attempt",
    "at",
    "work_may_still_run",
];

/// The fields of `flows.filter.withheld`: the workspace (`id`, as
/// every flows event names what it is about), which part of its step filters passed which
/// bound, what was counted, and the resources of that part.
pub(crate) const FILTER_FIELDS: &[&str] = &[
    "id",
    "part",
    "bound",
    "bytes",
    "patterns",
    "budget_bytes",
    "budget_patterns",
    "targets",
];

/// Appends one event in the caller's transaction.
pub(crate) async fn announce(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    payload: Value,
) -> Result<(), OneError> {
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(topic(workspace), kind, payload),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

/// Records an audit entry in the caller's transaction.
pub(crate) async fn audit(
    tx: &mut sqlx::PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    let entry = ever_one_audit::Entry::new(principal, action)
        .target(target.to_owned())
        .data(data)
        .in_workspace(workspace);
    ever_one_audit::record(tx, &entry)
        .await
        .map(|_| ())
        .map_err(OneError::from)
}

/// One workflow with its current version's hash and kinds.
#[derive(Debug, Clone)]
pub(crate) struct Workflow {
    pub(crate) id: String,
    pub(crate) project_id: Option<String>,
    pub(crate) name: String,
    pub(crate) state: String,
    pub(crate) paused_reason: Option<String>,
    pub(crate) current_version: i32,
    pub(crate) saved_by: String,
    pub(crate) saved_at: OffsetDateTime,
    pub(crate) created_by: String,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) deleted_at: Option<OffsetDateTime>,
    pub(crate) hash: Option<String>,
    pub(crate) kinds: Vec<String>,
}

const WORKFLOW_COLUMNS: &str = "w.id, w.project_id, w.name, w.state, w.paused_reason, \
     w.current_version, w.saved_by, w.saved_at, w.created_by, w.created_at, w.deleted_at, \
     v.hash, COALESCE(v.kinds, '{}') AS kinds";

fn workflow_of(row: &sqlx::postgres::PgRow) -> Result<Workflow, OneError> {
    Ok(Workflow {
        id: row.try_get("id").map_err(pg)?,
        project_id: row.try_get("project_id").map_err(pg)?,
        name: row.try_get("name").map_err(pg)?,
        state: row.try_get("state").map_err(pg)?,
        paused_reason: row.try_get("paused_reason").map_err(pg)?,
        current_version: row.try_get("current_version").map_err(pg)?,
        saved_by: row.try_get("saved_by").map_err(pg)?,
        saved_at: row.try_get("saved_at").map_err(pg)?,
        created_by: row.try_get("created_by").map_err(pg)?,
        created_at: row.try_get("created_at").map_err(pg)?,
        deleted_at: row.try_get("deleted_at").map_err(pg)?,
        hash: row.try_get("hash").map_err(pg)?,
        kinds: row.try_get("kinds").map_err(pg)?,
    })
}

/// The workflow `id` of `workspace` (deleted ones too), or `None`.
pub(crate) async fn workflow(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<Workflow>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {WORKFLOW_COLUMNS} FROM p_flows.workflows w
           LEFT JOIN p_flows.versions v ON v.workflow_id = w.id AND v.version = w.current_version
          WHERE w.id = $1 AND w.workspace_id = $2"
    )))
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.as_ref().map(workflow_of).transpose()
}

/// The workflow `id` of `workspace` that is not deleted, or not found.
pub(crate) async fn live_workflow(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Workflow, OneError> {
    if !crate::ids::valid(id, crate::ids::WORKFLOW) {
        return Err(OneError::not_found(format!("workflow `{id}`")));
    }
    match workflow(conn, workspace, id).await? {
        Some(w) if w.deleted_at.is_none() => Ok(w),
        _ => Err(OneError::not_found(format!("workflow `{id}`"))),
    }
}

/// What a list filters on.
#[derive(Debug, Clone, Default)]
pub(crate) struct ListFilter {
    pub(crate) project: Option<String>,
    pub(crate) state: Option<String>,
    pub(crate) cursor: Option<String>,
    pub(crate) limit: i64,
}

/// The workspace's workflows that are not deleted, newest first, and the cursor of the next page.
pub(crate) async fn workflows(
    deps: &Deps,
    workspace: WorkspaceId,
    filter: &ListFilter,
) -> Result<(Vec<Workflow>, Option<String>), OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {WORKFLOW_COLUMNS} FROM p_flows.workflows w
           LEFT JOIN p_flows.versions v ON v.workflow_id = w.id AND v.version = w.current_version
          WHERE w.workspace_id = $1 AND w.deleted_at IS NULL
            AND ($2::text IS NULL OR w.project_id = $2)
            AND ($3::text IS NULL OR w.state = $3)
            AND ($4::text IS NULL OR w.id < $4)
          ORDER BY w.id DESC
          LIMIT $5"
    )))
    .bind(workspace.to_string())
    .bind(&filter.project)
    .bind(&filter.state)
    .bind(&filter.cursor)
    .bind(filter.limit + 1)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let mut out = rows
        .iter()
        .map(workflow_of)
        .collect::<Result<Vec<_>, _>>()?;
    let next = if i64::try_from(out.len()).unwrap_or(i64::MAX) > filter.limit {
        out.truncate(usize::try_from(filter.limit).unwrap_or(0));
        out.last().map(|w| w.id.clone())
    } else {
        None
    };
    Ok((out, next))
}

/// One saved version.
#[derive(Debug, Clone)]
pub(crate) struct Version {
    pub(crate) number: i32,
    pub(crate) document: Option<Value>,
    pub(crate) hash: String,
    pub(crate) kinds: Vec<String>,
    pub(crate) permissions: Vec<String>,
    pub(crate) saved_by: String,
    pub(crate) saved_at: OffsetDateTime,
}

impl Version {
    /// The version as surfaces show it (with its document when it was read).
    pub(crate) fn view(&self) -> Value {
        let mut out = json!({
            "version": self.number,
            "hash": self.hash,
            "kinds": self.kinds,
            "permissions": self.permissions,
            "saved_by": self.saved_by,
            "saved_at": ts(Some(self.saved_at)),
        });
        if let Some(document) = &self.document {
            out["document"] = document.clone();
        }
        out
    }
}

fn version_of(row: &sqlx::postgres::PgRow, with_document: bool) -> Result<Version, OneError> {
    Ok(Version {
        number: row.try_get("version").map_err(pg)?,
        document: if with_document {
            Some(row.try_get("document").map_err(pg)?)
        } else {
            None
        },
        hash: row.try_get("hash").map_err(pg)?,
        kinds: row.try_get("kinds").map_err(pg)?,
        permissions: row.try_get("permissions").map_err(pg)?,
        saved_by: row.try_get("saved_by").map_err(pg)?,
        saved_at: row.try_get("saved_at").map_err(pg)?,
    })
}

/// Version `version` of a workflow the caller already found in its workspace.
pub(crate) async fn version(
    conn: &mut sqlx::PgConnection,
    workflow: &str,
    version: i32,
) -> Result<Option<Version>, OneError> {
    let row = sqlx::query(
        "SELECT version, document, hash, kinds, permissions, saved_by, saved_at
           FROM p_flows.versions WHERE workflow_id = $1 AND version = $2",
    )
    .bind(workflow)
    .bind(version)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.as_ref().map(|r| version_of(r, true)).transpose()
}

/// Every version of a workflow the caller already found in its workspace, newest first.
pub(crate) async fn versions(
    conn: &mut sqlx::PgConnection,
    workflow: &str,
) -> Result<Vec<Version>, OneError> {
    let rows = sqlx::query(
        "SELECT version, hash, kinds, permissions, saved_by, saved_at
           FROM p_flows.versions WHERE workflow_id = $1 ORDER BY version DESC",
    )
    .bind(workflow)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(|r| version_of(r, false)).collect()
}

/// The current trigger rows of a workflow: index, kind, and a webhook's hook and its address.
pub(crate) async fn triggers(
    conn: &mut sqlx::PgConnection,
    workflow: &str,
) -> Result<Vec<Value>, OneError> {
    let rows = sqlx::query(
        "SELECT idx, kind, event_types, debounce_ms, hold_rule, hook_id
           FROM p_flows.triggers WHERE workflow_id = $1 ORDER BY idx",
    )
    .bind(workflow)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|row| {
            let idx: i32 = row.try_get("idx").map_err(pg)?;
            let kind: String = row.try_get("kind").map_err(pg)?;
            let types: Vec<String> = row.try_get("event_types").map_err(pg)?;
            let debounce: i64 = row.try_get("debounce_ms").map_err(pg)?;
            let hold: Option<String> = row.try_get("hold_rule").map_err(pg)?;
            let hook: Option<String> = row.try_get("hook_id").map_err(pg)?;
            let address = hook.as_deref().map(crate::hooks::address);
            Ok(json!({ "index": idx, "kind": kind, "event_types": types,
                       "debounce_ms": debounce, "hold": hold, "hook": hook,
                       "address": address }))
        })
        .collect()
}

/// A workflow as surfaces show it, with what it needs that is not installed.
pub(crate) fn view(deps: &Deps, w: &Workflow) -> Value {
    let needs = crate::kinds::needs(deps, &w.kinds);
    let triggers: Vec<&str> = w
        .kinds
        .iter()
        .filter_map(|k| k.strip_prefix("trigger:"))
        .collect();
    json!({
        "id": w.id,
        "name": w.name,
        "project": w.project_id,
        "state": w.state,
        "paused_reason": w.paused_reason,
        "version": w.current_version,
        "hash": w.hash,
        "triggers": triggers,
        "needs_plugin": !needs.is_empty(),
        "needs": needs,
        "saved_by": w.saved_by,
        "saved_at": ts(Some(w.saved_at)),
        "created_by": w.created_by,
        "created_at": ts(Some(w.created_at)),
    })
}
