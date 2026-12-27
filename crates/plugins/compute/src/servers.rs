//! Servers (spec 004 §1, FR-010; rules R120, R123): **BYO** (the team installs the agent on a
//! machine of theirs), **managed** (created in the installation's cloud account) and **cloud**
//! (created in a team's connected cloud with its token).
//!
//! Every server runs the runner agent (`ever-one connect`), which authenticates with its server
//! token (stored as a SHA-256 hash), heartbeats, and long-polls for jobs of the runner
//! `byo:<server id>` — so a team or project selects a server exactly like any other runner.
//! Jobs travel through the database (their environment sealed at rest, cleared once delivered), so
//! a job started by the worker reaches an agent connected to any API instance.
//!
//! Metering (spec 001 D18, spec 013): every five minutes each online server's time since it was
//! last metered is published — BYO servers → `compute.byo_minutes`; connected-cloud nodes →
//! `compute.byo_node_minutes` with their cluster (`cloud:<provider>`); managed →
//! `compute.node_minutes` (weighted by size, in small-server minutes, R123). Each connected cloud's
//! presence is reported hourly → `compute.cluster_managed`, so billing charges its control plane
//! (a $10 minimum per cluster per period).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Json, Router};
use ever_one_billing_api::GatedWork;
use ever_one_cloud_api::{Credentials, ServerRequest};
use ever_one_core::{OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_runner_api::{EndedReason, JobHandle, JobSpec, JobState, Runner, RunnerResolver};
use ever_one_tenancy::Access;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::{Deps, pg};

/// The runner-id prefix for servers.
pub(crate) const PREFIX: &str = "byo:";
/// The metering job.
pub(crate) const METER_JOB: &str = "compute.meter";
/// What a small server costs per month (the unit node minutes are weighted in).
const SMALL_MONTHLY_MINOR: i64 = 600;
/// What a server's own token starts with (spec 081): the assistant's scrubbing hides it by
/// its whole shape (`ever_one_secrets_api::redact`). Tokens issued before have no prefix and keep
/// working: a server is found by the hash of the whole token, and its agent keeps the token as
/// it is given.
pub(crate) const SERVER_TOKEN_PREFIX: &str = "osrv_";
/// What a single-use enrolment token starts with: a server's (cloud-init, a bootstrap) or an
/// agent's for a target. Like [`SERVER_TOKEN_PREFIX`], for tokens minted from now on.
pub(crate) const ENROLMENT_PREFIX: &str = "oenr_";

/// A new server token: [`SERVER_TOKEN_PREFIX`] and 32 random bytes.
pub(crate) fn new_server_token() -> String {
    format!("{SERVER_TOKEN_PREFIX}{}", ever_one_auth::tokens::generate())
}

/// A new single-use enrolment token: [`ENROLMENT_PREFIX`] and 32 random bytes.
pub(crate) fn new_enrolment_token() -> String {
    format!("{ENROLMENT_PREFIX}{}", ever_one_auth::tokens::generate())
}

fn api(e: sqlx::Error) -> ApiError {
    ApiError::from(pg(e))
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", ulid::Ulid::new().to_string().to_lowercase())
}

// The machine's id at its provider is shown for a machine in the team's own account (an adopted
// `byo` server, a `cloud` one), not for a `managed` server's, which is in the installation's
// account.
const COLUMNS: &str = "id, name, kind, provider, \
    CASE WHEN kind = 'managed' THEN NULL ELSE provider_ref END AS provider_ref, \
    size, region, ipv4, info, created_at, last_seen_at, \
    deleted_at, CASE WHEN deleted_at IS NOT NULL THEN 'deleted' \
         WHEN last_seen_at IS NULL THEN 'pending' \
         WHEN last_seen_at > now() - interval '90 seconds' THEN 'online' ELSE 'offline' END AS status, \
    facts, agent_version, agent_channel, agent_pin, link_at, cert_serial IS NOT NULL AS certified, cert_not_after, \
    revoked_at, \
    (SELECT COALESCE(jsonb_agg(jsonb_build_object('probe', f.probe, 'status', f.status, \
         'since', f.first_at, 'detail', f.detail) ORDER BY f.probe), '[]'::jsonb) \
       FROM p_compute.host_findings f WHERE f.server_id = p_compute.servers.id AND f.counted) \
       AS findings, labels, roles, CASE WHEN link_mode IS NOT NULL AND last_seen_at > now() - interval '90 seconds' \
         THEN link_mode ELSE 'offline' END AS link_mode";

fn view(r: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    let id: String = r.try_get("id")?;
    let ts = |v: Option<OffsetDateTime>| {
        v.and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
    };
    Ok(json!({
        "id": id,
        "runner": format!("{PREFIX}{id}"),
        "name": r.try_get::<String, _>("name")?,
        "kind": r.try_get::<String, _>("kind")?,
        "provider": r.try_get::<Option<String>, _>("provider")?,
        "provider_ref": r.try_get::<Option<String>, _>("provider_ref")?,
        "size": r.try_get::<Option<String>, _>("size")?,
        "region": r.try_get::<Option<String>, _>("region")?,
        "ipv4": r.try_get::<Option<String>, _>("ipv4")?,
        "info": r.try_get::<Value, _>("info")?,
        // The node's facts and its link (spec 025 / H04): `ws`, `long-poll` or `offline`.
        "facts": r.try_get::<Value, _>("facts")?,
        "link": {
            "mode": r.try_get::<String, _>("link_mode")?,
            "since": ts(r.try_get("link_at")?),
            "agent_version": r.try_get::<Option<String>, _>("agent_version")?,
        },
        // The release channel the agent follows and its pin (decision 15).
        "agent": {
            "channel": r.try_get::<String, _>("agent_channel")?,
            "pin": r.try_get::<Option<String>, _>("agent_pin")?,
        },
        // The node's identity (decisions 8, 8a): its certificate's end, and a revocation.
        "identity": {
            "certified": r.try_get::<bool, _>("certified")?,
            "certificate_until": ts(r.try_get("cert_not_after")?),
            "revoked_at": ts(r.try_get("revoked_at")?),
        },
        // Host findings that count (decision 17a): what the agent's probes found for 30 s.
        "findings": r.try_get::<Value, _>("findings")?,
        // The labels a person set and the roles (decision 18); the node target adds `ever.*`.
        "labels": r.try_get::<Value, _>("labels")?,
        "roles": r.try_get::<Vec<String>, _>("roles")?,
        "status": r.try_get::<String, _>("status")?,
        "created_at": ts(Some(r.try_get("created_at")?)),
        "last_seen_at": ts(r.try_get("last_seen_at")?),
    }))
}

/// Whether `id` is a live server of `workspace` (selection validation).
pub(crate) async fn belongs(deps: &Deps, workspace: &str, runner: &str) -> Result<bool, OneError> {
    let Some(id) = runner.strip_prefix(PREFIX) else {
        return Ok(false);
    };
    Ok(sqlx::query(
        "SELECT 1 FROM p_compute.servers WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(workspace)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    .is_some())
}

/// The runner ids of a workspace's live servers.
pub(crate) async fn runner_ids(
    deps: &Deps,
    workspace: ever_one_core::WorkspaceId,
) -> Result<Vec<String>, OneError> {
    Ok(sqlx::query(
        "SELECT id FROM p_compute.servers WHERE workspace_id = $1 AND deleted_at IS NULL
          ORDER BY created_at",
    )
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?
    .iter()
    .filter_map(|r| r.try_get::<String, _>("id").ok())
    .map(|id| format!("{PREFIX}{id}"))
    .collect())
}

// ── the team's API ──────────────────────────────────────────────────────────

pub(crate) async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Value>>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:read").await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_compute.servers
          WHERE workspace_id = $1 AND deleted_at IS NULL ORDER BY created_at"
    )))
    .bind(a.workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    rows.iter()
        .map(view)
        .collect::<Result<Vec<_>, _>>()
        .map(Json)
        .map_err(api)
}

