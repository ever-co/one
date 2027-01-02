//! Compute targets (spec 024 / H03 decisions 4–8): the registry of places workloads run.
//!
//! - **A server is a node target** (decision 5). Creating a server writes its target in the same
//!   transaction ([`insert_node`]); deleting one tombstones the target through a trigger of the
//!   migration, whichever code path deletes the server. The sweep job heals a server that has no
//!   target (the backfill, run again).
//! - **Scope** (decision 6). A target with a workspace is that workspace's own. A target without
//!   one is a platform target: a workspace sees it only through an offer (to the workspace itself,
//!   or to every workspace on its plan), and never sees its `config` (what is behind it). An offer
//!   to exactly one workspace and to no plan is dedicated capacity.
//! - **Capabilities and health** (decisions 7, 8). The adapter registered for the kind computes
//!   the capabilities; without one, a node's are the facts its agent reported (architecture,
//!   region) and any other kind's are what was stored. A node's health is the age of its
//!   server's heartbeat, computed when read: silent for three beats is `unreachable`. Nothing
//!   is done to what runs there. The sweep job writes the change down and announces it.
//! - **One action per operation** ([`actions`]): the REST routes under `/v1/compute/targets`,
//!   `/v1/actions`, MCP and `ever-one targets` all run them.
//! - The [`TargetRegistrar`] behind the `TargetDirectory` slot lets an adapter plugin register its
//!   own targets without depending on this plugin (decision 7b).

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Json, Router};
use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload_target::{
    AgentLink, AgentRole, BuildCapability, Capabilities, ListedTarget, MAX_LISTED_TARGETS,
    PublicAddresses, SingleUseToken, TargetDraft, TargetHealth, TargetKind, TargetRegistrar,
    TargetReport, TargetRow,
};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext, JobHandler, JobOutcome};
use ever_one_tenancy::Access;
use serde_json::{Map, Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::{Deps, pg};

/// The job that heals missing node targets and writes health changes down.
pub(crate) const SWEEP_JOB: &str = "compute.targets_sweep";
/// The staff scope that manages platform targets and their offers.
pub(crate) const STAFF_SCOPE: &str = "compute";
/// The isolation levels an offer may state, weakest first (spec 051 decision 3 owns them).
pub(crate) const ISOLATION_LEVELS: [&str; 4] = ["trusted", "hardened", "sandboxed", "vm"];
/// The kinds a person may create here: the adapters' own kinds register through the directory.
const CREATABLE: [TargetKind; 3] = [TargetKind::Fake, TargetKind::Kubernetes, TargetKind::Gitops];

/// A target with its server's facts. A node's health is its server's heartbeat age: the agent
/// beats every 20 seconds, so 60 seconds of silence are three missed beats. A node that answers
/// is `degraded` while one of its host findings counts (spec 025 decision 17a).
const SELECT: &str = "SELECT t.id, t.workspace_id, t.kind, t.name, t.labels, t.config, \
        t.capabilities, t.capacity, t.created_at, t.server_id, \
        t.health AS health_stored, \
        CASE WHEN t.server_id IS NULL THEN t.health ELSE \
             CASE WHEN s.last_seen_at IS NULL THEN 'unknown' \
                  WHEN s.last_seen_at <= now() - interval '60 seconds' THEN 'unreachable' \
                  WHEN EXISTS (SELECT 1 FROM p_compute.host_findings f \
                                WHERE f.server_id = s.id AND f.counted) THEN 'degraded' \
                  ELSE 'healthy' END END AS health_now, \
        CASE WHEN t.server_id IS NULL THEN t.health_at ELSE s.last_seen_at END AS health_seen, \
        s.info AS server_info, s.region AS server_region, s.facts AS server_facts, \
        s.labels AS server_labels, s.roles AS server_roles, s.provider AS server_provider \
   FROM p_compute.targets t \
   LEFT JOIN p_compute.servers s ON s.id = t.server_id";

/// A target row as stored, with its server's facts.
struct Stored {
    id: String,
    workspace: Option<String>,
    kind: TargetKind,
    name: String,
    labels: Value,
    config: Value,
    capabilities: Value,
    capacity: Value,
    health: TargetHealth,
    health_at: Option<OffsetDateTime>,
    created_at: OffsetDateTime,
    server: Option<String>,
    info: Option<Value>,
    region: Option<String>,
    /// The node's facts as its agent sent them in `hello` (spec 025 decision 17).
    facts: Option<Value>,
    /// The server's own labels, roles and provider (spec 025 decision 18).
    server_labels: Option<Value>,
    server_roles: Option<Vec<String>>,
    server_provider: Option<String>,
}

/// Reads a row; `None` for a target of a kind this release does not know (a newer release
/// added it): such a row is skipped, never read as another kind.
fn stored(r: &sqlx::postgres::PgRow) -> Result<Option<Stored>, sqlx::Error> {
    let kind: String = r.try_get("kind")?;
    let Some(kind) = TargetKind::parse(&kind) else {
        return Ok(None);
    };
    let health: String = r.try_get("health_now")?;
    Ok(Some(Stored {
        id: r.try_get("id")?,
        workspace: r.try_get("workspace_id")?,
        kind,
        name: r.try_get("name")?,
        labels: r.try_get("labels")?,
        config: r.try_get("config")?,
        capabilities: r.try_get("capabilities")?,
        capacity: r.try_get("capacity")?,
        health: TargetHealth::parse(&health).unwrap_or_default(),
        health_at: r.try_get("health_seen")?,
        created_at: r.try_get("created_at")?,
        server: r.try_get("server_id")?,
        info: r.try_get("server_info")?,
        region: r.try_get("server_region")?,
        facts: r.try_get("server_facts")?,
        server_labels: r.try_get("server_labels")?,
        server_roles: r.try_get("server_roles")?,
        server_provider: r.try_get("server_provider")?,
    }))
}

/// The architecture an agent reported, in the capability set's words.
fn arch_of(info: &Value) -> Option<String> {
    let arch = info.get("arch")?.as_str()?.trim().to_ascii_lowercase();
    Some(match arch.as_str() {
        "" => return None,
        "x86_64" | "amd64" | "x64" => "x86_64".to_owned(),
        "aarch64" | "arm64" => "arm64".to_owned(),
        _ => arch,
    })
}

/// What a node can do, from its facts alone (no adapter serves nodes until spec H05): where
/// images must be built for and where it is. Every verb stays unclaimed.
fn node_capabilities(
    info: Option<&Value>,
    region: Option<&str>,
    facts: Option<&Value>,
) -> Capabilities {
    // The heartbeat's facts first; the link's `hello` fills in what the heartbeat lacks.
    let arch = info.and_then(arch_of).or_else(|| facts.and_then(arch_of));
    let region = region
        .filter(|r| !r.is_empty())
        .or_else(|| fact(facts, "region_hint").and_then(Value::as_str));
    let build = build_of(facts, arch.as_deref());
    // What its agent can hold (`extra.volumes`, spec 034 / H13).
    let volumes = fact(facts, "extra").and_then(|e| e.get("volumes"));
    let volume_flag = |key: &str| {
        volumes
            .and_then(|v| v.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    Capabilities {
        arch: arch.into_iter().collect(),
        regions: region.map(str::to_owned).into_iter().collect(),
        gpu: fact(facts, "gpu").and_then(Value::as_bool).unwrap_or(false),
        build,
        volume_drivers: volumes
            .and_then(|v| v.get("drivers"))
            .and_then(Value::as_array)
            .map(|d| {
                d.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        volume_encryption: volume_flag("encryption"),
        volume_io_limits: volume_flag("io_limits"),
        // What its edge serves beyond the stock proxy (`extra.edge.modules`, spec 027 / H06):
        // `layer4`, `rate_limit`.
        edge_modules: fact(facts, "extra")
            .and_then(|e| e.pointer("/edge/modules"))
            .and_then(Value::as_array)
            .map(|m| {
                m.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        // Runs inside a ready replica (`extra.jobs.exec`, spec 040 decision 16).
        jobs_exec_mode: fact(facts, "extra")
            .and_then(|e| e.pointer("/jobs/exec"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        // Host tasks (`extra.jobs.host`, spec 040 decision 27).
        jobs_host_tasks: fact(facts, "extra")
            .and_then(|e| e.pointer("/jobs/host"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        ..Capabilities::default()
    }
}

/// The build capability a node's agent reports when it can build (`extra.build`, spec 032 /
/// H11), for the node's own architecture when the agent names none.
fn build_of(facts: Option<&Value>, arch: Option<&str>) -> Option<BuildCapability> {
    let reported = fact(facts, "extra")?.get("build")?;
    let mut build: BuildCapability = serde_json::from_value(reported.clone()).ok()?;
    if build.arch.is_empty() {
        build.arch = arch.map(str::to_owned).into_iter().collect();
    }
    Some(build)
}

fn fact<'a>(facts: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    facts.and_then(|f| f.get(key)).filter(|v| !v.is_null())
}

/// What a node has room for, as its agent reported it.
fn node_capacity(info: Option<&Value>, facts: Option<&Value>) -> Value {
    let mut out = Map::new();
    for key in ["cpus", "memory_mib"] {
        let reported = info
            .and_then(|i| i.get(key))
            .filter(|v| v.is_number())
            .or_else(|| fact(facts, key).filter(|v| v.is_number()));
        if let Some(n) = reported {
            out.insert(key.to_owned(), n.clone());
        }
    }
    // The room on the node's largest data mount, as the agent last reported it.
    let largest = fact(facts, "disks")
        .and_then(Value::as_array)
        .and_then(|disks| {
            disks
                .iter()
                .max_by_key(|d| d.get("size_mib").and_then(Value::as_u64).unwrap_or(0))
        });
    if let Some(disk) = largest {
        for (key, field) in [("disk_mib", "size_mib"), ("disk_free_mib", "free_mib")] {
            if let Some(n) = disk.get(field).filter(|v| v.is_number()) {
                out.insert(key.to_owned(), n.clone());
            }
        }
    }
    Value::Object(out)
}

/// The target as adapters and other plugins see it: facts, health, and the capabilities the
/// kind's adapter computes from them.
/// The most addresses of one family a node's DNS records point at.
const MAX_ADDRESSES: usize = 8;

/// The public addresses in a node's facts (`addresses.public_v4`, `addresses.public_v6`; spec 027
/// / H06 decision 12a). Each must parse as an address of its family, else it is dropped: the
/// facts come from the node, and DNS records are written from them.
fn public_addresses(addresses: &Value) -> PublicAddresses {
    let list = |key: &str, v6: bool| -> Vec<String> {
        addresses
            .get(key)
            .and_then(Value::as_array)
            .map(|all| {
                all.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|a| a.trim().parse::<std::net::IpAddr>().ok())
                    .filter(|ip| ip.is_ipv6() == v6 && !ip.is_unspecified() && !ip.is_loopback())
                    .map(|ip| ip.to_string())
                    .take(MAX_ADDRESSES)
                    .collect()
            })
            .unwrap_or_default()
    };
    PublicAddresses {
        v4: list("public_v4", false),
        v6: list("public_v6", true),
    }
}

fn row(deps: &Deps, s: &Stored) -> TargetRow {
    let mut row = TargetRow::new(&s.id, s.kind, &s.name);
    row.workspace = s.workspace.as_deref().and_then(|w| w.parse().ok());
    row.labels = s
        .labels
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    row.config = s.config.clone();
    row.health = s.health;
    let node = s.kind == TargetKind::Node;
    if node {
        // A node carries its server's labels and Ever One's system labels (decision 18), so a
        // placement's `labels`, `selector` and `group` constraints read the server.
        if let Some(labels) = &s.server_labels {
            row.labels.extend(crate::labels::from_json(labels));
        }
        let facts = s.facts.as_ref();
        if let Some(addresses) = facts.and_then(|f| f.get("addresses")) {
            row.addresses = public_addresses(addresses);
        }
        row.labels.extend(crate::labels::system(
            facts.and_then(|f| f.get("arch")).and_then(Value::as_str),
            s.server_provider.as_deref().or_else(|| {
                facts
                    .and_then(|f| f.get("provider_hint"))
                    .and_then(Value::as_str)
            }),
            s.region.as_deref().or_else(|| {
                facts
                    .and_then(|f| f.get("region_hint"))
                    .and_then(Value::as_str)
            }),
            s.server_roles.as_deref().unwrap_or_default(),
        ));
        row.labels.extend(crate::labels::cloud(facts));
    }
    row.capacity = if node {
        node_capacity(s.info.as_ref(), s.facts.as_ref())
    } else {
        s.capacity.clone()
    };
    // A node's capabilities start from its facts (architecture, region, GPU); the kind's
    // adapter, when one is registered, adds what it can run there (spec 026 / H05).
    row.capabilities = if node {
        node_capabilities(s.info.as_ref(), s.region.as_deref(), s.facts.as_ref())
    } else {
        Capabilities::parse_stored(&s.capabilities)
    };
    if let Some(adapter) = deps.adapters.get(s.kind) {
        row.capabilities = adapter.capabilities(&row);
    }
    row
}

/// Who is looking at a target.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Audience {
    /// A member of the workspace that owns it.
    Owner,
    /// A member of a workspace it is offered to: never shown what is behind it.
    Offered,
    /// Staff managing platform capacity.
    Staff,
}

fn ts(t: Option<OffsetDateTime>) -> Option<String> {
    t.and_then(|t| {
        t.format(&time::format_description::well_known::Rfc3339)
            .ok()
    })
}

/// A target's JSON for one audience.
fn view(deps: &Deps, s: &Stored, audience: Audience, offer: Option<Value>) -> Value {
    let row = row(deps, s);
    let mut out = json!({
        "id": s.id,
        "scope": if s.workspace.is_some() { "workspace" } else { "platform" },
        "kind": s.kind.as_str(),
        "name": s.name,
        "labels": row.labels,
        "health": s.health.as_str(),
        "health_at": ts(s.health_at),
        "capabilities": row.capabilities,
        "capacity": row.capacity,
        "created_at": ts(Some(s.created_at)),
    });
    if audience != Audience::Offered {
        out["config"] = s.config.clone();
    }
    if let Some(offer) = offer {
        out[if audience == Audience::Staff {
            "offers"
        } else {
            "offer"
        }] = offer;
    }
    out
}

/// Whether `name` is 1–63 lowercase letters, digits and hyphens, not starting with a hyphen (a
/// server's rule: a server's target carries its name).
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Checks a `labels` object: at most 32 `key=value` pairs of at most 63 characters, and no
/// `ever.*` key (the platform sets those).
fn check_labels(labels: Option<&Value>) -> Result<Value, OneError> {
    let Some(labels) = labels.filter(|l| !l.is_null()) else {
        return Ok(json!({}));
    };
    let map = labels
        .as_object()
        .ok_or_else(|| OneError::invalid("labels are an object of strings"))?;
    if map.len() > 32 {
        return Err(OneError::invalid("a target has at most 32 labels"));
    }
    for (key, value) in map {
        let key_ok = !key.is_empty()
            && key.len() <= 63
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'/'));
        let value_ok = value
            .as_str()
            .is_some_and(|v| v.len() <= 63 && !v.chars().any(char::is_control));
        if !key_ok || !value_ok {
            return Err(OneError::invalid(format!(
                "label `{key}`: keys and values are at most 63 characters"
            )));
        }
        if key.starts_with("ever.") {
            return Err(OneError::invalid(format!(
                "label `{key}`: `ever.*` labels are set by the platform"
            )));
        }
    }
    Ok(labels.clone())
}

/// A key that names a credential: a target's settings hold references, never secret values.
fn names_a_secret(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "token",
        "password",
        "secret",
        "kubeconfig",
        "private_key",
        "credential",
    ]
    .iter()
    .any(|word| key.contains(word))
}

fn secret_key_in(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) => map.iter().find_map(|(k, v)| {
            if names_a_secret(k) {
                Some(k.as_str())
            } else {
                secret_key_in(v)
            }
        }),
        Value::Array(items) => items.iter().find_map(secret_key_in),
        _ => None,
    }
}

/// Checks a `config` object: small, no key that names a credential, and (the fake's
/// `capabilities`) only keys of the closed capability set.
fn check_config(config: Option<&Value>) -> Result<Value, OneError> {
    let Some(config) = config.filter(|c| !c.is_null()) else {
        return Ok(json!({}));
    };
    if !config.is_object() {
        return Err(OneError::invalid("config is an object"));
    }
    if config.to_string().len() > 16 * 1024 {
        return Err(OneError::invalid("config is at most 16 KiB"));
    }
    if let Some(key) = secret_key_in(config) {
        return Err(OneError::invalid(format!(
            "config key `{key}` names a credential: a target's settings never hold a secret value"
        )));
    }
    if let Some(stated) = config.get("capabilities") {
        Capabilities::parse(stated).map_err(OneError::invalid)?;
    }
    Ok(config.clone())
}

fn new_id() -> String {
    format!("tgt_{}", ulid::Ulid::new().to_string().to_lowercase())
}

/// Tells the workspaces that see a target that it changed: its owner, or (a platform target)
/// every workspace it is offered to by name. Workspaces that see it through a plan offer learn
/// of it at their next read.
async fn announce(
    tx: &mut sqlx::PgConnection,
    target: &str,
    workspace: Option<&str>,
) -> Result<(), OneError> {
    let audience: Vec<String> = match workspace {
        Some(ws) => vec![ws.to_owned()],
        None => sqlx::query(
            "SELECT workspace_id FROM p_compute.target_offers
              WHERE target_id = $1 AND workspace_id IS NOT NULL",
        )
        .bind(target)
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?
        .iter()
        .filter_map(|r| r.try_get("workspace_id").ok())
        .collect(),
    };
    for ws in audience {
        OutboxWriter::append(
            &mut *tx,
            &PendingEvent::new(
                format!("compute:{ws}"),
                ever_one_deploy_api::workload_target::TARGETS_CHANGED,
                json!({ "id": target }),
            ),
        )
        .await
        .map_err(OneError::from)?;
    }
    Ok(())
}

async fn audit(
    tx: &mut sqlx::PgConnection,
    principal: &Principal,
    workspace: Option<WorkspaceId>,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    let mut entry = ever_one_audit::Entry::new(principal, action)
        .target(format!("target:{target}"))
        .data(data);
    if let Some(ws) = workspace {
        entry = entry.in_workspace(ws);
    }
    ever_one_audit::record(&mut *tx, &entry)
        .await
        .map(|_| ())
        .map_err(OneError::from)
}

fn name_taken(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
}

/// Writes the node target of a new server, in the server's own transaction (decision 5). The
/// target is `tgt_<the server's ULID>` and carries the server's name; when another target of the
/// scope already has that name, the id's tail is appended. A server of the installation's
/// platform workspace (decision 6a) gets a platform target.
pub(crate) async fn insert_node(
    tx: &mut sqlx::PgConnection,
    deps: &Deps,
    server: &str,
    workspace: &str,
    name: &str,
    created_by: Option<&str>,
) -> Result<String, OneError> {
    let id = format!("tgt_{}", server.strip_prefix("srv_").unwrap_or(server));
    let scope =
        (deps.settings.platform_workspace.as_deref() != Some(workspace)).then_some(workspace);
    let taken = sqlx::query(
        "SELECT 1 FROM p_compute.targets
          WHERE coalesce(workspace_id, '~platform') = coalesce($1, '~platform')
            AND name = $2 AND deleted_at IS NULL",
    )
    .bind(scope)
    .bind(name)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    .is_some();
    let name = if taken {
        let tail = &id[id.len().saturating_sub(6)..];
        format!("{name}-{tail}")
    } else {
        name.to_owned()
    };
    sqlx::query(
        "INSERT INTO p_compute.targets (id, workspace_id, kind, name, config, server_id, created_by)
         VALUES ($1, $2, 'node', $3, $4, $5, $6)",
    )
    .bind(&id)
    .bind(scope)
    .bind(&name)
    .bind(json!({ "server_id": server }))
    .bind(server)
    .bind(created_by)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    announce(tx, &id, scope).await?;
    Ok(id)
}

/// Tells a server's workspace that its node target is gone (the trigger tombstoned it in this
/// transaction).
pub(crate) async fn announce_node_removed(
    tx: &mut sqlx::PgConnection,
    server: &str,
) -> Result<(), OneError> {
    let row = sqlx::query("SELECT id, workspace_id FROM p_compute.targets WHERE server_id = $1")
        .bind(server)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
    if let Some(row) = row {
        let id: String = row.try_get("id").map_err(pg)?;
        let workspace: Option<String> = row.try_get("workspace_id").map_err(pg)?;
        announce(tx, &id, workspace.as_deref()).await?;
    }
    Ok(())
}

/// A deleted team's own targets go with it and no offer names it any more. (Its servers are
/// deleted by the same consumer, and their node targets with them.)
pub(crate) async fn team_deleted(deps: &Deps, workspace: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_compute.targets SET deleted_at = now()
          WHERE workspace_id = $1 AND deleted_at IS NULL AND server_id IS NULL",
    )
    .bind(workspace)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    sqlx::query("DELETE FROM p_compute.target_offers WHERE workspace_id = $1")
        .bind(workspace)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    Ok(())
}

// ── reads ────────────────────────────────────────────────────────────────────────────────────

/// What a workspace may see: its own targets, and platform targets offered to it or to its plan.
/// `$1` is the workspace, `$2` its plan (or NULL). Each row carries the offer that applies.
fn visible_sql(only: bool) -> String {
    format!(
        "SELECT base.*, \
            (SELECT o.isolation_level FROM p_compute.target_offers o \
              WHERE o.target_id = base.id \
                AND (o.workspace_id = $1 OR ($2::text IS NOT NULL AND o.plan = $2)) \
              ORDER BY (o.workspace_id IS NOT NULL) DESC LIMIT 1) AS offer_isolation, \
            ((SELECT count(*) FROM p_compute.target_offers o WHERE o.target_id = base.id) = 1 \
              AND EXISTS (SELECT 1 FROM p_compute.target_offers o \
                           WHERE o.target_id = base.id AND o.workspace_id = $1)) AS offer_dedicated \
           FROM ({SELECT} WHERE t.deleted_at IS NULL) base \
          WHERE (base.workspace_id = $1 \
                 OR (base.workspace_id IS NULL AND EXISTS ( \
                       SELECT 1 FROM p_compute.target_offers o \
                        WHERE o.target_id = base.id \
                          AND (o.workspace_id = $1 OR ($2::text IS NOT NULL AND o.plan = $2))))) \
            {} \
          ORDER BY (base.workspace_id IS NULL), base.name",
        if only { "AND base.id = $3" } else { "" }
    )
}

fn visible_view(deps: &Deps, r: &sqlx::postgres::PgRow) -> Result<Option<Value>, OneError> {
    let Some(s) = stored(r).map_err(pg)? else {
        return Ok(None);
    };
    if s.workspace.is_some() {
        return Ok(Some(view(deps, &s, Audience::Owner, None)));
    }
    let isolation: Option<String> = r.try_get("offer_isolation").map_err(pg)?;
    let dedicated: bool = r.try_get("offer_dedicated").map_err(pg)?;
    Ok(Some(view(
        deps,
        &s,
        Audience::Offered,
        Some(json!({ "isolation_level": isolation, "dedicated": dedicated })),
    )))
}

/// A target a workspace may place on: its own, or a platform target offered to it (then with
/// the isolation level its offer states).
pub(crate) struct Usable {
    pub(crate) row: TargetRow,
    pub(crate) isolation: Option<String>,
}

/// The target `id` when `workspace` may place on it.
pub(crate) async fn usable(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<Usable>, OneError> {
    let plan = deps.gates.plan(workspace).await?;
    let found = sqlx::query(sqlx::AssertSqlSafe(visible_sql(true)))
        .bind(workspace.to_string())
        .bind(plan)
        .bind(id)
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?;
    let Some(found) = found else {
        return Ok(None);
    };
    let Some(s) = stored(&found).map_err(pg)? else {
        return Ok(None);
    };
    let isolation = if s.workspace.is_some() {
        None
    } else {
        found
            .try_get::<Option<String>, _>("offer_isolation")
            .map_err(pg)?
    };
    Ok(Some(Usable {
        row: row(deps, &s),
        isolation,
    }))
}

/// The live target `id`, whoever owns it: for a resource that is already placed there.
pub(crate) async fn by_id(deps: &Deps, id: &str) -> Result<Option<TargetRow>, OneError> {
    let found = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{SELECT} WHERE t.id = $1 AND t.deleted_at IS NULL"
    )))
    .bind(id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    match found {
        Some(r) => row_of(deps, &r),
        None => Ok(None),
    }
}

async fn offers_of(deps: &Deps, target: &str) -> Result<Value, OneError> {
    let rows = sqlx::query(
        "SELECT plan, workspace_id, isolation_level, created_at FROM p_compute.target_offers
          WHERE target_id = $1 ORDER BY created_at",
    )
    .bind(target)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut out = Vec::new();
    for r in &rows {
        out.push(json!({
            "plan": r.try_get::<Option<String>, _>("plan").map_err(pg)?,
            "workspace": r.try_get::<Option<String>, _>("workspace_id").map_err(pg)?,
            "isolation_level": r.try_get::<String, _>("isolation_level").map_err(pg)?,
            "created_at": ts(Some(r.try_get("created_at").map_err(pg)?)),
        }));
    }
    Ok(Value::Array(out))
}

/// The targets a workspace sees (`scope`: `all`, `workspace` or `platform`), or, for staff,
/// every platform target of the installation with its offers (`installation`).
pub(crate) async fn list(
    deps: &Deps,
    cx: &ActionContext,
    scope: Option<&str>,
) -> Result<Value, OneError> {
    let scope = scope.unwrap_or("all");
    if scope == "installation" {
        deps.staff.require(&cx.principal, STAFF_SCOPE).await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{SELECT} WHERE t.deleted_at IS NULL AND t.workspace_id IS NULL ORDER BY t.name"
        )))
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?;
        let mut out = Vec::new();
        for r in &rows {
            let Some(s) = stored(r).map_err(pg)? else {
                continue;
            };
            let offers = offers_of(deps, &s.id).await?;
            out.push(view(deps, &s, Audience::Staff, Some(offers)));
        }
        return Ok(Value::Array(out));
    }
    if !matches!(scope, "all" | "workspace" | "platform") {
        return Err(OneError::invalid(
            "scope is `all`, `workspace`, `platform` or (staff) `installation`",
        ));
    }
    let plan = deps.gates.plan(cx.workspace).await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(visible_sql(false)))
        .bind(cx.workspace.to_string())
        .bind(plan)
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?;
    // Spec 044 / H23: the targets a role binding names, unless the role reads them all.
    let filter = deps
        .tenancy
        .visible(&cx.principal, cx.workspace, "compute:read")
        .await?;
    let mut out = Vec::new();
    for r in &rows {
        let Some(v) = visible_view(deps, r)? else {
            continue;
        };
        let reached = v["id"]
            .as_str()
            .is_some_and(|id| filter.matches(&target_scope(id)));
        if (scope == "all" || v["scope"] == scope) && reached {
            out.push(v);
        }
    }
    Ok(Value::Array(out))
}

