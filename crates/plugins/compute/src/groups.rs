//! Labels, roles and server groups (spec 025 / H04 decision 18): set a server's labels
//! and roles, and keep **server groups** — saved label selectors that placement (the `group`
//! constraint) and pools use. Each is one action (REST, CLI `ever-one call`, MCP).
//!
//! A server's effective labels are the ones a person set plus Ever One's system labels
//! ([`crate::labels::system`]); groups and the node target see the effective ones.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::{Json, Router};
use ever_one_core::{OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Map, Value, json};
use sqlx::Row as _;

use crate::labels::{self, Selector};
use crate::{Deps, pg, targets};

/// The most groups a workspace keeps.
const MAX_GROUPS: i64 = 200;

fn started(deps: Option<&Deps>) -> Result<&Deps, OneError> {
    deps.ok_or_else(|| OneError::NotConfigured("the compute plugin is not started".into()))
}

fn new_id() -> String {
    format!("sgr_{}", ulid::Ulid::new().to_string().to_lowercase())
}

/// A server's effective labels from its row (`labels`, `roles`, `provider`, `region`, `facts`).
pub(crate) fn effective(row: &sqlx::postgres::PgRow) -> BTreeMap<String, String> {
    let mut out = labels::from_json(&row.try_get::<Value, _>("labels").unwrap_or_default());
    let roles: Vec<String> = row.try_get("roles").unwrap_or_default();
    let facts: Value = row.try_get("facts").unwrap_or_default();
    let provider: Option<String> = row.try_get("provider").unwrap_or(None);
    let region: Option<String> = row.try_get("region").unwrap_or(None);
    out.extend(labels::system(
        facts.get("arch").and_then(Value::as_str),
        provider
            .as_deref()
            .or_else(|| facts.get("provider_hint").and_then(Value::as_str)),
        region
            .as_deref()
            .or_else(|| facts.get("region_hint").and_then(Value::as_str)),
        &roles,
    ));
    out.extend(labels::cloud(Some(&facts)));
    out
}

/// The servers of `workspace` and their effective labels.
async fn servers(
    deps: &Deps,
    workspace: &str,
) -> Result<Vec<(String, BTreeMap<String, String>)>, OneError> {
    let rows = sqlx::query(
        "SELECT id, labels, roles, provider, region, facts FROM p_compute.servers
          WHERE workspace_id = $1 AND deleted_at IS NULL ORDER BY id",
    )
    .bind(workspace)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(rows
        .iter()
        .map(|r| (r.try_get("id").unwrap_or_default(), effective(r)))
        .collect())
}

/// The selector of `workspace`'s group `name`, when there is one.
pub(crate) async fn selector(
    deps: &Deps,
    workspace: &str,
    name: &str,
) -> Result<Option<Selector>, OneError> {
    let text: Option<String> = sqlx::query_scalar(
        "SELECT selector FROM p_compute.server_groups WHERE workspace_id = $1 AND name = $2",
    )
    .bind(workspace)
    .bind(name)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    // A stored selector was checked when it was saved.
    Ok(text.and_then(|t| Selector::parse(&t).ok()))
}

async fn announce(
    tx: &mut sqlx::PgConnection,
    workspace: &str,
    kind: &str,
    data: Value,
) -> Result<(), OneError> {
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(format!("compute:{workspace}"), kind, data),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

fn server_of(input: &Value) -> Result<&str, OneError> {
    input
        .get("server")
        .and_then(Value::as_str)
        .ok_or_else(|| OneError::invalid("`server` is required"))
}

async fn set_labels(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let server = server_of(input)?;
    let change = input
        .get("labels")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            OneError::invalid("`labels` is an object: a string sets a label, null removes it")
        })?;
    let workspace = cx.workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let current: Option<Value> = sqlx::query_scalar(
        "SELECT labels FROM p_compute.servers
          WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(server)
    .bind(&workspace)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let current = current.ok_or_else(|| OneError::not_found(format!("server {server}")))?;
    let next = labels::apply(&labels::from_json(&current), change).map_err(OneError::invalid)?;
    let stored = serde_json::to_value(&next).unwrap_or_else(|_| json!({}));
    sqlx::query("UPDATE p_compute.servers SET labels = $2 WHERE id = $1")
        .bind(server)
        .bind(&stored)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&cx.principal, "compute.servers_labelled")
            .in_workspace(cx.workspace)
            .target(format!("server:{server}"))
            .data(json!({ "labels": stored })),
    )
    .await
    .map_err(OneError::from)?;
    crate::servers::announce(&mut tx, &workspace, server).await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "server": server, "labels": stored }))
}

