//! Agent releases and their rollout (spec 025 / H04 decision 15).
//!
//! - **Publishing** (staff, scope `compute`): a version for an architecture on a channel, with the
//!   binary's address, SHA-256 and the release key's signature. It starts a rollout.
//! - **The rollout** (`compute.agent_rollout`, a durable program) updates the installation's
//!   eligible nodes in waves of one node, then 10 %, then the rest. A node is eligible when it is
//!   linked, follows the release's channel, is not pinned to another version, and runs another
//!   version. After each wave it waits for every node of the wave to come back linked with the
//!   new version; a wave that has not within the timeout (5 minutes by default) **halts** the
//!   rollout, naming the nodes. A halted rollout ends; publishing again starts a new one.
//! - **Per server** (`compute.servers.agent.set`): the channel it follows and an optional pin.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_node_proto::release::{CHANNELS, UpdateOrder, waves};
use ever_one_node_proto::{CommandRequest, NodeDispatcher as _};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_programs::{CANCEL, Flow, Program, SignalSpec, Spec, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::Row as _;

use crate::{Deps, pg, targets};

/// The program's kind.
pub(crate) const KIND: &str = "compute.agent_rollout";
const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, "compute:manage")];
/// How long a wave may take to report the new version, by default.
pub(crate) const WAVE_TIMEOUT: Duration = Duration::from_secs(300);

/// What the rollout remembers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RolloutState {
    pub(crate) rollout: String,
    pub(crate) channel: String,
    pub(crate) order: UpdateOrder,
    /// The wave sizes, fixed at the first plan.
    #[serde(default)]
    pub(crate) sizes: Vec<usize>,
    #[serde(default)]
    pub(crate) wave: usize,
    /// Nodes of earlier waves that came back with the new version.
    #[serde(default)]
    pub(crate) updated: Vec<String>,
    /// The wave in flight.
    #[serde(default)]
    pub(crate) current: Vec<String>,
    #[serde(default)]
    pub(crate) sent_at_ms: u64,
    /// The wave timeout, in seconds.
    pub(crate) timeout_s: u64,
}

/// The program.
pub(crate) struct AgentRollout(pub(crate) Deps);

fn now_ms(cx: &StepCx<'_>) -> u64 {
    u64::try_from(cx.now().unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
}

async fn record(
    deps: &Deps,
    rollout: &str,
    status: &str,
    wave: usize,
    nodes: &[String],
    reason: Option<&str>,
) -> Result<(), StepError> {
    sqlx::query(
        "UPDATE p_compute.agent_rollouts
            SET status = $2, wave = $3, nodes = $4, halted_reason = $5, updated_at = now()
          WHERE id = $1",
    )
    .bind(rollout)
    .bind(status)
    .bind(i32::try_from(wave).unwrap_or(i32::MAX))
    .bind(json!(nodes))
    .bind(reason)
    .execute(&deps.pool)
    .await
    .map(|_| ())
    .map_err(StepError::transient)
}

/// The installation's nodes this release would update now: on its channel, not pinned elsewhere,
/// and taking it by their agent policy (spec 025: a policy's pinned version holds a node,
/// and `approve-first` waits for a person's pin).
async fn eligible(deps: &Deps, state: &RolloutState) -> Result<Vec<String>, StepError> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, agent_pin FROM p_compute.servers
          WHERE deleted_at IS NULL AND revoked_at IS NULL AND agent_channel = $1
            AND (agent_pin IS NULL OR agent_pin = $2)
            AND coalesce(agent_version, '') <> $2
            AND link_mode IS NOT NULL AND last_seen_at > now() - interval '90 seconds'
            AND coalesce(facts->>'arch', '') IN ($3, '')
          ORDER BY id",
    )
    .bind(&state.channel)
    .bind(&state.order.version)
    .bind(&state.order.arch)
    .fetch_all(&deps.pool)
    .await
    .map_err(StepError::transient)?;
    let ids: Vec<String> = rows.iter().map(|(id, _)| id.clone()).collect();
    let policies = crate::policy::effective_many(deps, &ids)
        .await
        .map_err(|e| StepError::transient(e.to_string()))?;
    Ok(rows
        .into_iter()
        .filter(|(id, pin)| {
            policies.get(id).is_none_or(|r| {
                crate::policy::takes_release(&r.policy, pin.as_deref(), &state.order.version)
            })
        })
        .map(|(id, _)| id)
        .collect())
}