fn missing(id: &str) -> OneError {
    // The same answer for a target that does not exist and one of another workspace.
    OneError::not_found(format!("target `{id}`"))
}

/// One target, for a workspace that may see it; staff also read a platform target that is
/// offered to nobody yet.
pub(crate) async fn get(deps: &Deps, cx: &ActionContext, id: &str) -> Result<Value, OneError> {
    let plan = deps.gates.plan(cx.workspace).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(visible_sql(true)))
        .bind(cx.workspace.to_string())
        .bind(plan)
        .bind(id)
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?;
    if let Some(r) = row {
        return visible_view(deps, &r)?.ok_or_else(|| missing(id));
    }
    if deps
        .staff
        .require(&cx.principal, STAFF_SCOPE)
        .await
        .is_err()
    {
        return Err(missing(id));
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{SELECT} WHERE t.id = $1 AND t.deleted_at IS NULL AND t.workspace_id IS NULL"
    )))
    .bind(id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    .ok_or_else(|| missing(id))?;
    let s = stored(&row).map_err(pg)?.ok_or_else(|| missing(id))?;
    let offers = offers_of(deps, &s.id).await?;
    Ok(view(deps, &s, Audience::Staff, Some(offers)))
}

/// A target's capabilities and capacity alone.
pub(crate) async fn capabilities(
    deps: &Deps,
    cx: &ActionContext,
    id: &str,
) -> Result<Value, OneError> {
    let target = get(deps, cx, id).await?;
    Ok(json!({
        "target": id,
        "kind": target["kind"],
        "capabilities": target["capabilities"],
        "capacity": target["capacity"],
    }))
}