async fn set_roles(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let server = server_of(input)?;
    let roles =
        labels::roles(input.get("roles").unwrap_or(&Value::Null)).map_err(OneError::invalid)?;
    let workspace = cx.workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let updated = sqlx::query(
        "UPDATE p_compute.servers SET roles = $3
          WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL",
    )
    .bind(server)
    .bind(&workspace)
    .bind(&roles)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    if updated.rows_affected() == 0 {
        return Err(OneError::not_found(format!("server {server}")));
    }
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&cx.principal, "compute.servers_roles_set")
            .in_workspace(cx.workspace)
            .target(format!("server:{server}"))
            .data(json!({ "roles": roles })),
    )
    .await
    .map_err(OneError::from)?;
    crate::servers::announce(&mut tx, &workspace, server).await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "server": server, "roles": roles }))
}

fn group_name(input: &Value) -> Result<&str, OneError> {
    let name = input
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| OneError::invalid("`name` is required"))?;
    if !labels::value_ok(name) || name.is_empty() {
        return Err(OneError::invalid(
            "a group's name is up to 63 of `A-Za-z0-9._-`, starting and ending with a letter or digit",
        ));
    }
    Ok(name)
}

async fn set_group(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let name = group_name(input)?;
    let text = input
        .get("selector")
        .and_then(Value::as_str)
        .ok_or_else(|| OneError::invalid("`selector` is required (`tier=prod,zone!=a,gpu,!spot`)"))?
        .trim();
    let parsed = Selector::parse(text).map_err(OneError::invalid)?;
    // The group's agent policy level (spec 025), when the input names one.
    let policy = crate::policy::group_level(input)?;
    let workspace = cx.workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_compute.server_groups WHERE workspace_id = $1 AND name <> $2",
    )
    .bind(&workspace)
    .bind(name)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    if count >= MAX_GROUPS {
        return Err(OneError::invalid(format!(
            "a workspace keeps at most {MAX_GROUPS} server groups"
        )));
    }
    let id: String = sqlx::query_scalar(
        "INSERT INTO p_compute.server_groups (id, workspace_id, name, selector, created_by,
                                              policy)
         VALUES ($1, $2, $3, $4, $5, coalesce($6, '{}'::jsonb))
         ON CONFLICT (workspace_id, name) DO UPDATE
            SET selector = EXCLUDED.selector,
                policy = coalesce($6, p_compute.server_groups.policy)
         RETURNING id",
    )
    .bind(new_id())
    .bind(&workspace)
    .bind(name)
    .bind(text)
    .bind(cx.principal.account().map(|a| a.to_string()))
    .bind(&policy)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&cx.principal, "compute.server_groups_set")
            .in_workspace(cx.workspace)
            .target(format!("server_group:{id}"))
            .data(json!({ "name": name, "selector": text, "policy": policy })),
    )
    .await
    .map_err(OneError::from)?;
    announce(
        &mut tx,
        &workspace,
        "compute.server_groups_changed",
        json!({ "id": id }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    // A group's members change with its selector, and its level with its policy.
    crate::policy::group_changed(deps, workspace.clone());
    let members: Vec<String> = servers(deps, &workspace)
        .await?
        .into_iter()
        .filter(|(_, l)| parsed.matches(l))
        .map(|(id, _)| id)
        .collect();
    Ok(json!({ "id": id, "name": name, "selector": text, "servers": members }))
}

async fn list_groups(deps: &Deps, cx: &ActionContext, _input: &Value) -> Result<Value, OneError> {
    let workspace = cx.workspace.to_string();
    let rows = sqlx::query(
        "SELECT id, name, selector, policy FROM p_compute.server_groups
          WHERE workspace_id = $1 ORDER BY name",
    )
    .bind(&workspace)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let all = servers(deps, &workspace).await?;
    let mut out = Vec::new();
    for r in &rows {
        let text: String = r.try_get("selector").map_err(pg)?;
        let parsed = Selector::parse(&text).unwrap_or_default();
        let members: Vec<&String> = all
            .iter()
            .filter(|(_, l)| parsed.matches(l))
            .map(|(id, _)| id)
            .collect();
        out.push(json!({
            "id": r.try_get::<String, _>("id").map_err(pg)?,
            "name": r.try_get::<String, _>("name").map_err(pg)?,
            "selector": text,
            "policy": r.try_get::<Value, _>("policy").unwrap_or_default(),
            "servers": members,
        }));
    }
    Ok(Value::Array(out))
}

async fn delete_group(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let name = group_name(input)?;
    let workspace = cx.workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let id: Option<String> = sqlx::query_scalar(
        "DELETE FROM p_compute.server_groups WHERE workspace_id = $1 AND name = $2 RETURNING id",
    )
    .bind(&workspace)
    .bind(name)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let id = id.ok_or_else(|| OneError::not_found(format!("server group {name}")))?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&cx.principal, "compute.server_groups_deleted")
            .in_workspace(cx.workspace)
            .target(format!("server_group:{id}"))
            .data(json!({ "name": name })),
    )
    .await
    .map_err(OneError::from)?;
    announce(
        &mut tx,
        &workspace,
        "compute.server_groups_changed",
        json!({ "id": id }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": id, "deleted": true }))
}

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, $run:ident) => {
        struct $ty(Option<Deps>);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            fn destructive(&self) -> bool {
                $destructive
            }
            async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
                $run(started(self.0.as_ref())?, cx, &input).await
            }
        }
    };
}

