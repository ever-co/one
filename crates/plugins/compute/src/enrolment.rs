//! Enrolment tokens (spec 025): a workspace's token that enrols new
//! nodes, each carrying the token's labels, its group and its agent policy. A person makes one
//! (`ever-one node token`, `compute.node_tokens.create`) and installs the agent with it on any
//! number of machines up to its `uses`; each machine that presents it at `/agent/enroll` becomes a
//! `byo` server of the workspace and gets its own server token. Every use a token still has counts
//! against the workspace's `servers` limit until the token expires or is revoked, so a token can
//! never enrol past the limit.
//!
//! A token's **group** is a server group of the workspace: the node gets the labels the group's
//! selector requires (`key=value` and `key`), so it is in the group from its first moment; a token
//! whose own labels contradict its group's selector is refused when it is made.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::{Json, Router};
use ever_one_billing_api::GatedWork;
use ever_one_core::{OneError, PendingEvent, Principal};
use ever_one_db::OutboxWriter;
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_node_proto::policy::PolicyLevel;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Map, Value, json};
use sqlx::Row as _;

use crate::labels::{self, Selector};
use crate::ssh_surface::started;
use crate::{Deps, pg, targets};

/// The most uses one token has.
pub(crate) const MAX_USES: i64 = 100;
/// How long a token lives unless its maker says otherwise, and at most (hours).
const DEFAULT_HOURS: i64 = 24;
const MAX_HOURS: i64 = 24 * 7;

/// Uses that live tokens of `workspace` still have: they count against its `servers` limit.
///
/// # Errors
/// Storage failures.
pub(crate) async fn reserved(
    conn: &mut sqlx::PgConnection,
    workspace: &str,
) -> Result<i64, OneError> {
    sqlx::query_scalar(
        "SELECT coalesce(sum(uses - used), 0)::bigint FROM p_compute.enrolment_tokens
          WHERE workspace_id = $1 AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(workspace)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// The labels a node enrolled into a group with `selector` gets: `extra` (the token's own), then
/// what the selector requires that they do not set (`key=value`; `key` as an empty value).
/// Refused when the selector names Ever One's labels, or when the result is not in the group.
fn group_labels(
    selector: &Selector,
    group: &str,
    extra: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = extra.clone();
    for (key, value) in selector.required() {
        if labels::is_system(&key) {
            return Err(format!(
                "the group `{group}` selects by `{key}`, which Ever One sets from the machine; a \
                 token cannot give it"
            ));
        }
        out.entry(key).or_insert(value);
    }
    if !selector.matches(&out) {
        return Err(format!(
            "the token's labels contradict the group `{group}`'s selector: a node enrolled with \
             them would not be in it"
        ));
    }
    Ok(out)
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The install commands for an enrolment token: the agent exchanges it for its own token and
/// keeps that in its state directory.
fn install(deps: &Deps, token: &str) -> Value {
    let url = &deps.public_url;
    json!({
        "docker": format!(
            "docker run -d --restart unless-stopped --name ever-one-agent {} \
             -e ONE_AGENT_URL={url} -e ONE_AGENT_ENROLL={token} {} connect",
            crate::servers::AGENT_MOUNTS,
            deps.settings.agent_image
        ),
        "node": format!(
            "ONE_AGENT_URL={url} ONE_AGENT_ENROLL={token} ONE_AGENT_STATE=/var/lib/ever-one \
             ever-node connect"
        ),
    })
}

/// What a token's maker asked, checked.
struct Asked<'a> {
    name: &'a str,
    labels: BTreeMap<String, String>,
    group: Option<&'a str>,
    policy: PolicyLevel,
    uses: i64,
    hours: i64,
}

/// `compute.node_tokens.create`'s input, checked (the group is checked against the workspace
/// after).
fn asked(input: &Value) -> Result<Asked<'_>, OneError> {
    let name = text(input, "name").ok_or_else(|| OneError::invalid("`name` is required"))?;
    if !labels::value_ok(name) || name.is_empty() {
        return Err(OneError::invalid(
            "a token's name is up to 63 of `A-Za-z0-9._-`, starting and ending with a letter or digit",
        ));
    }
    let labels = match input.get("labels") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(Value::Object(map)) => {
            labels::apply(&BTreeMap::new(), map).map_err(OneError::invalid)?
        }
        Some(_) => return Err(OneError::invalid("`labels` is an object of strings")),
    };
    let policy: PolicyLevel = match input.get("policy") {
        None | Some(Value::Null) => PolicyLevel::default(),
        Some(raw) => serde_json::from_value(raw.clone())
            .map_err(|e| OneError::invalid(format!("`policy`: {e}")))?,
    };
    let problems = policy.problems();
    if !problems.is_empty() {
        return Err(OneError::invalid(problems.join("; ")));
    }
    let uses = input.get("uses").and_then(Value::as_i64).unwrap_or(1);
    if !(1..=MAX_USES).contains(&uses) {
        return Err(OneError::invalid(format!("`uses` is 1 to {MAX_USES}")));
    }
    let hours = input
        .get("expires_in_hours")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_HOURS);
    if !(1..=MAX_HOURS).contains(&hours) {
        return Err(OneError::invalid(format!(
            "`expires_in_hours` is 1 to {MAX_HOURS}"
        )));
    }
    Ok(Asked {
        name,
        labels,
        group: text(input, "group"),
        policy,
        uses,
        hours,
    })
}