// ── writes ───────────────────────────────────────────────────────────────────────────────────

/// Creates a `fake`, `kubernetes` or `gitops` target in the caller's workspace, or (staff, `scope:
/// "platform"`) a platform target. Node targets come from servers.
pub(crate) async fn create(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<Value, OneError> {
    let kind = required_str(input, "kind")?;
    let kind = TargetKind::parse(kind)
        .filter(|k| CREATABLE.contains(k))
        .ok_or_else(|| {
            OneError::invalid(format!(
                "a `{kind}` target is not created here: `fake`, `kubernetes` or `gitops` \
                 (a node target comes with its server)"
            ))
        })?;
    if kind == TargetKind::Fake && deps.adapters.get(TargetKind::Fake).is_none() {
        return Err(OneError::NotConfigured(
            "fake targets are for tests: this installation has no fake adapter".into(),
        ));
    }
    let name = required_str(input, "name")?;
    if !valid_name(name) {
        return Err(OneError::invalid(
            "a target name is 1–63 lowercase letters, digits and hyphens",
        ));
    }
    let labels = check_labels(input.get("labels"))?;
    let config = check_config(input.get("config"))?;
    let platform = match input.get("scope").and_then(Value::as_str) {
        None | Some("workspace") => false,
        Some("platform") => {
            deps.staff.require(&cx.principal, STAFF_SCOPE).await?;
            true
        }
        Some(_) => return Err(OneError::invalid("scope is `workspace` or `platform`")),
    };
    let workspace = (!platform).then(|| cx.workspace.to_string());
    let id = new_id();
    // What the kind's adapter says the target can do, from its settings (the fake reads them).
    let mut draft = TargetRow::new(&id, kind, name);
    draft.config = config.clone();
    let capabilities = deps
        .adapters
        .get(kind)
        .map(|a| a.capabilities(&draft))
        .unwrap_or_default();

    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let inserted = sqlx::query(
        "INSERT INTO p_compute.targets
             (id, workspace_id, kind, name, labels, config, capabilities, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(&id)
    .bind(&workspace)
    .bind(kind.as_str())
    .bind(name)
    .bind(&labels)
    .bind(&config)
    .bind(capabilities.to_value())
    .bind(cx.principal.account().map(|a| a.to_string()))
    .execute(&mut *tx)
    .await;
    if let Err(e) = inserted {
        return Err(if name_taken(&e) {
            OneError::conflict(format!("name-taken: a target named `{name}` exists"))
        } else {
            pg(e)
        });
    }
    audit(
        &mut tx,
        &cx.principal,
        Some(cx.workspace),
        "compute.target_created",
        &id,
        json!({ "kind": kind.as_str(), "name": name, "scope": if platform { "platform" } else { "workspace" } }),
    )
    .await?;
    announce(&mut tx, &id, workspace.as_deref()).await?;
    tx.commit().await.map_err(pg)?;
    get(deps, cx, &id).await
}

/// The live target `id` when the caller may change it: its own workspace's, or (staff) a
/// platform target.
async fn writable(deps: &Deps, cx: &ActionContext, id: &str) -> Result<Stored, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{SELECT} WHERE t.id = $1 AND t.deleted_at IS NULL"
    )))
    .bind(id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    .ok_or_else(|| missing(id))?;
    let s = stored(&row).map_err(pg)?.ok_or_else(|| missing(id))?;
    match &s.workspace {
        Some(ws) if *ws == cx.workspace.to_string() => Ok(s),
        Some(_) => Err(missing(id)),
        None => {
            deps.staff
                .require(&cx.principal, STAFF_SCOPE)
                .await
                .map_err(|_| missing(id))?;
            Ok(s)
        }
    }
}