/// `GET /v1/compute/servers/{id}`: one server of the team, as the list shows it.
pub(crate) async fn get_one(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:read").await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_compute.servers
          WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL"
    )))
    .bind(&id)
    .bind(a.workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(api)?
    .ok_or_else(|| ApiError::not_found("no such server"))?;
    view(&row).map(Json).map_err(api)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryQuery {
    /// How many events, newest first (default 50, at most 200).
    #[serde(default)]
    limit: Option<i64>,
}

/// `GET /v1/compute/servers/{id}/link-history`: when the server's link came up, went down or
/// was refused, and why, newest first.
pub(crate) async fn link_history(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<HistoryQuery>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:read").await?;
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_compute.servers
                         WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL)",
    )
    .bind(&id)
    .bind(a.workspace.to_string())
    .fetch_one(&deps.pool)
    .await
    .map_err(api)?;
    if !owned {
        return Err(ApiError::not_found("no such server"));
    }
    let limit = q.limit.unwrap_or(50).clamp(1, crate::link::HISTORY_KEPT);
    let rows = sqlx::query(
        "SELECT event, mode, reason, boot_id, agent_version, at
           FROM p_compute.server_link_events WHERE server_id = $1 ORDER BY id DESC LIMIT $2",
    )
    .bind(&id)
    .bind(limit)
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    let ts = |v: Option<OffsetDateTime>| {
        v.and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
    };
    let events = rows
        .iter()
        .map(|r| -> Result<Value, sqlx::Error> {
            Ok(json!({
                "event": r.try_get::<String, _>("event")?,
                "mode": r.try_get::<Option<String>, _>("mode")?,
                "reason": r.try_get::<String, _>("reason")?,
                "boot": r.try_get::<Option<String>, _>("boot_id")?,
                "agent_version": r.try_get::<Option<String>, _>("agent_version")?,
                "at": ts(Some(r.try_get("at")?)),
            }))
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(api)?;
    Ok(Json(json!({ "server": id, "events": events })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Create {
    name: String,
    /// `byo` (default), `managed` or `cloud`.
    #[serde(default)]
    kind: Option<String>,
    /// The cloud provider (managed and cloud servers).
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    region: Option<String>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

/// What the agent's container needs on a node (spec 025 / H04 decision 1): root (the engine
/// socket and its token directory), the engine's socket, the host's root read-only for its facts,
/// and a volume for its state.
pub(crate) const AGENT_MOUNTS: &str = "--user 0 -v /var/run/docker.sock:/var/run/docker.sock \
     -v /:/host:ro -e ONE_AGENT_HOST_ROOT=/host \
     -v ever-one-agent:/var/lib/ever-one -e ONE_AGENT_STATE=/var/lib/ever-one";

fn install(deps: &Deps, token: &str) -> Value {
    let url = &deps.public_url;
    json!({
        "docker": format!(
            "docker run -d --restart unless-stopped --name ever-one-agent {AGENT_MOUNTS} \
             -e ONE_AGENT_URL={url} -e ONE_AGENT_TOKEN={token} {} connect",
            deps.settings.agent_image
        ),
        "binary": format!("ONE_AGENT_URL={url} ONE_AGENT_TOKEN={token} ever-one connect"),
        // The agent alone, without the platform (`ever-node`, crates/node).
        "node": format!("ONE_AGENT_URL={url} ONE_AGENT_TOKEN={token} ever-node connect"),
    })
}

/// Cloud-init for a server the platform creates. It carries only a **single-use enrolment token**
/// (cloud metadata is readable from inside the machine); the agent exchanges it for the real token
/// on first connect and keeps that in a volume. Containers are cut off from the metadata address
/// on every boot.
fn user_data(deps: &Deps, enroll: &str) -> String {
    // Created before Docker starts (Docker keeps an existing DOCKER-USER chain), on every boot.
    let unit = "[Unit]\\nDescription=Cut containers off from cloud metadata\\nBefore=docker.service\\n\
                [Service]\\nType=oneshot\\nExecStart=/bin/sh -c '/usr/sbin/iptables -N DOCKER-USER \
                2>/dev/null; /usr/sbin/iptables -I DOCKER-USER -d 169.254.169.254 -j DROP'\\n\
                [Install]\\nWantedBy=multi-user.target\\n";
    format!(
        "#cloud-config\nruncmd:\n  - printf '{unit}' > /etc/systemd/system/ever-one-metadata.service\n  \
         - systemctl enable --now ever-one-metadata.service\n  - curl -fsSL https://get.docker.com \
         | sh\n  - docker run -d --restart unless-stopped --name ever-one-agent {AGENT_MOUNTS} \
         -e ONE_AGENT_URL={} -e ONE_AGENT_ENROLL={enroll} {} connect\n",
        deps.public_url, deps.settings.agent_image
    )
}

/// A team's credentials for a cloud, read on the caller's connection (creation holds the plugin's
/// connection in its transaction; under per-plugin database roles a second one may never come).
async fn credentials(
    deps: &Deps,
    conn: &mut sqlx::PgConnection,
    workspace: &str,
    kind: &str,
    provider: &str,
) -> Result<Credentials, OneError> {
    if kind == "managed" {
        return Ok(Credentials::Platform);
    }
    let sealed: String = sqlx::query(
        "SELECT token_sealed FROM p_compute.clouds WHERE workspace_id = $1 AND provider = $2",
    )
    .bind(workspace)
    .bind(provider)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::invalid(format!("connect a {provider} account first")))?
    .try_get("token_sealed")
    .map_err(pg)?;
    let token = deps
        .sealer
        .open_str(&sealed, &format!("compute:cloud:{workspace}:{provider}"))
        .map_err(|e| OneError::internal(e.to_string()))?;
    Ok(Credentials::Token(token))
}

/// [`credentials`] on a connection of its own.
async fn credentials_now(
    deps: &Deps,
    workspace: &str,
    kind: &str,
    provider: &str,
) -> Result<Credentials, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    credentials(deps, &mut conn, workspace, kind, provider).await
}

/// A server to create: the REST body, or the input of `compute.servers.create` (spec 081).
#[derive(Debug, Default)]
pub(crate) struct NewServer {
    pub(crate) name: String,
    /// `byo` (default), `managed` or `cloud`.
    pub(crate) kind: Option<String>,
    /// The cloud provider (managed and cloud servers); for a `byo` server, the provider of the
    /// machine it was adopted from (never called: see [`deletes_at_provider`]).
    pub(crate) provider: Option<String>,
    pub(crate) size: Option<String>,
    pub(crate) region: Option<String>,
    /// The provider's id of a machine that exists already (a `byo` server adopted from a
    /// connected account).
    pub(crate) provider_ref: Option<String>,
    /// Labels set with the server (the same rules as `compute.servers.labels.set`).
    pub(crate) labels: serde_json::Map<String, Value>,
    /// The caller's key: a second creation with the same key and the same input answers the same
    /// server, without its token; with another input it is refused.
    pub(crate) request_key: Option<String>,
}

impl From<Create> for NewServer {
    fn from(body: Create) -> Self {
        Self {
            name: body.name,
            kind: body.kind,
            provider: body.provider,
            size: body.size,
            region: body.region,
            ..Self::default()
        }
    }
}

/// What a creation answered.
#[derive(Debug)]
pub(crate) struct Made {
    pub(crate) id: String,
    /// The server's node target (`tgt_…`).
    pub(crate) target: String,
    /// The token, shown once: a `byo` server created now. `None` for a platform-created server
    /// (it gets an enrolment token through its cloud-init) and for a repeated request key.
    pub(crate) token: Option<String>,
    /// Whether the request key named a server created before.
    pub(crate) repeated: bool,
}

impl Made {
    /// The answer: the token and the install command once, `null` otherwise.
    pub(crate) fn answer(&self, deps: &Deps) -> Value {
        json!({
            "id": self.id,
            "runner": format!("{PREFIX}{}", self.id),
            "token": self.token,
            "install": self.token.as_deref().map(|t| install(deps, t)),
        })
    }
}

/// The node target of server `id` ([`crate::targets::insert_node`]'s id).
fn target_of(id: &str) -> String {
    format!("tgt_{}", id.strip_prefix("srv_").unwrap_or(id))
}

/// The machine to delete at its provider when server `kind` is removed: one the platform or a
/// connected cloud made (`managed`, `cloud`). A `byo` server is the team's machine, adopted ones
/// too (spec 081 A-H60-4: they keep their provider and id), so removing it calls no provider.
fn deletes_at_provider(
    kind: &str,
    provider: Option<String>,
    reference: Option<String>,
) -> Option<(String, String)> {
    match (kind, provider, reference) {
        ("byo", _, _) => None,
        (_, Some(provider), Some(reference)) => Some((provider, reference)),
        _ => None,
    }
}

/// The fields of a creation's input a request key stands for, in the order its fingerprint lists
/// them.
const KEYED: [&str; 7] = [
    "name",
    "kind",
    "provider",
    "size",
    "region",
    "provider_ref",
    "labels",
];

/// What a request key stands for: each field of the creation's input ([`KEYED`]) hashed on its
/// own (`name:<hash>,kind:<hash>,…`, the labels in any order), so a key used again with another
/// input is told apart and the fields that differ can be named without showing a value.
fn fingerprint(s: &NewServer) -> String {
    let labels: BTreeMap<&String, &Value> = s.labels.iter().collect();
    let values = [
        json!(s.name),
        json!(s.kind.as_deref().unwrap_or("byo")),
        json!(s.provider),
        json!(s.size),
        json!(s.region),
        json!(s.provider_ref),
        json!(labels),
    ];
    KEYED
        .iter()
        .zip(values)
        .map(|(field, value)| {
            format!(
                "{field}:{}",
                ever_one_auth::tokens::hash(&value.to_string())
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The fields of [`KEYED`] whose hashes differ between two fingerprints. Empty when `before` lists
/// no field (none is stored, or it was written whole, before the fields were hashed on their own).
fn differing(before: &str, now: &str) -> Vec<&'static str> {
    let fields = |print: &str| -> BTreeMap<String, String> {
        print
            .split(',')
            .filter_map(|part| part.split_once(':'))
            .map(|(field, hash)| (field.to_owned(), hash.to_owned()))
            .collect()
    };
    let (before, now) = (fields(before), fields(now));
    if before.is_empty() {
        return Vec::new();
    }
    KEYED
        .into_iter()
        .filter(|field| before.get(*field) != now.get(*field))
        .collect()
}

/// The refusal of a request key used before with another input: it names the fields that differ,
/// never a value (neither input's, nor the key), so a caller that builds its keys can act on it.
fn reused(fields: &[&str]) -> OneError {
    let named: Vec<String> = fields.iter().map(|f| format!("`{f}`")).collect();
    OneError::conflict(if named.is_empty() {
        "this request_key made a server from another input: send that input again with it, or use \
         another key"
            .to_owned()
    } else {
        format!(
            "this request_key made a server from another input (it differs in {}): send that \
             input again with it, or use another key",
            named.join(", ")
        )
    })
}

/// The live server a request key named before, if any.
///
/// # Errors
/// The key was used with another input (409, naming the fields that differ), or storage.
async fn keyed(
    conn: &mut sqlx::PgConnection,
    ws: &str,
    key: &str,
    fingerprint: &str,
) -> Result<Option<String>, OneError> {
    let Some(row) = sqlx::query(
        "SELECT id, request_fingerprint FROM p_compute.servers
          WHERE workspace_id = $1 AND request_key = $2 AND deleted_at IS NULL",
    )
    .bind(ws)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    else {
        return Ok(None);
    };
    let used_for: Option<String> = row.try_get("request_fingerprint").map_err(pg)?;
    let used_for = used_for.unwrap_or_default();
    if used_for != fingerprint {
        return Err(reused(&differing(&used_for, fingerprint)));
    }
    Ok(Some(row.try_get("id").map_err(pg)?))
}

/// The providers installed here, sorted: the clouds, and the providers of connected accounts.
/// A server's `provider` names one of them.
pub(crate) fn known_providers(deps: &Deps) -> Vec<String> {
    let mut known: Vec<String> = deps
        .clouds
        .all()
        .iter()
        .map(|c| c.id().to_owned())
        .chain(deps.accounts.ids().into_iter().map(str::to_owned))
        .collect();
    known.sort_unstable();
    known.dedup();
    known
}

/// Refuses a `provider` that is not installed here, naming the installed ones (never echoing the
/// input).
fn check_provider(deps: &Deps, provider: &str) -> Result<(), OneError> {
    let known = known_providers(deps);
    if known.iter().any(|k| k == provider) {
        return Ok(());
    }
    Err(OneError::invalid(if known.is_empty() {
        "`provider` names a provider installed here, and none is".to_owned()
    } else {
        format!(
            "`provider` is not a provider installed here: one of {}",
            known.join(", ")
        )
    }))
}

/// The REST route `POST /v1/compute/servers`: [`make`] with the body.
pub(crate) async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Create>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:manage").await?;
    let made = make(&deps, &a, body.into()).await?;
    Ok((StatusCode::CREATED, Json(made.answer(&deps))))
}

/// Creates a server: the REST route and the action `compute.servers.create` run this.
///
/// # Errors
/// An invalid name, kind or label, the plan's gates and limit, the cloud's answer, a request key
/// used for another server (409), storage.
#[allow(
    clippy::too_many_lines,
    reason = "one linear creation: checks, the cloud call, the row, the one-time answer"
)]
pub(crate) async fn make(deps: &Deps, a: &Access, body: NewServer) -> Result<Made, OneError> {
    if !valid_name(&body.name) {
        return Err(OneError::invalid(
            "a server name is 1–63 lowercase letters, digits and hyphens",
        ));
    }
    let kind = body.kind.as_deref().unwrap_or("byo");
    if body.provider_ref.is_some() && (kind != "byo" || body.provider.is_none()) {
        return Err(OneError::invalid(
            "`provider_ref` names a machine that exists already: a `byo` server with its `provider`",
        ));
    }
    // The provider an adopted machine is at is one installed here: it becomes the server's
    // `ever.provider`. A `managed` or `cloud` one is checked below.
    if body.provider_ref.is_some()
        && let Some(provider) = &body.provider
    {
        check_provider(deps, provider)?;
    }
    let labels = crate::labels::apply(&BTreeMap::new(), &body.labels).map_err(OneError::invalid)?;
    let ws = a.workspace.to_string();
    let print = body.request_key.as_ref().map(|_| fingerprint(&body));
    // A repeated key answers the server it made, before the gates and the limit: it adds none.
    if let (Some(key), Some(fp)) = (&body.request_key, &print) {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        if let Some(id) = keyed(&mut conn, &ws, key, fp).await? {
            return Ok(Made {
                target: target_of(&id),
                id,
                token: None,
                repeated: true,
            });
        }
    }
    // R120: BYO servers and connected clouds are a paid feature; managed servers are metered work.
    let work = match kind {
        "managed" => GatedWork::ManagedServer,
        "cloud" => GatedWork::ByoCloud,
        _ => GatedWork::ByoMeter,
    };
    deps.gates.check(a.workspace, work).await?;
    // Adding a server is starting work: a paused or held team adds none.
    deps.gates.check(a.workspace, GatedWork::TaskStart).await?;
    // R32: the lower of the plan's `servers` limit and the operator's cap, read before the
    // transaction so no second connection is taken under its lock.
    let cap = deps
        .gates
        .capped(a.workspace, "servers", deps.settings.max_servers)
        .await?;
    // One creation at a time per team (held across the cloud call), so the limit cannot be raced.
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('compute.servers:' || $1))")
        .bind(&ws)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    // The same key at the same time: the second waits for the lock and finds the first's server.
    if let (Some(key), Some(fp)) = (&body.request_key, &print)
        && let Some(id) = keyed(&mut tx, &ws, key, fp).await?
    {
        return Ok(Made {
            target: target_of(&id),
            id,
            token: None,
            repeated: true,
        });
    }
    // A machine the platform made as one of this workspace's servers (`cloud`, `managed`: the
    // platform set its reference, so it is trusted) is not added again as a server of one's own:
    // removing the first would delete the machine under the second.
    if kind == "byo"
        && let (Some(provider), Some(reference)) = (&body.provider, &body.provider_ref)
        && let Some(made) = sqlx::query(
            "SELECT id, name FROM p_compute.servers
              WHERE workspace_id = $1 AND provider = $2 AND provider_ref = $3
                AND kind IN ('cloud', 'managed') AND deleted_at IS NULL
              ORDER BY id LIMIT 1",
        )
        .bind(&ws)
        .bind(provider)
        .bind(reference)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?
    {
        let id: String = made.try_get("id").map_err(pg)?;
        let name: String = made.try_get("name").map_err(pg)?;
        return Err(OneError::conflict(format!(
            "this machine is already this workspace's server `{name}` ({id}), made by the \
             platform at `{provider}`: it is not added as another server"
        )));
    }
    let count: i64 = sqlx::query(
        "SELECT count(*) AS n FROM p_compute.servers WHERE workspace_id = $1 AND deleted_at IS NULL",
    )
    .bind(&ws)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?
    .try_get("n")
    .map_err(pg)?;
    // The uses live enrolment tokens still have count too.
    let held = crate::enrolment::reserved(&mut tx, &ws).await?;
    if count + held >= cap {
        return Err(OneError::too_many(if held > 0 {
            format!(
                "a team can have {cap} servers: {count} exist and live enrolment tokens hold \
                 {held} more; remove one, or revoke a token"
            )
        } else {
            format!("a team can have {cap} servers; remove one first")
        }));
    }
    let id = new_id("srv");
    // BYO: the token is shown once. Platform-created servers get only an enrolment token.
    let token = new_server_token();
    let enroll = (kind != "byo").then(new_enrolment_token);
    let (provider, provider_ref, size, region, ipv4) = match kind {
        // An adopted machine keeps its provider and id, for the person to see. Without a
        // `provider_ref` a `byo` server stores no provider, as the REST route always did.
        "byo" => (
            body.provider_ref.as_ref().and(body.provider.clone()),
            body.provider_ref.clone(),
            None,
            None,
            None,
        ),
        "managed" | "cloud" => {
            let provider_id = body.provider.as_deref().unwrap_or("digitalocean");
            let provider = deps.clouds.get(provider_id).ok_or_else(|| {
                OneError::invalid(format!("the `{provider_id}` cloud is not available here"))
            })?;
            if kind == "managed" && !provider.has_platform_account() {
                return Err(OneError::NotConfigured(format!(
                    "managed {} servers are not offered on this installation",
                    provider.name()
                )));
            }
            let size = body.size.clone().unwrap_or_else(|| "small".into());
            let region = body
                .region
                .clone()
                .or_else(|| provider.regions().first().map(|r| r.key.clone()))
                .unwrap_or_default();
            let creds = credentials(deps, &mut tx, &ws, kind, provider_id).await?;
            let server = provider
                .create(
                    &creds,
                    &ServerRequest {
                        name: body.name.clone(),
                        size: size.clone(),
                        region: region.clone(),
                        user_data: user_data(deps, enroll.as_deref().unwrap_or_default()),
                        tags: vec!["ever-one".into(), format!("ever-one-{id}")],
                    },
                )
                .await?;
            (
                Some(provider_id.to_owned()),
                Some(server.id),
                Some(size),
                Some(region),
                server.ipv4,
            )
        }
        other => return Err(OneError::invalid(format!("unknown server kind `{other}`"))),
    };
    sqlx::query(
        "INSERT INTO p_compute.servers
             (id, workspace_id, name, kind, provider, provider_ref, size, region, ipv4, token_hash,
              created_by, enroll_hash, enroll_expires_at, labels, request_key, request_fingerprint)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
                 CASE WHEN $12::text IS NULL THEN NULL ELSE now() + interval '1 day' END,
                 $13, $14, $15)",
    )
    .bind(&id)
    .bind(&ws)
    .bind(&body.name)
    .bind(kind)
    .bind(&provider)
    .bind(&provider_ref)
    .bind(&size)
    .bind(&region)
    .bind(&ipv4)
    .bind(ever_one_auth::tokens::hash(&token))
    .bind(a.account.to_string())
    .bind(enroll.as_deref().map(ever_one_auth::tokens::hash))
    .bind(json!(labels))
    .bind(&body.request_key)
    .bind(&print)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    // A server is a node target (spec 024 decision 5): written with it.
    let target = crate::targets::insert_node(
        &mut tx,
        deps,
        &id,
        &ws,
        &body.name,
        Some(&a.account.to_string()),
    )
    .await?;
    changed(
        &mut tx,
        a,
        "compute.server_created",
        &id,
        json!({ "kind": kind }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    // The token is shown once, now.
    Ok(Made {
        id,
        target,
        token: enroll.is_none().then_some(token),
        repeated: false,
    })
}

async fn changed(
    tx: &mut sqlx::PgConnection,
    a: &Access,
    action: &str,
    id: &str,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        &mut *tx,
        &ever_one_audit::Entry::new(&a.principal, action)
            .in_workspace(a.workspace)
            .target(format!("server:{id}"))
            .data(data),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(
            format!("compute:{}", a.workspace),
            "compute.servers_changed",
            json!({ "id": id }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

pub(crate) async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:manage").await?;
    let ws = a.workspace.to_string();
    let row = sqlx::query(
        "SELECT kind, provider, provider_ref FROM p_compute.servers
          WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL",
    )
    .bind(&id)
    .bind(&ws)
    .fetch_optional(&deps.pool)
    .await
    .map_err(api)?
    .ok_or_else(|| ApiError::not_found("no such server"))?;
    let kind: String = row.try_get("kind").map_err(api)?;
    let provider: Option<String> = row.try_get("provider").map_err(api)?;
    let reference: Option<String> = row.try_get("provider_ref").map_err(api)?;
    if let Some((provider, reference)) = deletes_at_provider(&kind, provider, reference)
        && let Some(cloud) = deps.clouds.get(&provider)
    {
        match credentials_now(&deps, &ws, &kind, &provider).await {
            Ok(creds) => cloud.delete(&creds, &reference).await?,
            // The team disconnected that cloud: the machine stays in its account.
            Err(OneError::Invalid(reason)) => {
                tracing::warn!(server = %id, %reason, "compute: cloud server left in its account");
            }
            Err(e) => return Err(e.into()),
        }
    }
    let mut tx = deps.pool.begin().await.map_err(api)?;
    sqlx::query("UPDATE p_compute.servers SET deleted_at = now() WHERE id = $1")
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(api)?;
    sqlx::query(
        "UPDATE p_compute.server_jobs SET state = 'exited', exit_code = 130, env_sealed = NULL,
                ended_at = now()
          WHERE server_id = $1 AND state <> 'exited'",
    )
    .bind(&id)
    .execute(&mut *tx)
    .await
    .map_err(api)?;
    // Its node target went with it (the migration's trigger): tell the workspace.
    crate::targets::announce_node_removed(&mut tx, &id).await?;
    changed(&mut tx, &a, "compute.server_deleted", &id, json!({})).await?;
    tx.commit().await.map_err(api)?;
    Ok(StatusCode::NO_CONTENT)
}

/// The REST route `POST /v1/compute/servers/{id}/token`: [`issue_token`].
pub(crate) async fn rotate(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:manage").await?;
    // The console warns before it calls this for a server the platform manages: kept as it was.
    Ok(Json(issue_token(&deps, &a, &id, Issue::default()).await?))
}

/// How [`issue_token`] issues a token.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Issue {
    /// Refuse a server the platform manages ([`MANAGED_ROTATE`]): the action does, the REST route
    /// (behind the console's warning) does not.
    pub(crate) refuse_managed: bool,
    /// Issue none for a server whose agent has ever linked, its token working (an adoption's
    /// retry): the answer says `rotated: false`.
    pub(crate) unless_linked_before: bool,
}

/// Why the action issues no new token for a server the platform manages.
pub(crate) const MANAGED_ROTATE: &str = "this server is managed by the platform: its agent runs in \
     the platform's own account, where you cannot restart it, so a new token would leave the server \
     offline until its agent is restarted. Remove the server and add another instead, or use the \
     console's Rotate token, which warns first";

/// Issues server `id` a new token: the old one stops working. The answer carries the token and
/// its install command, to be shown once. The REST route and the action
/// `compute.servers.token.rotate` run this.
///
/// The old token stops working: the server's enrolment goes
/// with it (an unexpired one, cloud-init's or the SSH bootstrap's, would mint a new token after
/// this one), and its open link closes: at once in this process, within 15 seconds in another
/// replica (each looks at the token its link was opened with). The agent process that held the
/// old token no longer holds the server's place (its boot id is cleared), so an agent started
/// with the new token links at once instead of waiting out the old one's 90 seconds.
///
/// # Errors
/// No such live server of the workspace (404); a managed server when `how.refuse_managed` (409,
/// [`MANAGED_ROTATE`]); storage.
pub(crate) async fn issue_token(
    deps: &Deps,
    a: &Access,
    id: &str,
    how: Issue,
) -> Result<Value, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // Locked: an agent's first link records that it was seen, and waits for this (or this waits
    // for it), so a server whose agent has linked is never taken here for one that never did.
    let row = sqlx::query(
        "SELECT kind, last_seen_at IS NOT NULL AS linked_before FROM p_compute.servers
          WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .bind(a.workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found("no such server"))?;
    let kind: String = row.try_get("kind").map_err(pg)?;
    let linked_before: bool = row.try_get("linked_before").map_err(pg)?;
    if how.refuse_managed && kind == "managed" {
        return Err(OneError::conflict(MANAGED_ROTATE));
    }
    if how.unless_linked_before && linked_before {
        return Ok(json!({ "rotated": false, "linked_before": true,
                          "token": null, "install": null }));
    }
    let token = new_server_token();
    sqlx::query(
        "UPDATE p_compute.servers
            SET token_hash = $2, enroll_hash = NULL, enroll_expires_at = NULL, boot_id = NULL
          WHERE id = $1",
    )
    .bind(id)
    .bind(ever_one_auth::tokens::hash(&token))
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    changed(&mut tx, a, "compute.server_token_rotated", id, json!({})).await?;
    tx.commit().await.map_err(pg)?;
    deps.links.token_replaced(id);
    Ok(
        json!({ "token": token, "install": install(deps, &token), "rotated": true,
               "linked_before": linked_before }),
    )
}

pub(crate) async fn clouds(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Value>>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:read").await?;
    let connected: Vec<String> =
        sqlx::query("SELECT provider FROM p_compute.clouds WHERE workspace_id = $1")
            .bind(a.workspace.to_string())
            .fetch_all(&deps.pool)
            .await
            .map_err(api)?
            .iter()
            .filter_map(|r| r.try_get("provider").ok())
            .collect();
    Ok(Json(
        deps.clouds
            .all()
            .iter()
            .map(|c| {
                json!({ "id": c.id(), "name": c.name(), "managed": c.has_platform_account(),
                        "connected": connected.iter().any(|p| p == c.id()),
                        "sizes": c.sizes(), "regions": c.regions() })
            })
            .collect(),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Connect {
    token: String,
}

pub(crate) async fn connect_cloud(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(provider): Path<String>,
    Json(body): Json<Connect>,
) -> ApiResult<StatusCode> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:manage").await?;
    // Spec 013: a connected cloud is a cluster that pays the control-plane charge.
    deps.gates.check(a.workspace, GatedWork::ByoCloud).await?;
    deps.gates.check(a.workspace, GatedWork::TaskStart).await?;
    let cloud = deps
        .clouds
        .get(&provider)
        .ok_or_else(|| ApiError::not_found("no such cloud"))?;
    cloud
        .verify(&Credentials::Token(body.token.clone()))
        .await?;
    let ws = a.workspace.to_string();
    let sealed = deps
        .sealer
        .seal_str(&body.token, &format!("compute:cloud:{ws}:{provider}"))
        .map_err(|e| ApiError::from(OneError::internal(e.to_string())))?;
    let mut tx = deps.pool.begin().await.map_err(api)?;
    // Under management from now: the cluster's presence for this hour starts its minimum.
    let hour: OffsetDateTime = sqlx::query(
        "INSERT INTO p_compute.clouds (workspace_id, provider, token_sealed, created_by,
                                       managed_until)
         VALUES ($1, $2, $3, $4, date_trunc('hour', now()) + interval '1 hour')
         ON CONFLICT (workspace_id, provider) DO UPDATE SET token_sealed = EXCLUDED.token_sealed,
             created_by = EXCLUDED.created_by, created_at = now(),
             managed_until = EXCLUDED.managed_until
         RETURNING date_trunc('hour', now()) AS hour",
    )
    .bind(&ws)
    .bind(&provider)
    .bind(&sealed)
    .bind(a.account.to_string())
    .fetch_one(&mut *tx)
    .await
    .map_err(api)?
    .try_get("hour")
    .map_err(api)?;
    managed(&mut tx, &ws, &provider, hour).await?;
    changed(&mut tx, &a, "compute.cloud_connected", &provider, json!({})).await?;
    tx.commit().await.map_err(api)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn disconnect_cloud(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(provider): Path<String>,
) -> ApiResult<StatusCode> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:manage").await?;
    let mut tx = deps.pool.begin().await.map_err(api)?;
    sqlx::query("DELETE FROM p_compute.clouds WHERE workspace_id = $1 AND provider = $2")
        .bind(a.workspace.to_string())
        .bind(&provider)
        .execute(&mut *tx)
        .await
        .map_err(api)?;
    changed(
        &mut tx,
        &a,
        "compute.cloud_disconnected",
        &provider,
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(api)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── the agent's API (bearer = the server token) ─────────────────────────────

/// The bearer token a request presents (the agent's API: the server's token).
pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

pub(crate) async fn server_of(deps: &Deps, headers: &HeaderMap) -> ApiResult<String> {
    let token = bearer(headers).ok_or_else(ApiError::unauthenticated)?;
    sqlx::query("SELECT id FROM p_compute.servers WHERE token_hash = $1 AND deleted_at IS NULL")
        .bind(ever_one_auth::tokens::hash(token))
        .fetch_optional(&deps.pool)
        .await
        .map_err(api)?
        .ok_or_else(ApiError::unauthenticated)?
        .try_get("id")
        .map_err(api)
}

/// The one-live-agent rule (FR-010; spec 025 decision 11): whether the agent process `boot` is
/// refused, because another process is alive on this server's token, or because `boot` has said
/// goodbye (a request of it that was still on its way).
async fn refused(deps: &Deps, id: &str, boot: &str) -> Result<bool, sqlx::Error> {
    let found = sqlx::query(
        "SELECT 1 FROM p_compute.servers
          WHERE id = $1 AND (ended_boot_id = $2
             OR (boot_id IS NOT NULL AND boot_id <> $2
                 AND last_seen_at > now() - interval '90 seconds'))",
    )
    .bind(id)
    .bind(boot)
    .fetch_optional(&deps.pool)
    .await?;
    Ok(found.is_some())
}

/// What an agent process that is [`refused`] hears. It waits and asks again.
fn another_agent() -> ApiError {
    ApiError::conflict("another agent is connected with this server's token")
}

/// Gives the server to the agent process that presents `boot`: `false` when it is [`refused`]. A
/// new boot id has lost the jobs the previous process ran: they are ended.
pub(crate) async fn register_boot(deps: &Deps, id: &str, boot: &str) -> Result<bool, sqlx::Error> {
    if refused(deps, id, boot).await? {
        return Ok(false);
    }
    // Asked again here: the goodbye may have come since.
    let rebooted = sqlx::query(
        "UPDATE p_compute.servers SET boot_id = $2
          WHERE id = $1 AND boot_id IS DISTINCT FROM $2 AND ended_boot_id IS DISTINCT FROM $2
          RETURNING id",
    )
    .bind(id)
    .bind(boot)
    .fetch_optional(&deps.pool)
    .await?
    .is_some();
    if rebooted {
        sqlx::query(
            "UPDATE p_compute.server_jobs
                SET state = 'exited', exit_code = 137, ended_at = now(), env_sealed = NULL
              WHERE server_id = $1 AND state = 'running'
                AND delivered_boot IS DISTINCT FROM $2",
        )
        .bind(id)
        .bind(boot)
        .execute(&deps.pool)
        .await?;
    }
    Ok(true)
}

/// Records that a server's agent was heard from, with what it says about itself. Metering
/// starts when a server is first seen and resumes from now after a gap.
pub(crate) async fn record_seen(deps: &Deps, id: &str, info: &Value) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE p_compute.servers
            SET info = $2,
                metered_until = CASE
                    WHEN metered_until IS NULL THEN now()
                    WHEN last_seen_at IS NULL OR last_seen_at < now() - interval '90 seconds'
                        THEN GREATEST(metered_until, now())
                    ELSE metered_until END,
                last_seen_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(clip(info))
    .execute(&deps.pool)
    .await?;
    Ok(())
}

/// Tells a server's workspace that the server changed (its link came up or went down).
pub(crate) async fn announce(
    tx: &mut sqlx::PgConnection,
    workspace: &str,
    server: &str,
) -> Result<(), OneError> {
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(
            format!("compute:{workspace}"),
            "compute.servers_changed",
            json!({ "id": server }),
        ),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

pub(crate) async fn heartbeat(
    State(deps): State<Deps>,
    headers: HeaderMap,
    Json(info): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = server_of(&deps, &headers).await?;
    // The real token is in use: the enrolment token is spent for good.
    sqlx::query(
        "UPDATE p_compute.servers SET enroll_hash = NULL, enroll_expires_at = NULL
          WHERE id = $1 AND enroll_hash IS NOT NULL",
    )
    .bind(&id)
    .execute(&deps.pool)
    .await
    .map_err(api)?;
    // A new agent process (boot id) has lost the jobs the previous one ran: end them. A second
    // agent on the same token while the first is alive is refused, not allowed to take over.
    if let Some(boot) = info
        .get("boot")
        .and_then(Value::as_str)
        .filter(|b| !b.is_empty() && b.len() <= 64)
        && !register_boot(&deps, &id, boot).await.map_err(api)?
    {
        return Err(another_agent());
    }
    record_seen(&deps, &id, &info).await.map_err(api)?;
    Ok(Json(json!({ "server": id, "every_seconds": 20 })))
}

/// Only small, known fields of what the agent says about itself are kept.
fn clip(info: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in ["version", "os", "arch", "cpus", "memory_mib", "hostname"] {
        if let Some(v) = info.get(key)
            && (v.is_number() || v.as_str().is_some_and(|s| s.len() <= 128))
        {
            out.insert(key.to_owned(), v.clone());
        }
    }
    Value::Object(out)
}

#[derive(Debug, Deserialize)]
pub(crate) struct Wait {
    wait: Option<u64>,
    /// The agent process's boot id (recorded on each delivered job).
    boot: Option<String>,
}

/// One open long-poll per server on this instance (a token used twice cannot multiply load).
struct PollGuard {
    polls: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    server: String,
}

impl PollGuard {
    fn take(deps: &Deps, server: &str) -> Option<Self> {
        let mut set = deps
            .polls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.insert(server.to_owned()).then(|| Self {
            polls: deps.polls.clone(),
            server: server.to_owned(),
        })
    }
}

impl Drop for PollGuard {
    fn drop(&mut self) {
        self.polls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.server);
    }
}

/// Hands this server its queued jobs: each environment is opened and cleared in one transaction,
/// and a job whose environment cannot be opened ends on its own without costing the others.
async fn deliver(deps: &Deps, server: &str, boot: Option<&str>) -> ApiResult<Vec<Value>> {
    let mut tx = deps.pool.begin().await.map_err(api)?;
    let rows = sqlx::query(
        "SELECT id, kind, env_sealed FROM p_compute.server_jobs
          WHERE server_id = $1 AND state = 'queued' AND NOT end_requested
          ORDER BY created_at LIMIT 10 FOR UPDATE SKIP LOCKED",
    )
    .bind(server)
    .fetch_all(&mut *tx)
    .await
    .map_err(api)?;
    let mut ops = Vec::new();
    for r in rows {
        let job: String = r.try_get("id").map_err(api)?;
        let kind: String = r.try_get("kind").map_err(api)?;
        let sealed: Option<String> = r.try_get("env_sealed").map_err(api)?;
        let env = sealed.map(|s| {
            deps.sealer
                .open_str(&s, &format!("compute:job:{job}"))
                .map_err(|e| e.to_string())
                .and_then(|plain| serde_json::from_str::<Value>(&plain).map_err(|e| e.to_string()))
        });
        match env {
            Some(Ok(env)) => {
                sqlx::query(
                    "UPDATE p_compute.server_jobs
                        SET state = 'running', delivered_at = now(), env_sealed = NULL,
                            delivered_boot = $2
                      WHERE id = $1",
                )
                .bind(&job)
                .bind(boot)
                .execute(&mut *tx)
                .await
                .map_err(api)?;
                ops.push(json!({ "op": "start", "job": job, "kind": kind, "env": env }));
            }
            other => {
                let reason = match other {
                    Some(Err(e)) => e,
                    _ => "no environment".into(),
                };
                tracing::warn!(%job, %reason, "compute: a job's environment could not be opened");
                sqlx::query(
                    "UPDATE p_compute.server_jobs
                        SET state = 'exited', exit_code = 1, env_sealed = NULL, ended_at = now()
                      WHERE id = $1",
                )
                .bind(&job)
                .execute(&mut *tx)
                .await
                .map_err(api)?;
            }
        }
    }
    tx.commit().await.map_err(api)?;
    Ok(ops)
}

/// Refuses the poll of an agent process that is [`refused`]. One that names no `boot` (an older
/// agent) is not asked.
async fn admit_poll(deps: &Deps, id: &str, boot: Option<&str>) -> ApiResult<()> {
    match boot {
        Some(boot) if refused(deps, id, boot).await.map_err(api)? => Err(another_agent()),
        _ => Ok(()),
    }
}

/// Long-polls for this server's work: jobs to start (with their environment, delivered once)
/// and jobs to end (each end sent once; one unanswered for two minutes is taken as ended).
///
/// A process that is refused ([`admit_poll`]) gets neither, and does not take the server's one poll
/// from the process that holds it.
pub(crate) async fn jobs(
    State(deps): State<Deps>,
    headers: HeaderMap,
    Query(q): Query<Wait>,
) -> ApiResult<Json<Value>> {
    let id = server_of(&deps, &headers).await?;
    let boot = q.boot.as_deref().filter(|b| !b.is_empty() && b.len() <= 64);
    admit_poll(&deps, &id, boot).await?;
    let Some(_guard) = PollGuard::take(&deps, &id) else {
        return Err(ApiError::conflict("another poll is open for this server"));
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(q.wait.unwrap_or(20).min(25));
    loop {
        // Seen (throttled: the poll itself is the liveness signal), but only of the process that
        // holds the server. After 90 seconds of silence the next one may poll before its heartbeat,
        // and would keep the process that is gone alive with it.
        sqlx::query(
            "UPDATE p_compute.servers SET last_seen_at = now()
              WHERE id = $1 AND (last_seen_at IS NULL OR last_seen_at < now() - interval '15 seconds')
                AND (boot_id IS NULL OR $2::text IS NULL OR boot_id = $2)",
        )
        .bind(&id)
        .bind(boot)
        .execute(&deps.pool)
        .await
        .map_err(api)?;
        let mut ops = deliver(&deps, &id, boot).await?;
        let ends = sqlx::query(
            "UPDATE p_compute.server_jobs SET end_sent_at = now()
              WHERE server_id = $1 AND state = 'running' AND end_requested
                AND (end_sent_at IS NULL OR end_sent_at < now() - interval '30 seconds')
              RETURNING id",
        )
        .bind(&id)
        .fetch_all(&deps.pool)
        .await
        .map_err(api)?;
        for r in ends {
            ops.push(json!({ "op": "end", "job": r.try_get::<String, _>("id").map_err(api)? }));
        }
        sqlx::query(
            "UPDATE p_compute.server_jobs
                SET state = 'exited', exit_code = 130, ended_at = now(), env_sealed = NULL
              WHERE server_id = $1 AND state = 'running'
                AND end_requested_at < now() - interval '2 minutes'",
        )
        .bind(&id)
        .execute(&deps.pool)
        .await
        .map_err(api)?;
        if !ops.is_empty() || tokio::time::Instant::now() >= deadline {
            return Ok(Json(json!({ "ops": ops })));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        // The process may have said goodbye while its poll was open: what is queued now is for the
        // next one.
        admit_poll(&deps, &id, boot).await?;
    }
}

/// Exchanges a single-use enrolment token (cloud-init) for the server's real token.
pub(crate) async fn enroll(State(deps): State<Deps>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let presented = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(ApiError::unauthenticated)?;
    let token = new_server_token();
    // The enrolment token stays valid until the first heartbeat with the real token, so a lost
    // reply (or a crash before the token was saved) re-issues instead of locking the server out.
    let server = sqlx::query(
        "UPDATE p_compute.servers SET token_hash = $2
          WHERE enroll_hash = $1 AND enroll_expires_at > now() AND deleted_at IS NULL
          RETURNING id",
    )
    .bind(ever_one_auth::tokens::hash(presented))
    .bind(ever_one_auth::tokens::hash(&token))
    .fetch_optional(&deps.pool)
    .await
    .map_err(api)?;
    if let Some(row) = server {
        let server: String = row.try_get("id").map_err(api)?;
        return Ok(Json(json!({ "server": server, "token": token })));
    }
    // A workspace's enrolment token: a new server with the token's labels and policy.
    crate::enrolment::enrol(&deps, presented)
        .await?
        .map(Json)
        .ok_or_else(ApiError::unauthenticated)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JobReport {
    /// `exited`.
    state: String,
    exit_code: Option<i32>,
}

pub(crate) async fn report(
    State(deps): State<Deps>,
    headers: HeaderMap,
    Path(job): Path<String>,
    Json(body): Json<JobReport>,
) -> ApiResult<StatusCode> {
    let id = server_of(&deps, &headers).await?;
    if body.state != "exited" {
        return Err(ApiError::invalid("an agent reports `exited`"));
    }
    sqlx::query(
        "UPDATE p_compute.server_jobs SET state = 'exited', exit_code = $3, ended_at = now(),
                env_sealed = NULL
          WHERE id = $1 AND server_id = $2 AND state <> 'exited'",
    )
    .bind(&job)
    .bind(&id)
    .bind(body.exit_code.unwrap_or(1))
    .execute(&deps.pool)
    .await
    .map_err(api)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn agent_routes(router: Router<Deps>) -> Router<Deps> {
    use axum::routing::{get, post};
    router
        .route("/agent/enroll", post(enroll))
        .route("/agent/heartbeat", post(heartbeat))
        .route("/agent/jobs", get(jobs))
        .route("/agent/jobs/{job}", post(report))
}

// ── the runner `byo:<server>` ───────────────────────────────────────────────

pub(crate) struct Resolver(pub(crate) Deps);

impl RunnerResolver for Resolver {
    fn prefix(&self) -> &'static str {
        PREFIX
    }

    fn resolve(&self, id: &str) -> Option<Arc<dyn Runner>> {
        let server = id.strip_prefix(PREFIX)?;
        if server.is_empty() || server.len() > 64 {
            return None;
        }
        Some(Arc::new(Byo {
            deps: self.0.clone(),
            id: id.to_owned(),
            server: server.to_owned(),
        }))
    }
}

struct Byo {
    deps: Deps,
    id: String,
    server: String,
}

#[async_trait]
impl Runner for Byo {
    fn id(&self) -> &str {
        &self.id
    }

    async fn start(&self, spec: &JobSpec) -> Result<JobHandle, OneError> {
        let online: Option<bool> = sqlx::query(
            "SELECT last_seen_at > now() - interval '90 seconds' AS online
               FROM p_compute.servers WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(&self.server)
        .fetch_optional(&self.deps.pool)
        .await
        .map_err(pg)?
        .map(|r| {
            r.try_get::<Option<bool>, _>("online")
                .ok()
                .flatten()
                .unwrap_or(false)
        });
        match online {
            None => {
                return Err(OneError::NotConfigured(
                    "runner-unprovisioned: the selected server no longer exists".into(),
                ));
            }
            Some(false) => {
                return Err(OneError::NotConfigured(
                    "runner-unprovisioned: the selected server is offline (is its agent running?)"
                        .into(),
                ));
            }
            Some(true) => {}
        }
        let env = serde_json::to_string(&spec.env).map_err(OneError::internal)?;
        let sealed = self
            .deps
            .sealer
            .seal_str(&env, &format!("compute:job:{}", spec.job_ref))
            .map_err(|e| OneError::internal(e.to_string()))?;
        sqlx::query(
            "INSERT INTO p_compute.server_jobs (id, server_id, kind, env_sealed)
             VALUES ($1, $2, $3, $4) ON CONFLICT (id) DO NOTHING",
        )
        .bind(&spec.job_ref)
        .bind(&self.server)
        .bind(&spec.kind)
        .bind(&sealed)
        .execute(&self.deps.pool)
        .await
        .map_err(pg)?;
        self.status(&spec.job_ref).await
    }

    async fn status(&self, id: &str) -> Result<JobHandle, OneError> {
        let row = sqlx::query(
            "SELECT state, exit_code, end_requested FROM p_compute.server_jobs
              WHERE id = $1 AND server_id = $2",
        )
        .bind(id)
        .bind(&self.server)
        .fetch_optional(&self.deps.pool)
        .await
        .map_err(pg)?
        .ok_or_else(|| OneError::not_found("job"))?;
        let state: String = row.try_get("state").map_err(pg)?;
        let code: Option<i32> = row.try_get("exit_code").map_err(pg)?;
        let ended: bool = row.try_get("end_requested").map_err(pg)?;
        // Readiness follows the state: a queued job has not reached the server's agent yet.
        let (state, reason) = match state.as_str() {
            "queued" => (JobState::Starting, None),
            "running" => (JobState::Running, None),
            _ => (
                JobState::Ended,
                Some(if ended {
                    EndedReason::Closed
                } else if code == Some(0) {
                    EndedReason::Completed
                } else {
                    EndedReason::Crashed
                }),
            ),
        };
        Ok(JobHandle::new(id, self.id.clone(), state, reason))
    }

    async fn end(&self, id: &str, _reason: EndedReason) -> Result<(), OneError> {
        // A job never delivered ends here; a running one is ended by its agent.
        sqlx::query(
            "UPDATE p_compute.server_jobs
                SET end_requested = true,
                    end_requested_at = COALESCE(end_requested_at, now()),
                    state = CASE WHEN state = 'queued' THEN 'exited' ELSE state END,
                    exit_code = CASE WHEN state = 'queued' THEN 130 ELSE exit_code END,
                    env_sealed = CASE WHEN state = 'queued' THEN NULL ELSE env_sealed END
              WHERE id = $1 AND server_id = $2 AND state <> 'exited'",
        )
        .bind(id)
        .bind(&self.server)
        .execute(&self.deps.pool)
        .await
        .map_err(pg)?;
        Ok(())
    }
}

// ── a deleted team ──────────────────────────────────────────────────────────

/// A deleted team's servers are removed: platform-created machines are deleted at their cloud,
/// and their jobs end (R37).
pub(crate) struct TeamDeleted(pub(crate) Deps);

#[async_trait]
impl ever_one_plugin_api::EventConsumer for TeamDeleted {
    fn name(&self) -> &'static str {
        "compute.team_deleted"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "team.deleted"
    }

    async fn handle(&self, event: &ever_one_core::Event) -> Result<(), OneError> {
        let Some(ws) = event.topic.split(':').nth(1).map(str::to_owned) else {
            return Ok(());
        };
        let deps = &self.0;
        // The team's own targets and the offers that name it (spec 024).
        crate::targets::team_deleted(deps, &ws).await?;
        let rows = sqlx::query(
            "SELECT id, kind, provider, provider_ref FROM p_compute.servers
              WHERE workspace_id = $1 AND deleted_at IS NULL",
        )
        .bind(&ws)
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?;
        for r in rows {
            let id: String = r.try_get("id").map_err(pg)?;
            let kind: String = r.try_get("kind").map_err(pg)?;
            let provider: Option<String> = r.try_get("provider").map_err(pg)?;
            let reference: Option<String> = r.try_get("provider_ref").map_err(pg)?;
            if let Some((provider, reference)) = deletes_at_provider(&kind, provider, reference)
                && let Some(cloud) = deps.clouds.get(&provider)
                && let Ok(creds) = credentials_now(deps, &ws, &kind, &provider).await
                && let Err(e) = cloud.delete(&creds, &reference).await
            {
                // Left for the sweeper (each run retries servers of deleted teams).
                tracing::warn!(server = %id, error = %e, "compute: server not deleted yet");
                continue;
            }
            sqlx::query("UPDATE p_compute.servers SET deleted_at = now() WHERE id = $1")
                .bind(&id)
                .execute(&deps.pool)
                .await
                .map_err(pg)?;
            sqlx::query(
                "UPDATE p_compute.server_jobs
                    SET state = 'exited', exit_code = 130, env_sealed = NULL, ended_at = now()
                  WHERE server_id = $1 AND state <> 'exited'",
            )
            .bind(&id)
            .execute(&deps.pool)
            .await
            .map_err(pg)?;
        }
        Ok(())
    }
}

// ── metering ────────────────────────────────────────────────────────────────

pub(crate) struct Meter(pub(crate) Deps);

#[async_trait]
impl JobHandler for Meter {
    fn kind(&self) -> &'static str {
        METER_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match meter(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// Each server's price weight per size, from the providers' catalogues.
fn weights(deps: &Deps) -> BTreeMap<String, i64> {
    deps.clouds
        .all()
        .iter()
        .flat_map(|c| c.sizes())
        .map(|s| (s.key, s.monthly_minor))
        .collect()
}

/// Servers of deleted teams (including a deleted account's personal team), and managed servers
/// seven days after their team lost the plan that allows them, are removed.
async fn sweep(deps: &Deps) -> Result<(), OneError> {
    let orphans = sqlx::query(
        "SELECT s.workspace_id FROM p_compute.servers s
           JOIN one_workspaces w ON w.id = s.workspace_id
          WHERE s.deleted_at IS NULL AND w.deleted_at IS NOT NULL
          GROUP BY s.workspace_id LIMIT 20",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    for r in orphans {
        let ws: String = r.try_get("workspace_id").map_err(pg)?;
        remove_all(deps, &ws, "team deleted").await?;
    }
    let managed = sqlx::query(
        "SELECT DISTINCT workspace_id FROM p_compute.servers
          WHERE deleted_at IS NULL AND kind = 'managed'",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    for r in managed {
        let ws: String = r.try_get("workspace_id").map_err(pg)?;
        let Ok(workspace) = ws.parse::<ever_one_core::WorkspaceId>() else {
            continue;
        };
        let allowed = match deps.gates.check(workspace, GatedWork::ManagedServer).await {
            Ok(()) => true,
            Err(OneError::Forbidden(_)) => false,
            Err(e) => return Err(e),
        };
        sqlx::query(
            "UPDATE p_compute.servers
                SET lapsed_at = CASE WHEN $2 THEN NULL ELSE COALESCE(lapsed_at, now()) END
              WHERE workspace_id = $1 AND kind = 'managed' AND deleted_at IS NULL",
        )
        .bind(&ws)
        .bind(allowed)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    }
    let expired = sqlx::query(
        "SELECT id, workspace_id FROM p_compute.servers
          WHERE deleted_at IS NULL AND kind = 'managed'
            AND lapsed_at < now() - interval '7 days'",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    for r in expired {
        let id: String = r.try_get("id").map_err(pg)?;
        let ws: String = r.try_get("workspace_id").map_err(pg)?;
        remove_one(deps, &ws, &id, "plan lapsed").await;
    }
    Ok(())
}

/// Removes one server: its cloud machine (when the platform or a connected cloud made it), its
/// row and its jobs. A cloud failure leaves it for the next sweep.
async fn remove_one(deps: &Deps, ws: &str, id: &str, why: &str) {
    let row = sqlx::query(
        "SELECT kind, provider, provider_ref FROM p_compute.servers WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&deps.pool)
    .await;
    let Ok(Some(row)) = row else {
        return;
    };
    let kind: String = row.try_get("kind").unwrap_or_default();
    let provider: Option<String> = row.try_get("provider").ok().flatten();
    let reference: Option<String> = row.try_get("provider_ref").ok().flatten();
    if let Some((provider, reference)) = deletes_at_provider(&kind, provider, reference)
        && let Some(cloud) = deps.clouds.get(&provider)
        && let Ok(creds) = credentials_now(deps, ws, &kind, &provider).await
        && let Err(e) = cloud.delete(&creds, &reference).await
    {
        tracing::warn!(server = %id, error = %e, "compute: server not deleted yet");
        return;
    }
    let _ = sqlx::query("UPDATE p_compute.servers SET deleted_at = now() WHERE id = $1")
        .bind(id)
        .execute(&deps.pool)
        .await;
    let _ = sqlx::query(
        "UPDATE p_compute.server_jobs
            SET state = 'exited', exit_code = 130, env_sealed = NULL, ended_at = now()
          WHERE server_id = $1 AND state <> 'exited'",
    )
    .bind(id)
    .execute(&deps.pool)
    .await;
    tracing::info!(server = %id, %why, "compute: server removed");
}

async fn remove_all(deps: &Deps, ws: &str, why: &str) -> Result<(), OneError> {
    let ids: Vec<String> = sqlx::query(
        "SELECT id FROM p_compute.servers WHERE workspace_id = $1 AND deleted_at IS NULL",
    )
    .bind(ws)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?
    .iter()
    .filter_map(|r| r.try_get("id").ok())
    .collect();
    for id in ids {
        remove_one(deps, ws, &id, why).await;
    }
    Ok(())
}

/// Reports a connected cloud as under management for the hour starting at `hour` (spec 013):
/// billing charges its control plane, at least the per-cluster minimum each period.
async fn managed(
    tx: &mut sqlx::PgConnection,
    workspace: &str,
    provider: &str,
    hour: OffsetDateTime,
) -> Result<(), OneError> {
    let cluster = format!("cloud:{provider}");
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(
            format!("compute:{workspace}"),
            "compute.cluster_managed",
            json!({
                "id": format!("cluster:{workspace}:{cluster}:{}", hour.unix_timestamp()),
                "workspace_id": workspace, "cluster": cluster,
            }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

/// One server's metered time, as the job read it.
struct Metered<'a> {
    workspace: &'a str,
    server: &'a str,
    kind: &'a str,
    provider: Option<&'a str>,
    size: Option<&'a str>,
    until: OffsetDateTime,
    minutes: i64,
}

/// The event a server's time is published as (spec 013): BYO servers as BYO minutes, nodes in a
/// connected cloud as node minutes of their cluster, managed servers as small-server minutes.
fn usage_event(m: &Metered<'_>, weights: &BTreeMap<String, i64>) -> Option<(&'static str, Value)> {
    if m.minutes <= 0 {
        return None;
    }
    let until = m.until.unix_timestamp();
    let (event, id, quantity, cluster) = match m.kind {
        "managed" => {
            let weight = m
                .size
                .and_then(|s| weights.get(s))
                .copied()
                .unwrap_or(SMALL_MONTHLY_MINOR);
            // Small-server minutes, rounded up (a micro server still costs a little).
            let q =
                (m.minutes.saturating_mul(weight) + SMALL_MONTHLY_MINOR - 1) / SMALL_MONTHLY_MINOR;
            (
                "compute.node_minutes",
                format!("compute:{}:{until}", m.server),
                q,
                None,
            )
        }
        "cloud" => (
            "compute.byo_node_minutes",
            // Its own prefix: never confused with a BYO server's `compute:` rows.
            format!("compute-node:{}:{until}", m.server),
            m.minutes,
            Some(format!("cloud:{}", m.provider.unwrap_or("unknown"))),
        ),
        "byo" => (
            "compute.byo_minutes",
            format!("compute:{}:{until}", m.server),
            m.minutes,
            None,
        ),
        _ => return None,
    };
    let mut data = json!({
        "id": id, "workspace_id": m.workspace, "server_id": m.server, "size": m.size,
        "minutes": quantity,
    });
    if let (Some(cluster), Some(obj)) = (cluster, data.as_object_mut()) {
        // Node time is dated by the span it covers, not by when it was published, so billing
        // never settles a closed period's minutes into the next one (spec 013 decision 9).
        obj.insert("cluster".into(), Value::String(cluster));
        obj.insert("since".into(), json!(until - m.minutes.saturating_mul(60)));
        obj.insert("until".into(), json!(until));
    }
    Some((event, data))
}

/// What a kind of server's metering asks the billing gate (managed servers: nothing; their plan
/// is checked by the sweep).
fn metering_gate(kind: &str) -> Option<GatedWork> {
    match kind {
        "byo" => Some(GatedWork::ByoMeter),
        "cloud" => Some(GatedWork::ByoCloud),
        _ => None,
    }
}

/// Asks the gate once per team and kind of work in a pass. `Ok(false)` is a refusal (the time is
/// not billed); other errors stop the pass, which is retried with nothing advanced.
async fn allowed(
    deps: &Deps,
    cache: &mut BTreeMap<(String, &'static str), bool>,
    workspace: &str,
    work: GatedWork,
    label: &'static str,
) -> Result<bool, OneError> {
    if let Some(ok) = cache.get(&(workspace.to_owned(), label)) {
        return Ok(*ok);
    }
    let ok = match workspace.parse::<ever_one_core::WorkspaceId>() {
        Ok(ws) => match deps.gates.check(ws, work).await {
            Ok(()) => true,
            Err(OneError::Forbidden(_)) => false,
            Err(e) => return Err(e),
        },
        Err(_) => false,
    };
    cache.insert((workspace.to_owned(), label), ok);
    Ok(ok)
}

/// Connected clouds under management: their presence, once an hour (spec 013). A refused team is
/// left as it is and asked again next run.
async fn report_presence(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    cache: &mut BTreeMap<(String, &'static str), bool>,
) -> Result<(), OneError> {
    let clouds = sqlx::query(
        "SELECT workspace_id, provider, date_trunc('hour', now()) AS hour FROM p_compute.clouds
          WHERE managed_until IS NULL OR managed_until <= now()
          ORDER BY workspace_id, provider LIMIT 500 FOR UPDATE SKIP LOCKED",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    for r in &clouds {
        let workspace: String = r.try_get("workspace_id").map_err(pg)?;
        let provider: String = r.try_get("provider").map_err(pg)?;
        let hour: OffsetDateTime = r.try_get("hour").map_err(pg)?;
        if !allowed(deps, cache, &workspace, GatedWork::ByoCloud, "cloud").await? {
            continue;
        }
        sqlx::query(
            "UPDATE p_compute.clouds SET managed_until = $3 + interval '1 hour'
              WHERE workspace_id = $1 AND provider = $2",
        )
        .bind(&workspace)
        .bind(&provider)
        .bind(hour)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        managed(&mut *tx, &workspace, &provider, hour).await?;
    }
    Ok(())
}

pub(crate) async fn meter(deps: &Deps) -> Result<usize, OneError> {
    if let Err(e) = sweep(deps).await {
        tracing::warn!(error = %e, "compute: sweep deferred");
    }
    let weights = weights(deps);
    let mut cache: BTreeMap<(String, &'static str), bool> = BTreeMap::new();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let rows = sqlx::query(
        "WITH due AS (
             SELECT id, metered_until AS since,
                    LEAST(now(), last_seen_at + interval '90 seconds') AS upto
               FROM p_compute.servers
              WHERE deleted_at IS NULL AND metered_until IS NOT NULL AND last_seen_at IS NOT NULL
                AND LEAST(now(), last_seen_at + interval '90 seconds') >= metered_until + interval '1 minute'
              ORDER BY id LIMIT 500 FOR UPDATE SKIP LOCKED)
         UPDATE p_compute.servers s
            SET metered_until = due.since
                + floor(EXTRACT(EPOCH FROM due.upto - due.since) / 60) * interval '1 minute'
           FROM due WHERE s.id = due.id
         RETURNING s.id, s.workspace_id, s.kind, s.provider, s.size, s.metered_until,
                   floor(EXTRACT(EPOCH FROM due.upto - due.since) / 60)::bigint AS minutes",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    for r in &rows {
        let id: String = r.try_get("id").map_err(pg)?;
        let workspace: String = r.try_get("workspace_id").map_err(pg)?;
        let kind: String = r.try_get("kind").map_err(pg)?;
        let provider: Option<String> = r.try_get("provider").map_err(pg)?;
        let size: Option<String> = r.try_get("size").map_err(pg)?;
        let until: OffsetDateTime = r.try_get("metered_until").map_err(pg)?;
        let minutes: i64 = r.try_get("minutes").map_err(pg)?;
        if minutes <= 0 {
            continue;
        }
        // R34: a pause stops BYO metering; a plan without BYO servers (or clouds) is never
        // charged for one.
        if let Some(work) = metering_gate(&kind) {
            let label = if work == GatedWork::ByoCloud {
                "cloud"
            } else {
                "byo"
            };
            if !allowed(deps, &mut cache, &workspace, work, label).await? {
                continue;
            }
        }
        let metered = Metered {
            workspace: &workspace,
            server: &id,
            kind: &kind,
            provider: provider.as_deref(),
            size: size.as_deref(),
            until,
            minutes,
        };
        let Some((event, data)) = usage_event(&metered, &weights) else {
            continue;
        };
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(format!("compute:{workspace}"), event, data),
        )
        .await
        .map_err(OneError::from)?;
    }
    report_presence(deps, &mut tx, &mut cache).await?;
    tx.commit().await.map_err(pg)?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    /// A new server token and a new enrolment token carry their prefixes, and the
    /// assistant's scrubbing hides each by its whole shape.
    #[test]
    fn new_server_and_enrolment_tokens_are_scrubbed_by_their_shape() {
        use ever_one_secrets_api::redact::{KEY_LABEL, scrub_key_shapes};

        for (prefix, token) in [
            ("osrv_", super::new_server_token()),
            ("oenr_", super::new_enrolment_token()),
        ] {
            assert!(token.starts_with(prefix), "{token}");
            assert_eq!(
                scrub_key_shapes(&format!("ONE_AGENT_ENROLL={token} next")),
                format!("ONE_AGENT_ENROLL={KEY_LABEL} next")
            );
        }
    }

    use serde_json::json;
    use time::macros::datetime;

    use super::{Metered, usage_event};

    #[test]
    fn cloud_nodes_meter_node_minutes_with_their_cluster() {
        let weights = BTreeMap::from([("large".to_owned(), 2_400_i64)]);
        let until = datetime!(2026-11-01 12:00 UTC);
        let of = |kind: &'static str,
                  provider: Option<&'static str>,
                  size: Option<&'static str>| Metered {
            workspace: "ws_1",
            server: "srv_1",
            kind,
            provider,
            size,
            until,
            minutes: 10,
        };
        let t = until.unix_timestamp();
        let (event, data) = usage_event(&of("byo", None, None), &weights).unwrap();
        assert_eq!(event, "compute.byo_minutes");
        assert_eq!(data["id"], format!("compute:srv_1:{t}"));
        assert_eq!(data["minutes"], 10);
        assert!(data.get("cluster").is_none());
        let (event, data) =
            usage_event(&of("cloud", Some("digitalocean"), Some("small")), &weights).unwrap();
        assert_eq!(event, "compute.byo_node_minutes");
        assert_eq!(data["id"], format!("compute-node:srv_1:{t}"));
        assert_eq!(data["cluster"], "cloud:digitalocean");
        assert_eq!(data["minutes"], 10, "node minutes, never weighted by size");
        assert_eq!(data["until"], t, "dated by the span it covers");
        assert_eq!(data["since"], t - 600);
        let (_, data) = usage_event(&of("cloud", None, None), &weights).unwrap();
        assert_eq!(data["cluster"], "cloud:unknown");
        let (event, data) = usage_event(&of("managed", None, Some("large")), &weights).unwrap();
        assert_eq!(event, "compute.node_minutes");
        assert_eq!(
            data["minutes"], 40,
            "weighted: a large server is four small ones"
        );
        let (_, data) = usage_event(&of("managed", None, None), &weights).unwrap();
        assert_eq!(data["minutes"], 10);
        assert!(usage_event(&of("mystery", None, None), &weights).is_none());
        assert!(
            usage_event(
                &Metered {
                    minutes: 0,
                    ..of("byo", None, None)
                },
                &weights
            )
            .is_none()
        );
        assert_eq!(super::metering_gate("managed"), None);
        assert_eq!(
            super::metering_gate("cloud"),
            Some(ever_one_billing_api::GatedWork::ByoCloud)
        );
        assert_eq!(
            super::metering_gate("byo"),
            Some(ever_one_billing_api::GatedWork::ByoMeter)
        );
    }

    #[test]
    fn names_and_agent_info_are_bounded() {
        assert!(super::valid_name("build-box-1"));
        assert!(!super::valid_name("Build Box"));
        assert!(!super::valid_name("-x"));
        assert!(!super::valid_name(""));
        let info = super::clip(&json!({ "os": "linux", "cpus": 8, "secret": "x",
                                        "hostname": "a".repeat(500) }));
        assert_eq!(info, json!({ "os": "linux", "cpus": 8 }));
    }

    /// Spec 081 A-H60-4: a `byo` server, adopted from a provider or not, is never deleted at a
    /// provider; a server the platform or a connected cloud made is (control).
    #[test]
    fn only_a_server_a_cloud_made_is_deleted_at_its_provider() {
        let named = || (Some("digitalocean".to_owned()), Some("4242".to_owned()));
        let (provider, reference) = named();
        assert_eq!(super::deletes_at_provider("byo", provider, reference), None);
        for kind in ["cloud", "managed"] {
            let (provider, reference) = named();
            assert_eq!(
                super::deletes_at_provider(kind, provider, reference),
                Some(("digitalocean".to_owned(), "4242".to_owned())),
                "{kind}"
            );
        }
        assert_eq!(
            super::deletes_at_provider("cloud", Some("digitalocean".into()), None),
            None
        );
    }

    /// A request key stands for its creation's input, labels in any order.
    #[test]
    fn a_request_key_stands_for_its_input() {
        let server = |name: &str, labels: serde_json::Value| super::NewServer {
            name: name.to_owned(),
            provider: Some("fake".into()),
            provider_ref: Some("101".into()),
            labels: labels.as_object().cloned().unwrap_or_default(),
            request_key: Some("k".into()),
            ..super::NewServer::default()
        };
        let a = super::fingerprint(&server("web", json!({ "a": "1", "b": "2" })));
        assert_eq!(
            a,
            super::fingerprint(&server("web", json!({ "b": "2", "a": "1" })))
        );
        assert_ne!(
            a,
            super::fingerprint(&server("db", json!({ "a": "1", "b": "2" })))
        );
        assert_ne!(a, super::fingerprint(&server("web", json!({ "a": "1" }))));
    }

    /// A key used with another input is refused naming the fields that
    /// differ, never a value, so a caller that builds its keys can act on it. A fingerprint
    /// written whole (before the fields were hashed on their own) names none.
    #[test]
    fn a_reused_key_names_the_fields_that_differ_and_no_value() {
        let server = |name: &str, labels: serde_json::Value| super::NewServer {
            name: name.to_owned(),
            provider: Some("fake".into()),
            provider_ref: Some("101".into()),
            labels: labels.as_object().cloned().unwrap_or_default(),
            request_key: Some("acc_1:adopt:101".into()),
            ..super::NewServer::default()
        };
        let first = super::fingerprint(&server("web-one", json!({ "team": "red" })));
        let other = super::fingerprint(&server("db-two", json!({ "team": "blue" })));
        assert_eq!(super::differing(&first, &other), ["name", "labels"]);
        assert_eq!(super::differing(&first, &first), Vec::<&str>::new());
        let renamed = super::fingerprint(&server("db-two", json!({ "team": "red" })));
        assert_eq!(super::differing(&first, &renamed), ["name"]);
        let whole = ever_one_auth::tokens::hash("[\"web-one\"]");
        assert_eq!(super::differing(&whole, &other), Vec::<&str>::new());

        let said = super::reused(&super::differing(&first, &other)).to_string();
        assert!(said.contains("`name`, `labels`"), "{said}");
        for value in ["web-one", "db-two", "red", "blue", "fake", "101", "acc_1"] {
            assert!(!said.contains(value), "{value}: {said}");
        }
        let said = super::reused(&[]).to_string();
        assert!(
            said.contains("another input") && !said.contains('`'),
            "{said}"
        );
    }
}