/// Whether the wave in flight came back with the new version; halts it after the timeout.
async fn watch(deps: &Deps, cx: &StepCx<'_>, state: &mut RolloutState) -> StepResult {
    let healthy: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM p_compute.servers
              WHERE id = ANY($1) AND agent_version = $2
                AND link_mode IS NOT NULL AND last_seen_at > now() - interval '90 seconds'",
    )
    .bind(&state.current)
    .bind(&state.order.version)
    .fetch_all(&deps.pool)
    .await
    .map_err(StepError::transient)?;
    if healthy.len() == state.current.len() {
        state.updated.append(&mut state.current);
        state.wave += 1;
        return Ok(Flow::next("plan"));
    }
    let waited = now_ms(cx).saturating_sub(state.sent_at_ms);
    if waited >= state.timeout_s.saturating_mul(1000) {
        let missing: Vec<&String> = state
            .current
            .iter()
            .filter(|n| !healthy.contains(n))
            .collect();
        let reason = format!(
            "wave {} halted: {} did not come back with {} within {} s",
            state.wave + 1,
            missing
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            state.order.version,
            state.timeout_s
        );
        record(
            deps,
            &state.rollout,
            "halted",
            state.wave,
            &state.current,
            Some(&reason),
        )
        .await?;
        return Flow::done(&json!({ "rollout": state.rollout, "halted": reason }));
    }
    Ok(Flow::sleep(cx.now(), Duration::from_secs(5)))
}

#[async_trait]
impl Program for AgentRollout {
    const KIND: &'static str = KIND;
    type State = RolloutState;