/// Removes a target (a tombstone). A node target goes with its server.
pub(crate) async fn delete(deps: &Deps, cx: &ActionContext, id: &str) -> Result<Value, OneError> {
    let s = writable(deps, cx, id).await?;
    if s.server.is_some() {
        return Err(OneError::conflict(
            "node-target: a node target goes with its server; remove the server",
        ));
    }
    // Asked across every workspace: a platform target's users are other workspaces' resources.
    let uses = deps.usage.of(id).await?;
    if !uses.is_empty() {
        return Err(OneError::conflict(format!(
            "target-in-use: {}; move them to another target first",
            uses.join(", ")
        )));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // The workspaces it was offered to are told before the offers go.
    announce(&mut tx, id, s.workspace.as_deref()).await?;
    sqlx::query(
        "UPDATE p_compute.targets SET deleted_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    sqlx::query("DELETE FROM p_compute.target_offers WHERE target_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    audit(
        &mut tx,
        &cx.principal,
        Some(cx.workspace),
        "compute.target_deleted",
        id,
        json!({ "kind": s.kind.as_str(), "name": s.name }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": id, "deleted": true }))
}

/// Who an offer is for: exactly one of a workspace and a plan.
fn offer_subject(input: &Value) -> Result<(Option<String>, Option<String>), OneError> {
    let workspace = input.get("workspace").and_then(Value::as_str);
    let plan = input.get("plan").and_then(Value::as_str);
    match (workspace, plan) {
        (Some(ws), None) => {
            let ws: WorkspaceId = ws
                .parse()
                .map_err(|_| OneError::invalid("workspace is a workspace id"))?;
            Ok((Some(ws.to_string()), None))
        }
        (None, Some(plan)) if valid_name(plan) => Ok((None, Some(plan.to_owned()))),
        (None, Some(_)) => Err(OneError::invalid("plan is a plan key")),
        _ => Err(OneError::invalid(
            "an offer names exactly one of `workspace` and `plan`",
        )),
    }
}

/// A platform target the staff caller may change offers of.
async fn platform_target(deps: &Deps, cx: &ActionContext, id: &str) -> Result<Stored, OneError> {
    deps.staff.require(&cx.principal, STAFF_SCOPE).await?;
    let s = writable(deps, cx, id).await?;
    if s.workspace.is_some() {
        return Err(OneError::invalid(
            "only a platform target is offered: a workspace's own target is already its own",
        ));
    }
    Ok(s)
}

/// Offers a platform target to one workspace or to a plan (staff). Offering again changes the
/// isolation level.
pub(crate) async fn offer(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<Value, OneError> {
    let id = required_str(input, "target")?;
    platform_target(deps, cx, id).await?;
    let (workspace, plan) = offer_subject(input)?;
    let isolation = input
        .get("isolation_level")
        .and_then(Value::as_str)
        .unwrap_or(ISOLATION_LEVELS[0]);
    if !ISOLATION_LEVELS.contains(&isolation) {
        return Err(OneError::invalid(
            "isolation_level is `trusted`, `hardened`, `sandboxed` or `vm`",
        ));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let conflict = if workspace.is_some() {
        "(target_id, workspace_id) WHERE workspace_id IS NOT NULL"
    } else {
        "(target_id, plan) WHERE plan IS NOT NULL"
    };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO p_compute.target_offers (target_id, plan, workspace_id, isolation_level, created_by)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT {conflict} DO UPDATE SET isolation_level = EXCLUDED.isolation_level"
    )))
    .bind(id)
    .bind(&plan)
    .bind(&workspace)
    .bind(isolation)
    .bind(cx.principal.account().map(|a| a.to_string()))
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    audit(
        &mut tx,
        &cx.principal,
        Some(cx.workspace),
        "compute.target_offered",
        id,
        json!({ "workspace": workspace, "plan": plan, "isolation_level": isolation }),
    )
    .await?;
    announce(&mut tx, id, None).await?;
    tx.commit().await.map_err(pg)?;
    get(deps, cx, id).await
}

/// Withdraws an offer (staff). What the workspace already placed there is not touched.
pub(crate) async fn unoffer(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<Value, OneError> {
    let id = required_str(input, "target")?;
    platform_target(deps, cx, id).await?;
    let (workspace, plan) = offer_subject(input)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // The workspace is told while the offer still names it.
    announce(&mut tx, id, None).await?;
    sqlx::query(
        "DELETE FROM p_compute.target_offers
          WHERE target_id = $1
            AND workspace_id IS NOT DISTINCT FROM $2 AND plan IS NOT DISTINCT FROM $3",
    )
    .bind(id)
    .bind(&workspace)
    .bind(&plan)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    audit(
        &mut tx,
        &cx.principal,
        Some(cx.workspace),
        "compute.target_unoffered",
        id,
        json!({ "workspace": workspace, "plan": plan }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    get(deps, cx, id).await
}

// ── the directory (decision 7b) ──────────────────────────────────────────────────────────────

/// What fills the `TargetDirectory` slot.
pub(crate) struct Registrar(pub(crate) Deps);

#[async_trait]
impl TargetRegistrar for Registrar {
    async fn create(&self, draft: TargetDraft) -> Result<String, OneError> {
        let deps = &self.0;
        if !valid_name(&draft.name) {
            return Err(OneError::invalid(
                "a target name is 1–63 lowercase letters, digits and hyphens",
            ));
        }
        let workspace = draft.workspace.map(|w| w.to_string());
        let labels = serde_json::to_value(&draft.labels).map_err(OneError::internal)?;
        let labels = check_labels(Some(&labels))?;
        let config = check_config(Some(&draft.config))?;
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        // One registration at a time per scope and name, so asking twice cannot create two.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtext('compute.targets:' || $1 || ':' || $2))",
        )
        .bind(workspace.as_deref().unwrap_or("~platform"))
        .bind(&draft.name)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        let existing = sqlx::query(
            "SELECT id, kind FROM p_compute.targets
              WHERE coalesce(workspace_id, '~platform') = coalesce($1, '~platform')
                AND name = $2 AND deleted_at IS NULL",
        )
        .bind(&workspace)
        .bind(&draft.name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        if let Some(row) = existing {
            let kind: String = row.try_get("kind").map_err(pg)?;
            if kind == draft.kind.as_str() {
                // The adapter asks again after a crash: the same target.
                return row.try_get("id").map_err(pg);
            }
            return Err(OneError::conflict(format!(
                "name-taken: a `{kind}` target named `{}` exists",
                draft.name
            )));
        }
        let id = new_id();
        sqlx::query(
            "INSERT INTO p_compute.targets
                 (id, workspace_id, kind, name, labels, config, capabilities, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(&id)
        .bind(&workspace)
        .bind(draft.kind.as_str())
        .bind(&draft.name)
        .bind(&labels)
        .bind(&config)
        .bind(draft.capabilities.to_value())
        .bind(draft.created_by.map(|a| a.to_string()))
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        audit(
            &mut tx,
            &Principal::System,
            draft.workspace,
            "compute.target_created",
            &id,
            json!({ "kind": draft.kind.as_str(), "name": draft.name, "by": "adapter" }),
        )
        .await?;
        announce(&mut tx, &id, workspace.as_deref()).await?;
        tx.commit().await.map_err(pg)?;
        Ok(id)
    }

    async fn remove(&self, target: &str) -> Result<(), OneError> {
        let deps = &self.0;
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        let row = sqlx::query(
            "SELECT workspace_id, server_id FROM p_compute.targets
              WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(target)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        let Some(row) = row else {
            return Ok(());
        };
        if row
            .try_get::<Option<String>, _>("server_id")
            .map_err(pg)?
            .is_some()
        {
            return Err(OneError::conflict(
                "node-target: a node target goes with its server",
            ));
        }
        let workspace: Option<String> = row.try_get("workspace_id").map_err(pg)?;
        announce(&mut tx, target, workspace.as_deref()).await?;
        sqlx::query("UPDATE p_compute.targets SET deleted_at = now() WHERE id = $1")
            .bind(target)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        sqlx::query("DELETE FROM p_compute.target_offers WHERE target_id = $1")
            .bind(target)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        audit(
            &mut tx,
            &Principal::System,
            workspace.as_deref().and_then(|w| w.parse().ok()),
            "compute.target_deleted",
            target,
            json!({ "by": "adapter" }),
        )
        .await?;
        tx.commit().await.map_err(pg)
    }

    async fn issue_agent_enrollment(
        &self,
        target: &str,
        role: AgentRole,
    ) -> Result<SingleUseToken, OneError> {
        // Stored as its hash, good for a day; a new one replaces the last.
        let token = crate::servers::new_enrolment_token();
        let updated = sqlx::query(
            "UPDATE p_compute.targets
                SET agent_enroll_hash = $2, agent_enroll_role = $3,
                    agent_enroll_expires_at = now() + interval '1 day'
              WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(target)
        .bind(ever_one_auth::tokens::hash(&token))
        .bind(role.as_str())
        .execute(&self.0.pool)
        .await
        .map_err(pg)?;
        if updated.rows_affected() == 0 {
            return Err(missing(target));
        }
        Ok(SingleUseToken::new(token))
    }

    async fn link(&self, target: &str) -> Result<Option<AgentLink>, OneError> {
        // A node target's agent is its server's (spec 025 / H04); other kinds have none yet
        // (the in-cluster agent is spec H07's).
        let server: Option<String> = sqlx::query_scalar(
            "SELECT server_id FROM p_compute.targets WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(target)
        .fetch_optional(&self.0.pool)
        .await
        .map_err(pg)?
        .flatten();
        Ok(server
            .filter(|server| self.0.links.get(server).is_some())
            .map(|server| {
                Arc::new(crate::link::Channel {
                    hub: self.0.links.clone(),
                    server,
                }) as AgentLink
            }))
    }

    async fn report(&self, target: &str, report: TargetReport) -> Result<(), OneError> {
        let deps = &self.0;
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        let row = sqlx::query(
            "SELECT workspace_id, health, server_id FROM p_compute.targets
              WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(target)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?
        .ok_or_else(|| missing(target))?;
        if row
            .try_get::<Option<String>, _>("server_id")
            .map_err(pg)?
            .is_some()
        {
            // A node's health is its heartbeat's, never an adapter's word.
            return Err(OneError::conflict(
                "node-target: a node target reports through its server",
            ));
        }
        let workspace: Option<String> = row.try_get("workspace_id").map_err(pg)?;
        let before: String = row.try_get("health").map_err(pg)?;
        sqlx::query(
            "UPDATE p_compute.targets
                SET health = $2, health_at = now(), capabilities = $3, capacity = $4
              WHERE id = $1",
        )
        .bind(target)
        .bind(report.health.as_str())
        .bind(report.capabilities.to_value())
        .bind(&report.capacity)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        // One event per change of health; capabilities alone are read at the next look.
        if before != report.health.as_str() {
            announce(&mut tx, target, workspace.as_deref()).await?;
        }
        tx.commit().await.map_err(pg)
    }

    async fn resolve(&self, target: &str) -> Result<Option<TargetRow>, OneError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{SELECT} WHERE t.id = $1 AND t.deleted_at IS NULL"
        )))
        .bind(target)
        .fetch_optional(&self.0.pool)
        .await
        .map_err(pg)?;
        match row {
            Some(r) => row_of(&self.0, &r),
            None => Ok(None),
        }
    }

    async fn of_server(&self, server: &str) -> Result<Option<TargetRow>, OneError> {
        // A server has at most one target (`targets_server`, unique).
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{SELECT} WHERE t.server_id = $1 AND t.deleted_at IS NULL"
        )))
        .bind(server)
        .fetch_optional(&self.0.pool)
        .await
        .map_err(pg)?;
        match row {
            Some(r) => row_of(&self.0, &r),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        workspace: WorkspaceId,
        kind: Option<TargetKind>,
    ) -> Result<Vec<ListedTarget>, OneError> {
        // The workspace's own targets only: a platform target (offered or not) is not its place.
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{SELECT} WHERE t.workspace_id = $1 AND t.deleted_at IS NULL
                        AND ($2::text IS NULL OR t.kind = $2)
                      ORDER BY t.name, t.id LIMIT $3"
        )))
        .bind(workspace.to_string())
        .bind(kind.map(TargetKind::as_str))
        .bind(i64::try_from(MAX_LISTED_TARGETS).unwrap_or(500))
        .fetch_all(&self.0.pool)
        .await
        .map_err(pg)?;
        let mut listed = Vec::with_capacity(rows.len());
        for r in &rows {
            let Some(s) = stored(r).map_err(pg)? else {
                continue;
            };
            // A node's agent is linked when this process holds its server's link (a link held by
            // another replica answers as not linked: links are not routed between replicas).
            let linked = s
                .server
                .as_deref()
                .is_some_and(|server| self.0.links.get(server).is_some());
            listed.push(ListedTarget {
                row: row(&self.0, &s),
                linked,
            });
        }
        Ok(listed)
    }
}

fn row_of(deps: &Deps, r: &sqlx::postgres::PgRow) -> Result<Option<TargetRow>, OneError> {
    Ok(stored(r).map_err(pg)?.map(|s| row(deps, &s)))
}

// ── the sweep ────────────────────────────────────────────────────────────────────────────────

/// The scheduled job behind [`SWEEP_JOB`].
pub(crate) struct Sweep(pub(crate) Deps);

#[async_trait]
impl JobHandler for Sweep {
    fn kind(&self) -> &'static str {
        SWEEP_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match sweep(&self.0).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// Heals and records: every live server has its node target (the migration's backfill, safe to
/// run again), the platform workspace's node targets are platform targets, and a node whose
/// health changed since it was last written down is updated and announced.
pub(crate) async fn sweep(deps: &Deps) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_compute.targets (id, workspace_id, kind, name, config, server_id, created_by, created_at)
         SELECT 'tgt_' || substr(s.id, 5), s.workspace_id, 'node',
                CASE WHEN row_number() OVER (PARTITION BY s.workspace_id, s.name ORDER BY s.created_at, s.id) = 1
                          AND NOT EXISTS (SELECT 1 FROM p_compute.targets n
                                           WHERE n.workspace_id = s.workspace_id AND n.name = s.name
                                             AND n.deleted_at IS NULL)
                     THEN s.name ELSE s.name || '-' || right(s.id, 6) END,
                jsonb_build_object('server_id', s.id), s.id, s.created_by, s.created_at
           FROM p_compute.servers s
          WHERE s.deleted_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM p_compute.targets t WHERE t.server_id = s.id)
         ON CONFLICT DO NOTHING",
    )
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    if let Some(platform) = &deps.settings.platform_workspace {
        sqlx::query(
            "UPDATE p_compute.targets t
                SET workspace_id = NULL,
                    name = CASE WHEN EXISTS (SELECT 1 FROM p_compute.targets p
                                              WHERE p.workspace_id IS NULL AND p.name = t.name
                                                AND p.deleted_at IS NULL)
                                THEN t.name || '-' || right(t.id, 6) ELSE t.name END
              WHERE t.kind = 'node' AND t.deleted_at IS NULL AND t.workspace_id = $1",
        )
        .bind(platform)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    }
    let changed = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT base.id, base.workspace_id, base.health_now FROM ({SELECT} \
          WHERE t.deleted_at IS NULL AND t.server_id IS NOT NULL \
          ) base WHERE base.health_stored IS DISTINCT FROM base.health_now"
    )))
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    for r in &changed {
        let id: String = r.try_get("id").map_err(pg)?;
        let workspace: Option<String> = r.try_get("workspace_id").map_err(pg)?;
        let health: String = r.try_get("health_now").map_err(pg)?;
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        let written = sqlx::query(
            "UPDATE p_compute.targets SET health = $2, health_at = now()
              WHERE id = $1 AND deleted_at IS NULL AND health IS DISTINCT FROM $2",
        )
        .bind(&id)
        .bind(&health)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        // Another worker may have written it first: one announcement per change.
        if written.rows_affected() == 1 {
            announce(&mut tx, &id, workspace.as_deref()).await?;
        }
        tx.commit().await.map_err(pg)?;
    }
    Ok(())
}

