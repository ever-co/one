//! The agent policy (spec 025): set per node, per server group, per rule
//! (a workspace's label selector) and as the workspace's default; resolved most specific first
//! ([`ever_one_node_proto::policy::resolve`]: absent leaves, `null` clears, a value sets). One
//! pushes a node's effective policy over its link (`policy.apply`) when a level changes, and when
//! the node's `hello` reports another hash, so a node that was offline catches up when it links.
//! Agent rollouts read it: a node on `approve-first` takes a release only when a person pinned
//! it to that version, and a policy's pinned version holds the node on it.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::{Json, Router};
use ever_one_core::{OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload_target::{AgentChannel as _, IdempotencyKey};
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_node_proto::command::POLICY_APPLY;
use ever_one_node_proto::policy::{
    EffectivePolicy, PolicyApply, PolicyLevel, Source, UpdateMode, resolve,
};
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Map, Value, json};
use sqlx::Row as _;

use crate::labels::{self, Selector};
use crate::ssh_surface::{owned, started};
use crate::{Deps, link, pg, targets};

/// The most rules a workspace keeps.
const MAX_RULES: i64 = 100;

/// How long a node that just said `hello` is waited for before its policy is compared.
const LINK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How many times one push sends a policy that moved on while it was being sent.
const PUSH_ROUNDS: usize = 3;