    fn spec(&self) -> Spec {
        Spec {
            start: "plan",
            group: Some("agent-rollout"),
            signals: SIGNALS,
            max_attempts: 5,
            hard_deadline: Some(Duration::from_hours(24)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut RolloutState) -> StepResult {
        let deps = &self.0;
        match cx.label() {
            "plan" => {
                let mut nodes = eligible(deps, state).await?;
                nodes.retain(|n| !state.updated.contains(n));
                if state.sizes.is_empty() {
                    state.sizes = waves(nodes.len());
                }
                let Some(size) = state
                    .sizes
                    .get(state.wave)
                    .copied()
                    .filter(|_| !nodes.is_empty())
                else {
                    record(
                        deps,
                        &state.rollout,
                        "done",
                        state.wave,
                        &state.updated,
                        None,
                    )
                    .await?;
                    return Flow::done(
                        &json!({ "rollout": state.rollout, "updated": state.updated }),
                    );
                };
                nodes.truncate(size);
                state.current = nodes;
                record(
                    deps,
                    &state.rollout,
                    "running",
                    state.wave,
                    &state.current,
                    None,
                )
                .await?;
                Ok(Flow::next("send"))
            }
            "send" => {
                let dispatcher = crate::link::Dispatcher(deps.links.clone());
                let payload = serde_json::to_value(&state.order).map_err(StepError::permanent)?;
                for server in &state.current {
                    let key = format!("rollout:{}:{server}", state.rollout);
                    let request = CommandRequest::new(
                        ever_one_node_proto::command::AGENT_UPDATE,
                        payload.clone(),
                        key,
                    );
                    // A node that refuses or cannot be reached does not come back with the new
                    // version: the wave's watch halts the rollout on it.
                    if let Err(e) = dispatcher.send(server, request).await {
                        tracing::warn!(%server, error = %e, "compute: a node did not take the update");
                    }
                }
                state.sent_at_ms = now_ms(cx);
                Ok(Flow::next("watch"))
            }
            "watch" => watch(deps, cx, state).await,
            other => Err(StepError::permanent(format!(
                "{KIND} has no step `{other}`"
            ))),
        }
    }
}

fn started(deps: Option<&Deps>) -> Result<&Deps, OneError> {
    deps.ok_or_else(|| OneError::NotConfigured("the compute plugin is not started".into()))
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Writes a release (one per version, channel and architecture).
async fn insert_release(
    tx: &mut sqlx::PgConnection,
    release: &str,
    channel: &str,
    order: &UpdateOrder,
    by: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_compute.agent_releases
             (id, version, channel, arch, url, sha256, signature, min_from, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(release)
    .bind(&order.version)
    .bind(channel)
    .bind(&order.arch)
    .bind(&order.url)
    .bind(order.sha256.to_ascii_lowercase())
    .bind(&order.signature)
    .bind(&order.min_from)
    .bind(by)
    .execute(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => OneError::Conflict(format!(
            "{} for {} is already on {channel}",
            order.version, order.arch
        )),
        _ => pg(e),
    })?;
    Ok(())
}

async fn publish(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    deps.staff
        .require(&cx.principal, targets::STAFF_SCOPE)
        .await?;
    let channel = text(input, "channel").unwrap_or("stable");
    if !CHANNELS.contains(&channel) {
        return Err(OneError::invalid("`channel` is `stable`, `beta` or `edge`"));
    }
    let mut order_value = input.clone();
    if let Some(map) = order_value.as_object_mut() {
        map.remove("channel");
    }
    let order: UpdateOrder = serde_json::from_value(order_value)
        .map_err(|e| OneError::invalid(format!("the release: {e}")))?;
    if !order.url.starts_with("https://") && !order.url.starts_with("http://") {
        return Err(OneError::invalid("`url` is an http(s) address"));
    }
    if order.sha256.len() != 64 || !order.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(OneError::invalid("`sha256` is 64 hex digits"));
    }
    let Some(programs) = deps.programs.as_ref() else {
        return Err(OneError::NotConfigured(
            "durable programs are not composed".into(),
        ));
    };
    let release = format!("rel_{}", ulid::Ulid::new().to_string().to_lowercase());
    let rollout = format!("rlo_{}", ulid::Ulid::new().to_string().to_lowercase());
    let by = cx.principal.account().map(|a| a.to_string());
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    insert_release(&mut tx, &release, channel, &order, by.as_deref()).await?;
    sqlx::query(
        "INSERT INTO p_compute.agent_rollouts (id, release_id, status) VALUES ($1, $2, 'running')",
    )
    .bind(&rollout)
    .bind(&release)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let state = RolloutState {
        rollout: rollout.clone(),
        channel: channel.to_owned(),
        order: order.clone(),
        sizes: Vec::new(),
        wave: 0,
        updated: Vec::new(),
        current: Vec::new(),
        sent_at_ms: 0,
        timeout_s: deps
            .settings
            .rollout_wave_timeout_s
            .unwrap_or(WAVE_TIMEOUT.as_secs()),
    };
    let program = programs
        .start::<AgentRollout>(
            &mut tx,
            Some(&rollout),
            &state,
            ever_one_programs::StartOptions {
                workspace: None,
                created_by: by.clone(),
                on_conflict: None,
            },
        )
        .await?;
    sqlx::query("UPDATE p_compute.agent_rollouts SET program_id = $2 WHERE id = $1")
        .bind(&rollout)
        .bind(program.id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&cx.principal, "compute.agent_released")
            .target(format!("agent-release:{release}"))
            .data(json!({ "version": order.version, "channel": channel, "arch": order.arch, "rollout": rollout })),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "release": release, "rollout": rollout, "program": program.id.as_str() }))
}