async fn create(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let Asked {
        name,
        labels: own,
        group,
        policy,
        uses,
        hours,
    } = asked(input)?;
    // R120: what a token enrols are BYO servers, a paid feature; a paused or held team adds none.
    deps.gates.check(cx.workspace, GatedWork::ByoMeter).await?;
    deps.gates.check(cx.workspace, GatedWork::TaskStart).await?;
    let workspace = cx.workspace.to_string();
    let node_labels = match group {
        Some(group) => {
            let selector = crate::groups::selector(deps, &workspace, group)
                .await?
                .ok_or_else(|| OneError::invalid(format!("no server group `{group}`")))?;
            group_labels(&selector, group, &own).map_err(OneError::invalid)?
        }
        None => own,
    };
    if node_labels.len() > labels::MAX_LABELS {
        return Err(OneError::invalid(format!(
            "a node has at most {} labels",
            labels::MAX_LABELS
        )));
    }
    let cap = deps
        .gates
        .capped(cx.workspace, "servers", deps.settings.max_servers)
        .await?;
    let token = crate::servers::new_enrolment_token();
    let id = format!("ent_{}", ulid::Ulid::new().to_string().to_lowercase());
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // The same lock as a server's creation: the limit cannot be raced.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('compute.servers:' || $1))")
        .bind(&workspace)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    let servers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_compute.servers WHERE workspace_id = $1 AND deleted_at IS NULL",
    )
    .bind(&workspace)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    let held = reserved(&mut tx, &workspace).await?;
    if servers + held + uses > cap {
        return Err(OneError::too_many(format!(
            "a team can have {cap} servers: {servers} exist and live enrolment tokens hold {held} \
             more; this token's {uses} would pass it"
        )));
    }
    let stored_policy = serde_json::to_value(&policy).map_err(OneError::internal)?;
    let expires_at: time::OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO p_compute.enrolment_tokens
             (id, workspace_id, name, token_hash, labels, group_name, policy, uses, expires_at,
              created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now() + make_interval(hours => $9), $10)
         RETURNING expires_at",
    )
    .bind(&id)
    .bind(&workspace)
    .bind(name)
    .bind(ever_one_auth::tokens::hash(&token))
    .bind(json!(node_labels))
    .bind(group)
    .bind(&stored_policy)
    .bind(i32::try_from(uses).unwrap_or(1))
    .bind(i32::try_from(hours).unwrap_or(24))
    .bind(cx.principal.account().map(|a| a.to_string()))
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&cx.principal, "compute.node_token_created")
            .in_workspace(cx.workspace)
            .target(format!("node_token:{id}"))
            .data(
                json!({ "name": name, "uses": uses, "labels": node_labels, "group": group,
                          "policy": stored_policy, "hours": hours }),
            ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({
        "id": id, "name": name, "token": token, "uses": uses, "used": 0,
        "expires_at": expires_at.format(&time::format_description::well_known::Rfc3339).ok(),
        "labels": node_labels, "group": group, "policy": stored_policy,
        "install": install(deps, &token),
    }))
}