/// A level from its stored JSON (a stored level was checked when it was saved).
fn level_of(value: &Value) -> PolicyLevel {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

/// A level from an input, refused with its problems.
fn level_in(input: &Value) -> Result<PolicyLevel, OneError> {
    let raw = input.get("policy").cloned().unwrap_or_else(|| json!({}));
    let level: PolicyLevel =
        serde_json::from_value(raw).map_err(|e| OneError::invalid(format!("`policy`: {e}")))?;
    let problems = level.problems();
    if problems.is_empty() {
        Ok(level)
    } else {
        Err(OneError::invalid(problems.join("; ")))
    }
}

/// Everything above the node that a workspace says: its groups (name, selector, level), its rules
/// in order, and its default.
struct WorkspaceLevels {
    groups: Vec<(String, Selector, PolicyLevel)>,
    rules: Vec<(String, Selector, PolicyLevel)>,
    default: PolicyLevel,
}

async fn workspace_levels(deps: &Deps, workspace: &str) -> Result<WorkspaceLevels, OneError> {
    let parse = |rows: Vec<sqlx::postgres::PgRow>| -> Vec<(String, Selector, PolicyLevel)> {
        rows.iter()
            .filter_map(|r| {
                let name: String = r.try_get("name").ok()?;
                let selector = Selector::parse(&r.try_get::<String, _>("selector").ok()?).ok()?;
                let level = level_of(&r.try_get::<Value, _>("policy").ok()?);
                Some((name, selector, level))
            })
            .collect()
    };
    let groups = sqlx::query(
        "SELECT name, selector, policy FROM p_compute.server_groups
          WHERE workspace_id = $1 AND policy <> '{}'::jsonb ORDER BY name",
    )
    .bind(workspace)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let rules = sqlx::query(
        "SELECT name, selector, policy FROM p_compute.policy_rules
          WHERE workspace_id = $1 ORDER BY position, name",
    )
    .bind(workspace)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let default: Option<Value> = sqlx::query_scalar(
        "SELECT policy FROM p_compute.workspace_policies WHERE workspace_id = $1",
    )
    .bind(workspace)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(WorkspaceLevels {
        groups: parse(groups),
        rules: parse(rules),
        default: default.as_ref().map(level_of).unwrap_or_default(),
    })
}

/// A node's levels, most specific first, each with its source.
fn levels_for(
    node: &PolicyLevel,
    node_labels: &BTreeMap<String, String>,
    workspace: &WorkspaceLevels,
) -> Vec<(Source, PolicyLevel)> {
    let mut out = vec![("node".to_owned(), node.clone())];
    out.extend(
        workspace
            .groups
            .iter()
            .filter(|(_, s, _)| s.matches(node_labels))
            .map(|(n, _, l)| (format!("group:{n}"), l.clone())),
    );
    out.extend(
        workspace
            .rules
            .iter()
            .filter(|(_, s, _)| s.matches(node_labels))
            .map(|(n, _, l)| (format!("rule:{n}"), l.clone())),
    );
    out.push(("default".to_owned(), workspace.default.clone()));
    out
}

/// The effective policy of servers, with each one's levels and sources.
pub(crate) struct Resolved {
    pub(crate) policy: EffectivePolicy,
    pub(crate) sources: BTreeMap<String, Source>,
    pub(crate) levels: Vec<(Source, PolicyLevel)>,
}

/// The effective policy of each of `servers` (unknown or deleted ones are left out).
pub(crate) async fn effective_many(
    deps: &Deps,
    servers: &[String],
) -> Result<BTreeMap<String, Resolved>, OneError> {
    let rows = sqlx::query(
        "SELECT id, workspace_id, labels, roles, provider, region, facts, policy
           FROM p_compute.servers WHERE id = ANY($1) AND deleted_at IS NULL",
    )
    .bind(servers)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut by_workspace: BTreeMap<String, WorkspaceLevels> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for row in &rows {
        let id: String = row.try_get("id").map_err(pg)?;
        let workspace: String = row.try_get("workspace_id").map_err(pg)?;
        if !by_workspace.contains_key(&workspace) {
            let levels = workspace_levels(deps, &workspace).await?;
            by_workspace.insert(workspace.clone(), levels);
        }
        let node = level_of(&row.try_get::<Value, _>("policy").unwrap_or_default());
        let node_labels = crate::groups::effective(row);
        let levels = levels_for(&node, &node_labels, &by_workspace[&workspace]);
        let borrowed: Vec<(Source, &PolicyLevel)> =
            levels.iter().map(|(s, l)| (s.clone(), l)).collect();
        let (policy, sources) = resolve(&borrowed);
        out.insert(
            id,
            Resolved {
                policy,
                sources,
                levels,
            },
        );
    }
    Ok(out)
}

/// One server's effective policy.
pub(crate) async fn effective(deps: &Deps, server: &str) -> Result<Option<Resolved>, OneError> {
    Ok(effective_many(deps, &[server.to_owned()])
        .await?
        .remove(server))
}

/// Whether an agent rollout may update `server` to `version`: a pinned version holds the node on
/// it, and a node on `approve-first` takes a release only when a person pinned it to it.
pub(crate) fn takes_release(policy: &EffectivePolicy, pin: Option<&str>, version: &str) -> bool {
    if policy
        .pinned_version
        .as_deref()
        .is_some_and(|p| p != version)
    {
        return false;
    }
    match policy.update_mode {
        UpdateMode::Automatic => true,
        UpdateMode::ApproveFirst => pin == Some(version),
    }
}

/// Sends `server` its effective policy over its link, when it is linked here; answers whether it
/// was sent. Best effort: a node that misses it gets it at its next `hello`.
///
/// Pushes race one another: a background push after a group change can resolve before a later
/// change commits and reach the node after that change's own push, and the node keeps what came
/// last. So once the node has answered, the policy is resolved again and sent again when it moved
/// on: whichever push reaches the node last has then sent what One resolves now.
pub(crate) async fn push(deps: &Deps, server: &str) -> bool {
    let channel = link::Channel {
        hub: deps.links.clone(),
        server: server.to_owned(),
    };
    if !channel.connected() {
        return false;
    }
    let mut sent: Option<String> = None;
    for _ in 0..PUSH_ROUNDS {
        let Ok(Some(resolved)) = effective(deps, server).await else {
            return sent.is_some();
        };
        let hash = resolved.policy.hash();
        if sent.as_deref() == Some(hash.as_str()) {
            return true;
        }
        if sent.is_some() {
            tracing::debug!(%server, "compute: a node's policy moved on while it was sent; sending it again");
        }
        let payload = serde_json::to_value(PolicyApply {
            policy: resolved.policy,
            hash: hash.clone(),
        })
        .unwrap_or_default();
        let key = IdempotencyKey::derived(&format!("policy:{server}:{hash}:{}", ulid::Ulid::new()));
        if let Err(e) = channel.call(POLICY_APPLY, payload, key).await {
            tracing::info!(%server, error = %e, "compute: a node's policy was not pushed");
            return false;
        }
        sent = Some(hash);
    }
    true
}

/// Pushes the policy of every server of `workspace` (after a group, rule or default changed), in
/// the background.
fn push_workspace(deps: &Deps, workspace: String) {
    let deps = deps.clone();
    tokio::spawn(async move {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM p_compute.servers
              WHERE workspace_id = $1 AND deleted_at IS NULL AND link_mode IS NOT NULL",
        )
        .bind(&workspace)
        .fetch_all(&deps.pool)
        .await
        .unwrap_or_default();
        for id in ids {
            push(&deps, &id).await;
        }
    });
}