// ── actions ──────────────────────────────────────────────────────────────────────────────────

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr $(, object = |$sin:ident| $scope:expr)? $(, scoping = $filtered:ident)?) => {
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
            $(
                fn scoping(&self) -> ever_one_plugin_api::Scoping {
                    ever_one_plugin_api::Scoping::Object
                }
                async fn object_scope(
                    &self,
                    _cx: &ActionContext,
                    $sin: &Value,
                ) -> Result<ever_one_core::AccessScope, OneError> {
                    $scope
                }
            )?
            $(
                fn scoping(&self) -> ever_one_plugin_api::Scoping {
                    ever_one_plugin_api::Scoping::$filtered
                }
            )?
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("the compute plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

/// A target's access scope (spec 044 / H23 decision 1): its id, which a role binding on the
/// target (`ScopeRef::Target`) names. A target's labels are not part of it, so a condition on
/// labels never matches a target.
fn target_scope(id: &str) -> ever_one_core::AccessScope {
    ever_one_core::AccessScope {
        target: Some(id.to_owned()),
        ..ever_one_core::AccessScope::default()
    }
}

fn target_schema(extra: &Value) -> Value {
    let mut properties = json!({
        "target": { "type": "string", "description": "The target's id (tgt_…)" }
    });
    if let (Some(into), Some(more)) = (properties.as_object_mut(), extra.as_object()) {
        into.extend(more.clone());
    }
    json!({ "type": "object", "properties": properties, "required": ["target"],
            "additionalProperties": false })
}

fn offer_properties() -> Value {
    json!({
        "workspace": { "type": "string", "description": "The workspace the target is offered to (an offer names a workspace or a plan)" },
        "plan": { "type": "string", "description": "The plan whose workspaces get the target" }
    })
}

action!(
    ListTargets,
    "compute.targets.list",
    "List where things can run: this workspace's own targets and the platform targets offered to it, each with kind, health, capacity and capabilities.",
    "compute:read",
    false,
    json!({ "type": "object", "properties": {
        "scope": { "type": "string", "enum": ["all", "workspace", "platform", "installation"],
                   "description": "`workspace`: this workspace's own; `platform`: offered to it; `installation`: every platform target with its offers (staff)" }
    }, "additionalProperties": false }),
    |deps, cx, input| list(deps, cx, input.get("scope").and_then(Value::as_str)).await,
    scoping = Filtered
);

action!(
    GetTarget,
    "compute.targets.get",
    "Show one target by id (tgt_…): kind, health, capacity, capabilities, labels.",
    "compute:read",
    false,
    target_schema(&json!({})),
    |deps, cx, input| get(deps, cx, required_str(&input, "target")?).await,
    object = |input| Ok(target_scope(required_str(input, "target")?))
);

action!(
    TargetCapabilities,
    "compute.targets.capabilities",
    "Show what one target can do (architectures, protocols, volumes, verbs) and what it has room for.",
    "compute:read",
    false,
    target_schema(&json!({})),
    |deps, cx, input| capabilities(deps, cx, required_str(&input, "target")?).await,
    object = |input| Ok(target_scope(required_str(input, "target")?))
);

action!(
    CreateTarget,
    "compute.targets.create",
    "Create a target of kind `kubernetes`, `gitops` or (tests) `fake` in this workspace. Node targets come with their servers. `scope: platform` is for staff.",
    "compute:manage",
    false,
    json!({ "type": "object", "properties": {
        "kind": { "type": "string", "enum": ["fake", "kubernetes", "gitops"] },
        "name": { "type": "string", "minLength": 1, "maxLength": 63,
                  "description": "Lowercase letters, digits and hyphens; unique in its scope" },
        "labels": { "type": "object", "additionalProperties": { "type": "string", "maxLength": 63 } },
        "config": { "type": "object", "description": "The kind's own settings. Never a secret value." },
        "scope": { "type": "string", "enum": ["workspace", "platform"] }
    }, "required": ["kind", "name"], "additionalProperties": false }),
    |deps, cx, input| create(deps, cx, &input).await
);

action!(
    DeleteTarget,
    "compute.targets.delete",
    "Remove a target. A node target goes with its server instead.",
    "compute:manage",
    true,
    target_schema(&json!({})),
    |deps, cx, input| delete(deps, cx, required_str(&input, "target")?).await,
    object = |input| Ok(target_scope(required_str(input, "target")?))
);

action!(
    OfferTarget,
    "compute.targets.offer",
    "Staff: offer a platform target to one workspace (dedicated capacity when it is the only offer) or to every workspace on a plan.",
    "compute:read",
    false,
    target_schema(&{
        let mut p = offer_properties();
        p["isolation_level"] = json!({ "type": "string",
            "enum": ["trusted", "hardened", "sandboxed", "vm"],
            "description": "The isolation level the target enforces for this offer: `trusted` (default), `hardened`, `sandboxed` or `vm`" });
        p
    }),
    |deps, cx, input| offer(deps, cx, &input).await
);

action!(
    UnofferTarget,
    "compute.targets.unoffer",
    "Staff: withdraw a platform target's offer to a workspace or a plan.",
    "compute:read",
    true,
    target_schema(&offer_properties()),
    |deps, cx, input| unoffer(deps, cx, &input).await
);

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    let mut all: Vec<Arc<dyn Action>> = vec![
        Arc::new(ListTargets(d())),
        Arc::new(GetTarget(d())),
        Arc::new(TargetCapabilities(d())),
        Arc::new(CreateTarget(d())),
        Arc::new(DeleteTarget(d())),
        Arc::new(OfferTarget(d())),
        Arc::new(UnofferTarget(d())),
    ];
    all.extend(crate::placement::actions(deps));
    all.extend(crate::ssh_surface::actions(deps));
    all.extend(crate::inventory::actions(deps));
    all.extend(crate::policy::actions(deps));
    all.extend(crate::enrolment::actions(deps));
    all.extend(crate::rollout::actions(deps));
    all.extend(crate::groups::actions(deps));
    all.extend(crate::rentals::actions(deps));
    all
}

/// The target actions of a started plugin.
pub(crate) fn actions(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The same actions without a running plugin, for the `OpenAPI` document of an unstarted build.
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

// ── REST ─────────────────────────────────────────────────────────────────────────────────────

/// The routes under `/v1/compute`, each one action (the placement-policy routes are served by
/// [`crate::placement`]).
const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "/targets", "compute.targets.list"),
    ("post", "/targets", "compute.targets.create"),
    ("get", "/targets/{target}", "compute.targets.get"),
    ("delete", "/targets/{target}", "compute.targets.delete"),
    (
        "get",
        "/targets/{target}/capabilities",
        "compute.targets.capabilities",
    ),
    ("post", "/targets/{target}/offers", "compute.targets.offer"),
    (
        "delete",
        "/targets/{target}/offers",
        "compute.targets.unoffer",
    ),
    (
        "get",
        "/placement-policies",
        "compute.placement_policies.get",
    ),
    (
        "post",
        "/placement-policies",
        "compute.placement_policies.set",
    ),
    // The SSH bootstrap (spec 025 / H04), served by `crate::ssh_surface`.
    ("get", "/servers/{server}/ssh", "compute.servers.ssh.get"),
    ("put", "/servers/{server}/ssh", "compute.servers.ssh.set"),
    (
        "delete",
        "/servers/{server}/ssh/key",
        "compute.servers.ssh.forget_key",
    ),
    (
        "post",
        "/servers/{server}/bootstrap",
        "compute.servers.bootstrap",
    ),
    (
        "post",
        "/servers/{server}/ssh/rotate",
        "compute.servers.ssh.rotate",
    ),
    ("post", "/servers/{server}/revoke", "compute.servers.revoke"),
    (
        "post",
        "/servers/{server}/uninstall",
        "compute.servers.uninstall",
    ),
    // A server's live inventory (spec 026 / H05), served by `crate::inventory`.
    (
        "get",
        "/servers/{server}/inventory",
        "compute.servers.inventory",
    ),
    // The agent policy (spec 025 / H04), served by `crate::policy`.
    (
        "get",
        "/servers/{server}/policy",
        "compute.servers.policy.get",
    ),
    (
        "put",
        "/servers/{server}/policy",
        "compute.servers.policy.set",
    ),
    ("get", "/policy", "compute.policy.get"),
    ("put", "/policy", "compute.policy.set"),
    ("get", "/policy-rules", "compute.policy_rules.list"),
    ("put", "/policy-rules/{name}", "compute.policy_rules.set"),
    (
        "delete",
        "/policy-rules/{name}",
        "compute.policy_rules.delete",
    ),
    // Enrolment tokens (spec 025 / H04), served by `crate::enrolment`.
    ("post", "/node-tokens", "compute.node_tokens.create"),
    ("get", "/node-tokens", "compute.node_tokens.list"),
    ("delete", "/node-tokens/{id}", "compute.node_tokens.revoke"),
    // Agent releases and rollouts (spec 025 / H04), served by `crate::rollout`.
    ("post", "/agent-releases", "compute.agent.releases.publish"),
    ("get", "/agent-rollouts", "compute.agent.rollouts.list"),
    (
        "put",
        "/servers/{server}/agent",
        "compute.servers.agent.set",
    ),
    // Labels, roles and server groups (spec 025 / H04), served by `crate::groups`.
    (
        "put",
        "/servers/{server}/labels",
        "compute.servers.labels.set",
    ),
    (
        "put",
        "/servers/{server}/roles",
        "compute.servers.roles.set",
    ),
    ("get", "/server-groups", "compute.server_groups.list"),
    ("put", "/server-groups/{name}", "compute.server_groups.set"),
    (
        "delete",
        "/server-groups/{name}",
        "compute.server_groups.delete",
    ),
];