fn view(r: &sqlx::postgres::PgRow) -> Value {
    let at = |key: &str| {
        r.try_get::<Option<time::OffsetDateTime>, _>(key)
            .ok()
            .flatten()
            .and_then(|t| {
                t.format(&time::format_description::well_known::Rfc3339)
                    .ok()
            })
    };
    json!({
        "id": r.try_get::<String, _>("id").unwrap_or_default(),
        "name": r.try_get::<String, _>("name").unwrap_or_default(),
        "uses": r.try_get::<i32, _>("uses").unwrap_or_default(),
        "used": r.try_get::<i32, _>("used").unwrap_or_default(),
        "labels": r.try_get::<Value, _>("labels").unwrap_or_default(),
        "group": r.try_get::<Option<String>, _>("group_name").unwrap_or_default(),
        "policy": r.try_get::<Value, _>("policy").unwrap_or_default(),
        "expires_at": at("expires_at"),
        "revoked_at": at("revoked_at"),
        "live": r.try_get::<bool, _>("live").unwrap_or_default(),
    })
}

async fn list(deps: &Deps, cx: &ActionContext, _input: &Value) -> Result<Value, OneError> {
    let rows = sqlx::query(
        "SELECT id, name, uses, used, labels, group_name, policy, expires_at, revoked_at,
                (revoked_at IS NULL AND expires_at > now() AND used < uses) AS live
           FROM p_compute.enrolment_tokens WHERE workspace_id = $1
          ORDER BY created_at DESC LIMIT 200",
    )
    .bind(cx.workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(json!({ "tokens": rows.iter().map(view).collect::<Vec<_>>() }))
}

async fn revoke(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let id = text(input, "id").ok_or_else(|| OneError::invalid("`id` is required"))?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let done = sqlx::query(
        "UPDATE p_compute.enrolment_tokens SET revoked_at = coalesce(revoked_at, now())
          WHERE id = $1 AND workspace_id = $2 RETURNING name",
    )
    .bind(id)
    .bind(cx.workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    if done.is_none() {
        return Err(OneError::NotFound(format!("no enrolment token `{id}`")));
    }
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&cx.principal, "compute.node_token_revoked")
            .in_workspace(cx.workspace)
            .target(format!("node_token:{id}")),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": id, "revoked": true }))
}

/// Enrols a new node with an enrolment token (`/agent/enroll`): uses it once and creates a `byo`
/// server carrying its labels, group labels and policy, with its own server token. `None` when
/// `presented` is no live token with a use left.
///
/// # Errors
/// Storage failures.
pub(crate) async fn enrol(deps: &Deps, presented: &str) -> Result<Option<Value>, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let row = sqlx::query(
        "SELECT id, workspace_id, name, labels, policy, created_by
           FROM p_compute.enrolment_tokens
          WHERE token_hash = $1 AND revoked_at IS NULL AND expires_at > now() AND used < uses
          FOR UPDATE",
    )
    .bind(ever_one_auth::tokens::hash(presented))
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let token_id: String = row.try_get("id").map_err(pg)?;
    let workspace: String = row.try_get("workspace_id").map_err(pg)?;
    let ws: ever_one_core::WorkspaceId = workspace
        .parse()
        .map_err(|_| OneError::internal("a token's workspace is not one"))?;
    // The same gates as when the token was made: a plan that lapsed since, or a team paused
    // since, enrols nothing.
    deps.gates.check(ws, GatedWork::ByoMeter).await?;
    deps.gates.check(ws, GatedWork::TaskStart).await?;
    let created_by: Option<String> = row.try_get("created_by").map_err(pg)?;
    let labels: Value = row.try_get("labels").map_err(pg)?;
    let policy: Value = row.try_get("policy").map_err(pg)?;
    // A use becomes a server: the count of servers and held uses stays the same, so the limit
    // the token was checked against still holds.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('compute.servers:' || $1))")
        .bind(&workspace)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    let suffix = ulid::Ulid::new().to_string().to_lowercase();
    let id = format!("srv_{suffix}");
    let name = format!("node-{}", &suffix[suffix.len() - 6..]);
    let token = crate::servers::new_server_token();
    sqlx::query(
        "INSERT INTO p_compute.servers
             (id, workspace_id, name, kind, token_hash, created_by, labels, policy)
         VALUES ($1, $2, $3, 'byo', $4, $5, $6, $7)",
    )
    .bind(&id)
    .bind(&workspace)
    .bind(&name)
    .bind(ever_one_auth::tokens::hash(&token))
    .bind(&created_by)
    .bind(&labels)
    .bind(&policy)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    crate::targets::insert_node(&mut tx, deps, &id, &workspace, &name, created_by.as_deref())
        .await?;
    sqlx::query("UPDATE p_compute.enrolment_tokens SET used = used + 1 WHERE id = $1")
        .bind(&token_id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&Principal::System, "compute.server_created")
            .in_workspace(ws)
            .target(format!("server:{id}"))
            .data(json!({ "kind": "byo", "enrolled_with": token_id })),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("compute:{workspace}"),
            "compute.server_created",
            json!({ "id": id, "enrolled_with": token_id }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(Some(json!({ "server": id, "token": token })))
}

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, $run:ident) => {
        action!($ty, $name, $desc, $perm, $destructive, $schema, $run, []);
    };
    // The last argument: where the answer holds values shown once (`Action::shown_once`).
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, $run:ident, [$($once:literal),*]) => {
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
            fn shown_once(&self) -> &'static [&'static str] {
                &[$($once),*]
            }
            async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
                $run(started(self.0.as_ref())?, cx, &input).await
            }
        }
    };
}