/// After a node's `hello`: once its link is up here, pushes its policy when the hash it reported
/// (`reported`, its `hello` capability) is not the one One resolves.
pub(crate) fn reconcile_at_hello(deps: &Deps, server: &str, reported: Option<String>) {
    let deps = deps.clone();
    let server = server.to_owned();
    tokio::spawn(async move {
        let channel = link::Channel {
            hub: deps.links.clone(),
            server: server.clone(),
        };
        let deadline = tokio::time::Instant::now() + LINK_WAIT;
        while !channel.connected() {
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let Ok(Some(resolved)) = effective(&deps, &server).await else {
            return;
        };
        if reported.as_deref() != Some(resolved.policy.hash().as_str()) {
            push(&deps, &server).await;
        }
    });
}

fn answer(server: &str, resolved: &Resolved) -> Value {
    json!({
        "server": server,
        "policy": resolved.policy,
        "hash": resolved.policy.hash(),
        "sources": resolved.sources,
        "levels": resolved.levels.iter().map(|(source, level)| json!({
            "source": source, "policy": level,
        })).collect::<Vec<_>>(),
    })
}

fn text<'a>(input: &'a Value, key: &str) -> Result<&'a str, OneError> {
    input
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OneError::invalid(format!("`{key}` is required")))
}