/// The target routes' state: the plugin's dependencies and the actions by name.
#[derive(Clone)]
pub(crate) struct Http {
    deps: Deps,
    actions: Arc<BTreeMap<&'static str, Arc<dyn Action>>>,
}

impl Http {
    pub(crate) fn new(deps: &Deps) -> Self {
        Self {
            deps: deps.clone(),
            actions: Arc::new(actions(deps).into_iter().map(|a| (a.name(), a)).collect()),
        }
    }

    /// Runs `name` for the principal in its active workspace: the action's permission, then its
    /// input schema, then the action.
    pub(crate) async fn run(
        &self,
        principal: &Principal,
        name: &str,
        input: Value,
    ) -> ApiResult<Value> {
        let action = self
            .actions
            .get(name)
            .ok_or_else(|| ApiError::from(OneError::not_found(format!("action `{name}`"))))?;
        let access = Access::for_action(
            &self.deps.pool,
            &self.deps.tenancy,
            principal,
            action.as_ref(),
            &input,
        )
        .await?;
        ever_one_plugin_api::schema::validate(&action.input_schema(), &input)
            .map_err(|why| ApiError::invalid(format!("invalid-input: {why}")))?;
        ever_one_plugin_api::actions::on_object(
            access.scope.clone(),
            action.run(
                &ActionContext {
                    principal: access.principal,
                    workspace: access.workspace,
                },
                input,
            ),
        )
        .await
        .map_err(ApiError::from)
    }
}