async fn rollouts(deps: &Deps, cx: &ActionContext, _input: &Value) -> Result<Value, OneError> {
    deps.staff
        .require(&cx.principal, targets::STAFF_SCOPE)
        .await?;
    let rows = sqlx::query(
        "SELECT r.id, r.status, r.wave, r.nodes, r.halted_reason, r.program_id, r.started_at,
                a.version, a.channel, a.arch
           FROM p_compute.agent_rollouts r JOIN p_compute.agent_releases a ON a.id = r.release_id
          ORDER BY r.started_at DESC LIMIT 50",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| -> Result<Value, sqlx::Error> {
            Ok(json!({
                "id": r.try_get::<String, _>("id")?,
                "status": r.try_get::<String, _>("status")?,
                "wave": r.try_get::<i32, _>("wave")? + 1,
                "nodes": r.try_get::<Value, _>("nodes")?,
                "halted_reason": r.try_get::<Option<String>, _>("halted_reason")?,
                "program": r.try_get::<Option<String>, _>("program_id")?,
                "version": r.try_get::<String, _>("version")?,
                "channel": r.try_get::<String, _>("channel")?,
                "arch": r.try_get::<String, _>("arch")?,
            }))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
        .map_err(pg)
}

async fn set_agent(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let server = text(input, "server").ok_or_else(|| OneError::invalid("`server` is required"))?;
    let channel = text(input, "channel");
    if channel.is_some_and(|c| !CHANNELS.contains(&c)) {
        return Err(OneError::invalid("`channel` is `stable`, `beta` or `edge`"));
    }
    // `pin`: a version, or null to follow the channel again; absent leaves it as it is.
    let pin = match input.get("pin") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(v)) if !v.trim().is_empty() && v.len() <= 32 => {
            Some(Some(v.trim().to_owned()))
        }
        Some(_) => return Err(OneError::invalid("`pin` is a version, or null")),
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let row = sqlx::query(
        "UPDATE p_compute.servers
            SET agent_channel = coalesce($3, agent_channel),
                agent_pin = CASE WHEN $4 THEN $5 ELSE agent_pin END
          WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL
          RETURNING agent_channel, agent_pin",
    )
    .bind(server)
    .bind(cx.workspace.to_string())
    .bind(channel)
    .bind(pin.is_some())
    .bind(pin.clone().flatten())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("server {server}")))?;
    let (channel, pin): (String, Option<String>) = (
        row.try_get("agent_channel").map_err(pg)?,
        row.try_get("agent_pin").map_err(pg)?,
    );
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&cx.principal, "compute.servers_agent_set")
            .in_workspace(cx.workspace)
            .target(format!("server:{server}"))
            .data(json!({ "channel": channel, "pin": pin })),
    )
    .await
    .map_err(OneError::from)?;
    crate::servers::announce(&mut tx, &cx.workspace.to_string(), server).await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "server": server, "channel": channel, "pin": pin }))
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
    PublishRelease,
    "compute.agent.releases.publish",
    "Publish a node agent release on a channel and roll it out in waves (one node, 10 %, the rest), halting a wave whose nodes do not come back with the new version. Staff only.",
    "compute:read",
    false,
    json!({ "type": "object", "required": ["version", "arch", "url", "sha256", "signature"], "additionalProperties": false,
        "properties": {
            "version": { "type": "string" },
            "channel": { "type": "string", "enum": ["stable", "beta", "edge"] },
            "arch": { "type": "string", "description": "x86_64 or aarch64" },
            "url": { "type": "string", "description": "Where the binary is" },
            "sha256": { "type": "string", "description": "The binary's SHA-256 (hex)" },
            "signature": { "type": "string", "description": "The release key's Ed25519 signature (base64)" },
            "min_from": { "type": "string", "description": "Older agents step through this version first" } } }),
    publish
);

action!(
    ListRollouts,
    "compute.agent.rollouts.list",
    "List the newest agent rollouts: version, channel, status (running, halted, done), the wave and its nodes, and why a halted one stopped. Staff only.",
    "compute:read",
    false,
    json!({ "type": "object", "additionalProperties": false, "properties": {} }),
    rollouts
);

action!(
    SetAgent,
    "compute.servers.agent.set",
    "Set the release channel a server's agent follows (`stable`, `beta`, `edge`) and pin it to a version (null follows the channel again).",
    "compute:manage",
    false,
    json!({ "type": "object", "required": ["server"], "additionalProperties": false,
        "properties": {
            "server": { "type": "string", "description": "The server's id (srv_…)" },
            "channel": { "type": "string", "enum": ["stable", "beta", "edge"] },
            "pin": { "type": ["string", "null"] } } }),
    set_agent
);

/// The release and rollout actions.
pub(crate) fn actions(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(PublishRelease(deps.cloned())),
        Arc::new(ListRollouts(deps.cloned())),
        Arc::new(SetAgent(deps.cloned())),
    ]
}

async fn publish_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.agent.releases.publish", body)
        .await
        .map(Json)
}

async fn rollouts_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.agent.rollouts.list", json!({}))
        .await
        .map(Json)
}

async fn agent_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let mut input = match body {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    input.insert("server".into(), Value::String(server));
    h.run(&p, "compute.servers.agent.set", Value::Object(input))
        .await
        .map(Json)
}

/// The release routes, to merge into the plugin's router.
pub(crate) fn router(h: targets::Http) -> Router {
    Router::new()
        .route("/agent-releases", axum::routing::post(publish_route))
        .route("/agent-rollouts", axum::routing::get(rollouts_route))
        .route("/servers/{server}/agent", axum::routing::put(agent_route))
        .with_state(h)
}