async fn announce(
    tx: &mut sqlx::PgConnection,
    workspace: &str,
    data: Value,
) -> Result<(), OneError> {
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(
            format!("compute:{workspace}"),
            "compute.policy_changed",
            data,
        ),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

async fn audit(
    tx: &mut sqlx::PgConnection,
    cx: &ActionContext,
    action: &str,
    target: String,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        tx,
        &ever_one_audit::Entry::new(&cx.principal, action)
            .in_workspace(cx.workspace)
            .target(target)
            .data(data),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

async fn get_server(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let server = text(input, "server")?;
    owned(deps, cx, server).await?;
    let resolved = effective(deps, server)
        .await?
        .ok_or_else(|| OneError::NotFound(format!("no server `{server}`")))?;
    Ok(answer(server, &resolved))
}

async fn set_server(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let server = text(input, "server")?;
    owned(deps, cx, server).await?;
    let level = level_in(input)?;
    let stored = serde_json::to_value(&level).map_err(OneError::internal)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query("UPDATE p_compute.servers SET policy = $2 WHERE id = $1")
        .bind(server)
        .bind(&stored)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    audit(
        &mut tx,
        cx,
        "compute.server_policy_set",
        format!("server:{server}"),
        json!({ "policy": stored }),
    )
    .await?;
    announce(
        &mut tx,
        &cx.workspace.to_string(),
        json!({ "server": server }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    let pushed = push(deps, server).await;
    let resolved = effective(deps, server)
        .await?
        .ok_or_else(|| OneError::NotFound(format!("no server `{server}`")))?;
    let mut out = answer(server, &resolved);
    out["pushed"] = json!(pushed);
    Ok(out)
}

async fn get_default(deps: &Deps, cx: &ActionContext, _input: &Value) -> Result<Value, OneError> {
    let levels = workspace_levels(deps, &cx.workspace.to_string()).await?;
    let (policy, sources) = resolve(&[("default".to_owned(), &levels.default)]);
    Ok(json!({ "policy": levels.default, "effective": policy, "sources": sources }))
}

async fn set_default(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let level = level_in(input)?;
    let stored = serde_json::to_value(&level).map_err(OneError::internal)?;
    let workspace = cx.workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query(
        "INSERT INTO p_compute.workspace_policies (workspace_id, policy) VALUES ($1, $2)
         ON CONFLICT (workspace_id) DO UPDATE SET policy = EXCLUDED.policy, updated_at = now()",
    )
    .bind(&workspace)
    .bind(&stored)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    audit(
        &mut tx,
        cx,
        "compute.policy_set",
        format!("workspace:{workspace}"),
        json!({ "policy": stored }),
    )
    .await?;
    announce(&mut tx, &workspace, json!({ "default": true })).await?;
    tx.commit().await.map_err(pg)?;
    push_workspace(deps, workspace);
    Ok(json!({ "policy": stored }))
}

fn rule_name(input: &Value) -> Result<&str, OneError> {
    let name = text(input, "name")?;
    if !labels::value_ok(name) {
        return Err(OneError::invalid(
            "a rule's name is up to 63 of `A-Za-z0-9._-`, starting and ending with a letter or digit",
        ));
    }
    Ok(name)
}

async fn set_rule(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let name = rule_name(input)?;
    let selector = text(input, "selector")?.trim();
    Selector::parse(selector).map_err(OneError::invalid)?;
    let position = input
        .get("position")
        .and_then(Value::as_i64)
        .map_or(0, |p| i32::try_from(p.clamp(0, 10_000)).unwrap_or(0));
    let level = level_in(input)?;
    let stored = serde_json::to_value(&level).map_err(OneError::internal)?;
    let workspace = cx.workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_compute.policy_rules WHERE workspace_id = $1 AND name <> $2",
    )
    .bind(&workspace)
    .bind(name)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    if count >= MAX_RULES {
        return Err(OneError::invalid(format!(
            "a workspace keeps at most {MAX_RULES} policy rules"
        )));
    }
    let id: String = sqlx::query_scalar(
        "INSERT INTO p_compute.policy_rules (id, workspace_id, name, selector, position, policy,
                                             created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (workspace_id, name) DO UPDATE
            SET selector = EXCLUDED.selector, position = EXCLUDED.position,
                policy = EXCLUDED.policy
         RETURNING id",
    )
    .bind(format!(
        "prl_{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ))
    .bind(&workspace)
    .bind(name)
    .bind(selector)
    .bind(position)
    .bind(&stored)
    .bind(cx.principal.account().map(|a| a.to_string()))
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    audit(
        &mut tx,
        cx,
        "compute.policy_rule_set",
        format!("policy_rule:{id}"),
        json!({ "name": name, "selector": selector, "position": position, "policy": stored }),
    )
    .await?;
    announce(&mut tx, &workspace, json!({ "rule": name })).await?;
    tx.commit().await.map_err(pg)?;
    push_workspace(deps, workspace);
    Ok(
        json!({ "id": id, "name": name, "selector": selector, "position": position,
               "policy": stored }),
    )
}

async fn list_rules(deps: &Deps, cx: &ActionContext, _input: &Value) -> Result<Value, OneError> {
    let rows = sqlx::query(
        "SELECT id, name, selector, position, policy FROM p_compute.policy_rules
          WHERE workspace_id = $1 ORDER BY position, name",
    )
    .bind(cx.workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let rules: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.try_get::<String, _>("id").unwrap_or_default(),
                "name": r.try_get::<String, _>("name").unwrap_or_default(),
                "selector": r.try_get::<String, _>("selector").unwrap_or_default(),
                "position": r.try_get::<i32, _>("position").unwrap_or_default(),
                "policy": r.try_get::<Value, _>("policy").unwrap_or_default(),
            })
        })
        .collect();
    Ok(json!({ "rules": rules }))
}

async fn delete_rule(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let name = rule_name(input)?;
    let workspace = cx.workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let id: Option<String> = sqlx::query_scalar(
        "DELETE FROM p_compute.policy_rules WHERE workspace_id = $1 AND name = $2 RETURNING id",
    )
    .bind(&workspace)
    .bind(name)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(id) = id else {
        return Err(OneError::NotFound(format!("no policy rule `{name}`")));
    };
    audit(
        &mut tx,
        cx,
        "compute.policy_rule_deleted",
        format!("policy_rule:{id}"),
        json!({ "name": name }),
    )
    .await?;
    announce(&mut tx, &workspace, json!({ "rule": name })).await?;
    tx.commit().await.map_err(pg)?;
    push_workspace(deps, workspace);
    Ok(json!({ "id": id, "deleted": true }))
}

/// A group's policy level was set (`compute.server_groups.set` with `policy`): its servers get
/// their new effective policy.
pub(crate) fn group_changed(deps: &Deps, workspace: String) {
    push_workspace(deps, workspace);
}

/// A group's level from `compute.server_groups.set`'s input, when it names one.
pub(crate) fn group_level(input: &Value) -> Result<Option<Value>, OneError> {
    if input.get("policy").is_none() {
        return Ok(None);
    }
    let level = level_in(input)?;
    serde_json::to_value(&level)
        .map(Some)
        .map_err(OneError::internal)
}

/// A level's JSON Schema: each key absent (leave), `null` (clear) or a value (set).
pub(crate) fn level_schema() -> Value {
    let or_null = |schema: Value| json!({ "anyOf": [schema, { "type": "null" }] });
    json!({ "type": "object", "additionalProperties": false,
        "description": "Per key: absent leaves it to the next level, null clears it (One's built-in value), a value sets it",
        "properties": {
            "metrics": or_null(json!({ "type": "boolean" })),
            "logs": or_null(json!({ "type": "boolean" })),
            "masking": or_null(json!({ "type": "array", "items": { "type": "string" } })),
            "update_mode": or_null(json!({ "type": "string", "enum": ["automatic", "approve-first"] })),
            "pinned_version": or_null(json!({ "type": "string" })),
            "read_only": or_null(json!({ "type": "boolean" })),
            "discovery_enabled": or_null(json!({ "type": "boolean" })),
            "discovery_period_s": or_null(json!({ "type": "integer", "minimum": 60, "maximum": 86400 })),
        } })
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
    GetServerPolicy,
    "compute.servers.policy.get",
    "A server's agent policy: what it is (each value with the level it came from: the node, a group, a rule, the workspace's default or One's built-in value) and each level as set.",
    "compute:read",
    false,
    json!({ "type": "object", "required": ["server"], "additionalProperties": false,
        "properties": { "server": { "type": "string", "description": "The server's id (srv_…)" } } }),
    get_server
);

action!(
    SetServerPolicy,
    "compute.servers.policy.set",
    "Set a server's own agent policy level (it replaces the level): what the node sends (`metrics`, `logs`), masks, how it takes updates (`update_mode`, `pinned_version`), `read_only`, and how often it is scanned (`discovery_enabled`, `discovery_period_s`). A key left out is inherited; `null` clears an inherited value. The node gets its new policy over its link.",
    "compute:manage",
    false,
    json!({ "type": "object", "required": ["server", "policy"], "additionalProperties": false,
        "properties": { "server": { "type": "string" }, "policy": level_schema() } }),
    set_server
);

action!(
    GetDefaultPolicy,
    "compute.policy.get",
    "The workspace's default agent policy level, and what it resolves to over One's built-in values.",
    "compute:read",
    false,
    json!({ "type": "object", "additionalProperties": false, "properties": {} }),
    get_default
);

action!(
    SetDefaultPolicy,
    "compute.policy.set",
    "Set the workspace's default agent policy level (the least specific: a rule, a group or a node's own level beats it). Every linked server gets its new policy.",
    "compute:manage",
    false,
    json!({ "type": "object", "required": ["policy"], "additionalProperties": false,
        "properties": { "policy": level_schema() } }),
    set_default
);

action!(
    SetPolicyRule,
    "compute.policy_rules.set",
    "Create or change a policy rule: a label selector (`tier=prod,zone!=a`) and the agent policy level for the servers it matches, in `position` order (lower first). A group or a node's own level beats a rule; a rule beats the default.",
    "compute:manage",
    false,
    json!({ "type": "object", "required": ["name", "selector", "policy"], "additionalProperties": false,
        "properties": {
            "name": { "type": "string" },
            "selector": { "type": "string", "description": "Comma-separated: key=value, key!=value, key, !key" },
            "position": { "type": "integer", "minimum": 0, "maximum": 10000 },
            "policy": level_schema() } }),
    set_rule
);

action!(
    ListPolicyRules,
    "compute.policy_rules.list",
    "List the workspace's policy rules in the order they apply.",
    "compute:read",
    false,
    json!({ "type": "object", "additionalProperties": false, "properties": {} }),
    list_rules
);

action!(
    DeletePolicyRule,
    "compute.policy_rules.delete",
    "Delete a policy rule; the servers it matched get their new policy.",
    "compute:manage",
    true,
    json!({ "type": "object", "required": ["name"], "additionalProperties": false,
        "properties": { "name": { "type": "string" } } }),
    delete_rule
);

/// The policy actions.
pub(crate) fn actions(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(GetServerPolicy(deps.cloned())),
        Arc::new(SetServerPolicy(deps.cloned())),
        Arc::new(GetDefaultPolicy(deps.cloned())),
        Arc::new(SetDefaultPolicy(deps.cloned())),
        Arc::new(SetPolicyRule(deps.cloned())),
        Arc::new(ListPolicyRules(deps.cloned())),
        Arc::new(DeletePolicyRule(deps.cloned())),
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

async fn server_get(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(
        &p,
        "compute.servers.policy.get",
        json!({ "server": server }),
    )
    .await
    .map(Json)
}

async fn server_put(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(
        &p,
        "compute.servers.policy.set",
        with(body, "server", server),
    )
    .await
    .map(Json)
}

async fn default_get(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.policy.get", json!({})).await.map(Json)
}

async fn default_put(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.policy.set", body).await.map(Json)
}

async fn rules_get(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.policy_rules.list", json!({}))
        .await
        .map(Json)
}

async fn rule_put(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.policy_rules.set", with(body, "name", name))
        .await
        .map(Json)
}

async fn rule_delete(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.policy_rules.delete", json!({ "name": name }))
        .await
        .map(Json)
}

pub(crate) fn router(h: targets::Http) -> Router {
    use axum::routing::get;
    Router::new()
        .route("/servers/{server}/policy", get(server_get).put(server_put))
        .route("/policy", get(default_get).put(default_put))
        .route("/policy-rules", get(rules_get))
        .route(
            "/policy-rules/{name}",
            axum::routing::put(rule_put).delete(rule_delete),
        )
        .with_state(h)
}

#[cfg(test)]
mod tests {
    use ever_one_node_proto::policy::{EffectivePolicy, UpdateMode};

    use super::takes_release;

    #[test]
    fn rollouts_follow_the_update_mode_and_the_pinned_version() {
        let automatic = EffectivePolicy::default();
        assert!(takes_release(&automatic, None, "1.5.0"));
        let pinned = EffectivePolicy {
            pinned_version: Some("1.4.2".into()),
            ..EffectivePolicy::default()
        };
        assert!(!takes_release(&pinned, None, "1.5.0"), "held on 1.4.2");
        assert!(takes_release(&pinned, None, "1.4.2"));
        let approve = EffectivePolicy {
            update_mode: UpdateMode::ApproveFirst,
            ..EffectivePolicy::default()
        };
        assert!(
            !takes_release(&approve, None, "1.5.0"),
            "nobody approved it"
        );
        assert!(
            takes_release(&approve, Some("1.5.0"), "1.5.0"),
            "a person pinned it"
        );
    }
}