action!(
    CreateToken,
    "compute.node_tokens.create",
    "Make an enrolment token: install the agent with it on up to `uses` machines (1 by default) within `expires_in_hours` (24 by default, a week at most), and each becomes a server of the workspace with the token's `labels`, the labels its `group`'s selector requires, and its agent `policy` as the node's own level. Each use counts against the workspace's server limit until the token expires or is revoked. The token is shown once.",
    "compute:manage",
    false,
    json!({ "type": "object", "required": ["name"], "additionalProperties": false,
        "properties": {
            "name": { "type": "string" },
            "labels": { "type": "object", "additionalProperties": { "type": "string" } },
            "group": { "type": "string", "description": "A server group of the workspace" },
            "policy": crate::policy::level_schema(),
            "uses": { "type": "integer", "minimum": 1, "maximum": MAX_USES },
            "expires_in_hours": { "type": "integer", "minimum": 1, "maximum": MAX_HOURS } } }),
    create,
    // The token, and the install command that carries it.
    ["/token", "/install"]
);

action!(
    ListTokens,
    "compute.node_tokens.list",
    "List the workspace's enrolment tokens (never the tokens themselves): uses, expiry, labels, group, policy, and whether each still enrols.",
    "compute:read",
    false,
    json!({ "type": "object", "additionalProperties": false, "properties": {} }),
    list
);

action!(
    RevokeToken,
    "compute.node_tokens.revoke",
    "Revoke an enrolment token: it enrols no more machines (servers it enrolled stay) and its unused uses stop counting against the server limit.",
    "compute:manage",
    true,
    json!({ "type": "object", "required": ["id"], "additionalProperties": false,
        "properties": { "id": { "type": "string", "description": "The token's id (ent_…)" } } }),
    revoke
);

/// The enrolment token actions.
pub(crate) fn actions(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(CreateToken(deps.cloned())),
        Arc::new(ListTokens(deps.cloned())),
        Arc::new(RevokeToken(deps.cloned())),
    ]
}

async fn create_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.node_tokens.create", body)
        .await
        .map(Json)
}

async fn list_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.node_tokens.list", json!({}))
        .await
        .map(Json)
}

async fn revoke_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let mut input = Map::new();
    input.insert("id".into(), Value::String(id));
    h.run(&p, "compute.node_tokens.revoke", Value::Object(input))
        .await
        .map(Json)
}

pub(crate) fn router(h: targets::Http) -> Router {
    use axum::routing::{delete, get};
    Router::new()
        .route("/node-tokens", get(list_route).post(create_route))
        .route("/node-tokens/{id}", delete(revoke_route))
        .with_state(h)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::group_labels;
    use crate::labels::Selector;

    #[test]
    fn a_token_gives_the_labels_its_group_requires_or_is_refused() {
        let selector = Selector::parse("tier=prod,gpu,zone!=a,!spot").unwrap();
        let own: BTreeMap<String, String> = [("team".to_owned(), "web".to_owned())].into();
        let labels = group_labels(&selector, "prod", &own).unwrap();
        assert_eq!(labels["tier"], "prod");
        assert_eq!(labels["gpu"], "");
        assert_eq!(labels["team"], "web");
        assert!(!labels.contains_key("zone") && !labels.contains_key("spot"));

        let contradicting: BTreeMap<String, String> = [("zone".to_owned(), "a".to_owned())].into();
        assert!(group_labels(&selector, "prod", &contradicting).is_err());
        let system = Selector::parse("ever.arch=amd64").unwrap();
        assert!(group_labels(&system, "x86", &BTreeMap::new()).is_err());
    }
}