/// A body with the path's target in it.
fn with_target(body: Value, target: String) -> Value {
    let mut input = match body {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    input.insert("target".into(), Value::String(target));
    Value::Object(input)
}

async fn list_route(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let input: Map<String, Value> = query
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    h.run(&p, "compute.targets.list", Value::Object(input))
        .await
        .map(Json)
}

async fn create_route(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "compute.targets.create", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn get_route(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(target): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.targets.get", json!({ "target": target }))
        .await
        .map(Json)
}

async fn delete_route(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(target): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.targets.delete", json!({ "target": target }))
        .await
        .map(Json)
}

async fn capabilities_route(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(target): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(
        &p,
        "compute.targets.capabilities",
        json!({ "target": target }),
    )
    .await
    .map(Json)
}

async fn offer_route(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(target): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.targets.offer", with_target(body, target))
        .await
        .map(Json)
}

async fn unoffer_route(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(target): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let input: Map<String, Value> = query
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    h.run(
        &p,
        "compute.targets.unoffer",
        with_target(Value::Object(input), target),
    )
    .await
    .map(Json)
}

/// The target routes, to merge into the plugin's router.
pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route(
            "/targets",
            axum::routing::get(list_route).post(create_route),
        )
        .route(
            "/targets/{target}",
            axum::routing::get(get_route).delete(delete_route),
        )
        .route(
            "/targets/{target}/capabilities",
            axum::routing::get(capabilities_route),
        )
        .route(
            "/targets/{target}/offers",
            axum::routing::post(offer_route).delete(unoffer_route),
        )
        .with_state(h)
}

/// The `OpenAPI` fragment of the target routes: one operation per route, its request body (or
/// query) the action's input schema.
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
    for (method, path, name) in ROUTES.iter().copied().chain(crate::rentals::routes()) {
        let Some(action) = actions.iter().find(|a| a.name() == name) else {
            continue;
        };
        let mut params = Vec::new();
        for name in ["target", "server", "id"] {
            if path.contains(&format!("{{{name}}}")) {
                params.push(json!({ "name": name, "in": "path", "required": true,
                                     "schema": { "type": "string" } }));
            }
        }
        let mut schema = action.input_schema();
        if path.contains("{id}") {
            if let Some(fields) = schema["properties"].as_object_mut() {
                fields.remove("id");
            }
            if let Some(fields) = schema["required"].as_array_mut() {
                fields.retain(|key| key != "id");
            }
        }
        let body = matches!(method, "post" | "put");
        if !body && let Some(props) = schema.get("properties").and_then(Value::as_object) {
            for (name, prop) in props
                .iter()
                .filter(|(name, _)| *name != "target" && *name != "server")
            {
                params.push(json!({ "name": name, "in": "query", "required": false,
                                     "schema": prop }));
            }
        }
        let mut description = format!("Action `{name}` requires `{}`.", action.permission());
        if crate::rentals::routes().any(|(_, _, action)| action == name) {
            description.push_str(
                " Simulation only. Check `enabled` in GET /v1/compute/rentals/catalog before using other simulator operations.",
            );
            if matches!(
                name,
                "compute.rentals.create"
                    | "compute.rentals.start"
                    | "compute.runners.create"
                    | "compute.snapshots.create"
                    | "compute.snapshots.restore"
                    | "compute.rentals.request_approval"
                    | "compute.rentals.decide_approval"
            ) {
                description.push_str(
                    " When the catalog includes agentLimits, both compute:manage and compute:spend are required. Keys must explicitly name both scopes. Decisions require a manager session.",
                );
            }
        }
        let mut operation = json!({
            "operationId": name,
            "tags": ["compute"],
            "summary": action.description(),
            "description": description,
            "parameters": params,
            "responses": {
                "200": { "description": "Done." },
                "400": { "description": "Invalid input (problem+json)." },
                "403": { "description": "Missing permission." },
                "404": { "description": "Not found, or not visible to your workspace." },
                "409": { "description": "Conflicts with the current state (problem+json)." }
            }
        });
        if body {
            operation["requestBody"] = json!({
                "required": true,
                "content": { "application/json": { "schema": schema } }
            });
        }
        let entry = paths
            .entry(format!("/v1/compute{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[method] = operation;
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "compute", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        arch_of, check_config, check_labels, described, node_capabilities, node_capacity, openapi,
        public_addresses, valid_name,
    };

    #[test]
    fn a_nodes_public_addresses_are_read_by_family_and_checked() {
        let found = public_addresses(&json!({
            "public_v4": ["203.0.113.7", " 198.51.100.2 ", "2001:db8::1", "not-an-address", "0.0.0.0"],
            "public_v6": ["2001:db8::1", "203.0.113.9", "::1"],
            "private_v4": ["10.0.0.4"],
        }));
        assert_eq!(found.v4, ["203.0.113.7", "198.51.100.2"]);
        assert_eq!(found.v6, ["2001:db8::1"]);
        // An IPv6-only node.
        let only = public_addresses(&json!({ "public_v6": ["2001:db8::2"] }));
        assert!(only.v4.is_empty());
        assert_eq!(only.v6, ["2001:db8::2"]);
        assert!(public_addresses(&json!({})).is_empty());
    }

    #[test]
    fn node_facts_become_capabilities_and_capacity() {
        let info = json!({ "arch": "aarch64", "cpus": 4, "memory_mib": 7900, "os": "linux" });
        let caps = node_capabilities(Some(&info), Some("fra1"), None);
        assert_eq!(caps.arch, ["arm64"]);
        assert_eq!(caps.regions, ["fra1"]);
        // No adapter serves nodes yet: no verb is claimed.
        assert!(!caps.exec && !caps.logs && !caps.metrics && !caps.protocols.tcp);
        assert_eq!(
            node_capacity(Some(&info), None),
            json!({ "cpus": 4, "memory_mib": 7900 })
        );
        for (reported, read) in [
            ("amd64", "x86_64"),
            ("x86_64", "x86_64"),
            ("ARM64", "arm64"),
        ] {
            assert_eq!(arch_of(&json!({ "arch": reported })).unwrap(), read);
        }
        // A server that never reported: nothing is claimed, nothing invented.
        assert!(node_capabilities(None, None, None).arch.is_empty());
        assert_eq!(node_capacity(None, None), json!({}));
    }

    #[test]
    fn a_node_that_builds_has_the_build_capability() {
        // Spec 032 / H11: the agent's `extra.build`, for the node's architecture.
        let facts = json!({ "arch": "aarch64", "extra": { "build": {
            "engine": "buildkit", "slots": 2, "rootless": false, "cache_gib": 20 } } });
        let build = node_capabilities(None, None, Some(&facts)).build.unwrap();
        assert_eq!(build.engine, "buildkit");
        assert_eq!(
            (build.arch, build.slots, build.cache_gib),
            (vec!["arm64".to_owned()], 2, 20)
        );
        // An unknown key is not a capability.
        let odd = json!({ "extra": { "build": { "engine": "buildkit", "gpu": true } } });
        assert!(node_capabilities(None, None, Some(&odd)).build.is_none());
    }

    #[test]
    fn the_links_facts_fill_in_what_the_heartbeat_lacks() {
        // Spec 025 A-H04-12: the facts an agent sends in `hello` reach the node target.
        let facts = json!({
            "arch": "x86_64", "cpus": 8, "memory_mib": 16_000, "gpu": true,
            "region_hint": "nbg1",
            "disks": [
                { "mount": "/", "size_mib": 40_000, "free_mib": 30_000 },
                { "mount": "/data", "size_mib": 200_000, "free_mib": 150_000 },
            ],
        });
        let caps = node_capabilities(None, None, Some(&facts));
        assert_eq!(caps.arch, ["x86_64"]);
        assert_eq!(caps.regions, ["nbg1"]);
        assert!(caps.gpu);
        // No build engine reported: no build capability.
        assert!(caps.build.is_none());
        assert_eq!(
            node_capacity(None, Some(&facts)),
            json!({ "cpus": 8, "memory_mib": 16_000, "disk_mib": 200_000, "disk_free_mib": 150_000 })
        );
        // The server's own region and the heartbeat win where both speak.
        let info = json!({ "arch": "aarch64", "cpus": 2 });
        let caps = node_capabilities(Some(&info), Some("fra1"), Some(&facts));
        assert_eq!(
            (caps.arch, caps.regions),
            (vec!["arm64".to_owned()], vec!["fra1".to_owned()])
        );
        assert_eq!(node_capacity(Some(&info), Some(&facts))["cpus"], 2);
        // Known-good control: a node without a GPU fact claims none.
        assert!(!node_capabilities(None, None, Some(&json!({ "gpu": false }))).gpu);
        assert!(!node_capabilities(None, None, Some(&json!({}))).gpu);
    }

    /// Spec 034 / H13: a node claims the volume drivers, encryption and IO limits its
    /// agent reports (`extra.volumes`), and none it does not.
    #[test]
    fn a_node_claims_the_volumes_its_agent_reports() {
        let facts = json!({ "extra": { "volumes": {
            "drivers": ["dir", "image"], "encryption": true, "io_limits": true,
        } } });
        let caps = node_capabilities(None, None, Some(&facts));
        assert_eq!(caps.volume_drivers, ["dir", "image"]);
        assert!(caps.volume_encryption && caps.volume_io_limits);
        let plain = json!({ "extra": { "volumes": { "drivers": ["dir"] } } });
        let caps = node_capabilities(None, None, Some(&plain));
        assert_eq!(caps.volume_drivers, ["dir"]);
        assert!(!caps.volume_encryption && !caps.volume_io_limits);
        // Known-good control: an agent from before reports nothing, and claims nothing.
        let caps = node_capabilities(None, None, Some(&json!({})));
        assert!(caps.volume_drivers.is_empty() && !caps.volume_encryption);
    }

    /// Spec 040 decision 16: a node claims runs inside a replica when its agent reports them
    /// (`extra.jobs.exec`); an agent from before reports nothing, and claims nothing (control).
    #[test]
    fn a_node_claims_runs_inside_a_replica_when_its_agent_says_so() {
        let facts = json!({ "extra": { "jobs": { "exec": true, "host": true } } });
        let caps = node_capabilities(None, None, Some(&facts));
        assert!(caps.jobs_exec_mode && caps.jobs_host_tasks);
        assert!(!node_capabilities(None, None, Some(&json!({}))).jobs_host_tasks);
        assert!(!node_capabilities(None, None, Some(&json!({}))).jobs_exec_mode);
        let off = json!({ "extra": { "jobs": { "exec": false } } });
        assert!(!node_capabilities(None, None, Some(&off)).jobs_exec_mode);
    }

    /// Spec 027 / H06: a node claims the edge modules its agent reports
    /// (`extra.edge.modules`), and none it does not.
    #[test]
    fn a_node_claims_the_edge_modules_its_agent_reports() {
        let facts = json!({ "extra": { "edge": { "modules": ["layer4", "rate_limit"] } } });
        let caps = node_capabilities(None, None, Some(&facts));
        assert_eq!(caps.edge_modules, ["layer4", "rate_limit"]);
        // Known-good control: an agent from before reports nothing, and claims nothing.
        let caps = node_capabilities(None, None, Some(&json!({ "extra": {} })));
        assert!(caps.edge_modules.is_empty());
    }

    #[test]
    fn names_labels_and_config_are_checked() {
        assert!(valid_name("eu-cluster-1"));
        for bad in ["", "-x", "Upper", "under_score", &"x".repeat(64)] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(check_labels(Some(&json!({ "team": "payments" }))).is_ok());
        assert!(check_labels(Some(&json!({ "ever.kind": "x" }))).is_err());
        assert!(check_labels(Some(&json!({ "n": 1 }))).is_err());
        assert!(check_labels(Some(&json!(["a"]))).is_err());

        // The control: plain settings pass.
        assert!(check_config(Some(&json!({ "profile": "slow", "namespace": "apps" }))).is_ok());
        // A key that names a credential is refused, at any depth; the message never quotes a
        // value.
        let refused = check_config(Some(&json!({ "auth": { "bearer_token": "hunter2" } })))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("bearer_token") && !refused.contains("hunter2"));
        assert!(check_config(Some(&json!({ "kubeconfig": "…" }))).is_err());
        // The fake's stated capabilities are the closed set, strictly.
        assert!(check_config(Some(&json!({ "capabilities": { "exec": true } }))).is_ok());
        assert!(check_config(Some(&json!({ "capabilities": { "teleport": true } }))).is_err());
    }

    #[test]
    fn every_route_is_an_action_and_is_documented() {
        let actions = described();
        let doc = serde_json::to_value(openapi(&actions).unwrap()).unwrap();
        let paths = doc["paths"].as_object().unwrap();
        // A collection can serve both GET and POST. Count each documented path once.
        let expected = super::ROUTES
            .iter()
            .copied()
            .chain(crate::rentals::routes())
            .map(|(_, path, _)| path)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(paths.len(), expected.len());
        for (method, path, name) in super::ROUTES
            .iter()
            .copied()
            .chain(crate::rentals::routes())
        {
            assert!(actions.iter().any(|a| a.name() == name), "{name}");
            assert_eq!(
                paths[&format!("/v1/compute{path}")][method]["operationId"],
                name
            );
        }
        // Every action has a route.
        assert_eq!(
            actions.len(),
            super::ROUTES.len() + crate::rentals::routes().count()
        );
    }
}