action!(
    SetLabels,
    "compute.servers.labels.set",
    "Change a server's labels (`key=value`, as Kubernetes node labels): a string sets a label, null removes it, a label not named is left as it is. Labels under `ever.` are Ever One's (`ever.arch`, `ever.provider`, `ever.region`, `ever.role`).",
    "compute:manage",
    false,
    json!({ "type": "object", "required": ["server", "labels"], "additionalProperties": false,
        "properties": {
            "server": { "type": "string", "description": "The server's id (srv_…)" },
            "labels": { "type": "object", "additionalProperties": { "type": ["string", "null"] } } } }),
    set_labels
);

action!(
    SetRoles,
    "compute.servers.roles.set",
    "Set a server's roles: `run` (workloads, the default) and `build` (builds; adds the label `ever.role=builder`).",
    "compute:manage",
    false,
    json!({ "type": "object", "required": ["server", "roles"], "additionalProperties": false,
        "properties": {
            "server": { "type": "string", "description": "The server's id (srv_…)" },
            "roles": { "type": "array", "items": { "enum": ["run", "build"] }, "minItems": 1 } } }),
    set_roles
);

action!(
    SetGroup,
    "compute.server_groups.set",
    "Create or change a server group: a name and a label selector (`tier=prod,zone!=a,gpu,!spot`). Placement uses it as the constraint `group`. With `policy`, its agent policy level for the servers it selects (a node's own level beats it; it beats rules and the default). Answers the servers it selects now.",
    "compute:manage",
    false,
    json!({ "type": "object", "required": ["name", "selector"], "additionalProperties": false,
        "properties": {
            "name": { "type": "string" },
            "selector": { "type": "string", "description": "Comma-separated: key=value, key!=value, key, !key" },
            "policy": crate::policy::level_schema() } }),
    set_group
);

action!(
    ListGroups,
    "compute.server_groups.list",
    "List the workspace's server groups, each with its selector and the servers it selects.",
    "compute:read",
    false,
    json!({ "type": "object", "additionalProperties": false, "properties": {} }),
    list_groups
);

action!(
    DeleteGroup,
    "compute.server_groups.delete",
    "Delete a server group. Placements that name it are refused from then on.",
    "compute:manage",
    true,
    json!({ "type": "object", "required": ["name"], "additionalProperties": false,
        "properties": { "name": { "type": "string" } } }),
    delete_group
);

/// The label, role and group actions.
pub(crate) fn actions(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(SetLabels(deps.cloned())),
        Arc::new(SetRoles(deps.cloned())),
        Arc::new(SetGroup(deps.cloned())),
        Arc::new(ListGroups(deps.cloned())),
        Arc::new(DeleteGroup(deps.cloned())),
    ]
}

fn with(body: Value, key: &str, value: String) -> Value {
    let mut input = match body {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    input.insert(key.into(), Value::String(value));
    Value::Object(input)
}

async fn labels_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(
        &p,
        "compute.servers.labels.set",
        with(body, "server", server),
    )
    .await
    .map(Json)
}

async fn roles_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(
        &p,
        "compute.servers.roles.set",
        with(body, "server", server),
    )
    .await
    .map(Json)
}

async fn list_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.server_groups.list", json!({}))
        .await
        .map(Json)
}

async fn set_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.server_groups.set", with(body, "name", name))
        .await
        .map(Json)
}

async fn delete_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.server_groups.delete", json!({ "name": name }))
        .await
        .map(Json)
}

/// The label, role and group routes, to merge into the plugin's router.
pub(crate) fn router(h: targets::Http) -> Router {
    Router::new()
        .route("/servers/{server}/labels", axum::routing::put(labels_route))
        .route("/servers/{server}/roles", axum::routing::put(roles_route))
        .route("/server-groups", axum::routing::get(list_route))
        .route(
            "/server-groups/{name}",
            axum::routing::put(set_route).delete(delete_route),
        )
        .with_state(h)
}
