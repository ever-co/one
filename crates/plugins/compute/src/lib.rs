//! `compute` — where a team's and a project's work runs (rules R45, R102).
//!
//! - **Runner** (consoles, re-bakes, tasks): the project's override → the team default → the
//!   installation's. Stored here and handed to `console` through the `RunnerSelection` slot.
//! - **Sandbox** (the framework's server sandbox): the project's override is written
//!   **Git-first** to its data repo's `ever.yml` (`sandbox:`), the file the framework reads (not
//!   the registry entry, where nothing reads it); the team default lives here.
//! - Each choice reports `provisioned`, `selected-but-unprovisioned` or `local-default`; an
//!   unprovisioned choice is never silently replaced by another.
//! - Team defaults need `compute:manage` (admins); project overrides `compute:write`. Overrides
//!   can be cleared (`null`).
//! - **Servers** ([`servers`]): BYO, managed and connected-cloud servers run the runner agent and
//!   are selected as the runner `byo:<server id>`; their time is metered (FR-010, R120, R123):
//!   BYO servers → `compute.byo_minutes`; connected-cloud nodes → `compute.byo_node_minutes` with
//!   their cluster; presence → `compute.cluster_managed`; managed → `compute.node_minutes`
//!   (spec 013).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod bootstrap;
mod enrolment;
mod findings;
mod groups;
mod identity;
mod inventory;
mod labels;
mod link;
mod placement;
mod policy;
mod preflight;
mod relay;
mod rentals;
mod rollout;
mod rotate;
mod server_create;
mod servers;
mod ssh;
mod ssh_keys;
mod ssh_surface;
mod targets;

/// An SSH server in the test process standing in for a host (spec 025 / H04): it records the
/// commands it runs and keeps `authorized_keys` as sshd does. For other crates' tests only.
#[cfg(feature = "standin")]
pub mod ssh_standin {
    pub use crate::ssh::testd::{Answer, Host, Ran};

    /// `sh -s`: a script on standard input.
    pub const SH: &str = crate::ssh::scripts::SH;
    /// Stores the agent's settings from standard input.
    pub const WRITE_AGENT_ENV: &str = crate::ssh::scripts::WRITE_AGENT_ENV;
    /// Removes a key line (standard input) from `authorized_keys`.
    pub const REMOVE_KEY: &str = crate::ssh::scripts::REMOVE_KEY;
    /// The validation script (sent as [`SH`]'s input).
    pub const VALIDATE: &str = crate::ssh::validate::VALIDATE;
    /// The engine install script.
    pub const INSTALL_ENGINE: &str = crate::ssh::scripts::INSTALL_ENGINE;
    /// The agent install script (container packaging).
    pub const INSTALL_AGENT: &str = crate::ssh::scripts::INSTALL_AGENT;
    /// The agent install script (a host service from the static binary).
    pub const INSTALL_AGENT_BINARY: &str = crate::ssh::scripts::INSTALL_AGENT_BINARY;
    /// Adds a key line (standard input) to `authorized_keys`.
    pub const ADD_KEY: &str = crate::ssh::scripts::ADD_KEY;
    /// The baseline scripts (decision 7), in the order the bootstrap runs them.
    pub const BASELINE: [&str; 3] = [
        crate::ssh::scripts::BASELINE_UPDATES,
        crate::ssh::scripts::BASELINE_METADATA,
        crate::ssh::scripts::BASELINE_TIME,
    ];
    /// The firewall baseline (the SSH port on standard input).
    pub const BASELINE_FIREWALL: &str = crate::ssh::scripts::BASELINE_FIREWALL;
}

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, TopicAccess, TopicRule,
};
use ever_one_plugin_api::{
    Capability, CoreAccess, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, ProgramDefinition, Registrar, Registration,
};
use ever_one_project_registry_api::{ConfigFile, ConfigWrite, ProjectDirectory, ProjectRef};
use ever_one_runner_api::{RunnerChoice, RunnerSelection, Runners};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("compute"),
    name: "Compute",
    version: "0.1.0",
    description: "Where work runs: the runner and the server sandbox, per team and per project.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::SecretsRead,
        Capability::HttpOutbound,
        // The SSH bootstrap of a server (spec 025 / H04) is a durable program.
        Capability::ProgramsRun,
    ],
    permissions: &[
        "compute:read",
        "compute:write",
        "compute:manage",
        "compute:spend",
    ],
    outbound_hosts: &[],
    env: &["AGENTOS_TOKEN", "VERCEL_TOKEN", "VERCEL_SANDBOX_TOKEN"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_150_000,
        name: "selections",
        sql: include_str!("../migrations/20261021150000_selections.sql"),
    },
    Migration {
        version: 20_261_023_100_000,
        name: "servers",
        sql: include_str!("../migrations/20261023100000_servers.sql"),
    },
    Migration {
        version: 20_261_023_400_000,
        name: "agent",
        sql: include_str!("../migrations/20261023400000_agent.sql"),
    },
    Migration {
        version: 20_261_023_600_000,
        name: "lapse",
        sql: include_str!("../migrations/20261023600000_lapse.sql"),
    },
    Migration {
        version: 20_261_028_100_100,
        name: "cloud_presence",
        sql: include_str!("../migrations/20261028100100_cloud_presence.sql"),
    },
    Migration {
        version: 20_261_112_170_000,
        name: "targets",
        sql: include_str!("../migrations/20261112170000_targets.sql"),
    },
    Migration {
        version: 20_261_112_200_000,
        name: "placement_policies",
        sql: include_str!("../migrations/20261112200000_placement_policies.sql"),
    },
    Migration {
        version: 20_261_113_010_000,
        name: "link",
        sql: include_str!("../migrations/20261113010000_link.sql"),
    },
    Migration {
        version: 20_261_113_120_000,
        name: "ssh",
        sql: include_str!("../migrations/20261113120000_ssh.sql"),
    },
    Migration {
        version: 20_261_113_150_000,
        name: "identity",
        sql: include_str!("../migrations/20261113150000_identity.sql"),
    },
    Migration {
        version: 20_261_114_010_000,
        name: "findings",
        sql: include_str!("../migrations/20261114010000_findings.sql"),
    },
    Migration {
        version: 20_261_114_020_000,
        name: "labels",
        sql: include_str!("../migrations/20261114020000_labels.sql"),
    },
    Migration {
        version: 20_261_114_030_000,
        name: "relay",
        sql: include_str!("../migrations/20261114030000_relay.sql"),
    },
    Migration {
        version: 20_261_114_040_000,
        name: "link_history",
        sql: include_str!("../migrations/20261114040000_link_history.sql"),
    },
    Migration {
        version: 20_261_114_050_000,
        name: "rollouts",
        sql: include_str!("../migrations/20261114050000_rollouts.sql"),
    },
    Migration {
        version: 20_261_115_100_000,
        name: "request_keys",
        sql: include_str!("../migrations/20261115100000_request_keys.sql"),
    },
    Migration {
        version: 20_261_115_200_000,
        name: "agent_policy",
        sql: include_str!("../migrations/20261115200000_agent_policy.sql"),
    },
    Migration {
        version: 20_261_115_300_000,
        name: "enrolment_tokens",
        sql: include_str!("../migrations/20261115300000_enrolment_tokens.sql"),
    },
    Migration {
        version: 20_261_219_054_000,
        name: "ended_boot",
        sql: include_str!("../migrations/20261219054000_ended_boot.sql"),
    },
    Migration {
        version: 20_261_229_010_000,
        name: "rental_simulations",
        sql: include_str!("../migrations/20261229010000_rental_simulations.sql"),
    },
    Migration {
        version: 20_261_229_050_000,
        name: "rental_placements",
        sql: include_str!("../migrations/20261229050000_rental_placements.sql"),
    },
    Migration {
        version: 20_261_229_073_000,
        name: "rental_reservations",
        sql: include_str!("../migrations/20261229073000_rental_reservations.sql"),
    },
];

const TEAM: &str = "_team";

/// Runners the platform knows about, configured here or not.
const KNOWN_RUNNERS: [&str; 6] = ["local", "docker", "k8s", "triggerdev", "rivet", "temporal"];

/// Server sandboxes: `(id, env vars that provision it; empty = runs anywhere)`.
/// Only sandboxes with a provider in the framework are offered (R84): `quickjs-wasm`,
/// `ses`, `isolated-vm` and `e2b` return when Zero ships theirs. A project that chose one keeps
/// the choice, shown as `selected-but-unprovisioned`.
const SANDBOXES: [(&str, &[&str]); 3] = [
    ("node:vm", &[]),
    ("agentos", &["AGENTOS_TOKEN"]),
    ("vercel-sandbox", &["VERCEL_TOKEN", "VERCEL_SANDBOX_TOKEN"]),
];

/// The framework's own default sandbox.
const DEFAULT_SANDBOX: &str = "node:vm";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Opt in to the compute simulator. It has no provider or payment credentials.
    rental_simulation: bool,
    /// Simulate placement and confirmation as separate durable jobs.
    rental_queued_delivery: bool,
    /// Require a signed-in manager to review automated orders in the simulator.
    rental_agent_approval: bool,
    /// Strict simulation review, with one budget for all of a member's keys in the team.
    rental_agent_limits: Option<rentals::AgentLimits>,
    /// The image servers run the agent from.
    agent_image: String,
    /// Servers a team may have at once (all kinds).
    max_servers: i64,
    /// The installation's platform service workspace (spec 024 decision 6a): the node targets of
    /// its servers are platform targets, offered to other workspaces. None by default.
    platform_workspace: Option<String>,
    /// Where the `ever-node` binary for Linux `x86_64` is published, and its SHA-256 (spec 025 /
    /// H04 amendment R: on a person's own server the agent is installed as a host service from
    /// this binary). Without both, the SSH bootstrap installs the container packaging.
    agent_binary_url: Option<String>,
    agent_binary_sha256: Option<String>,
    /// The release key (raw Ed25519, base64) nodes pin at enrolment: agent updates must be
    /// signed by it (spec 025 / H04 decision 15). Without it, nodes take no update.
    agent_release_public_key: Option<String>,
    /// How long a rollout wave may take to come back with the new version (default 300 s).
    rollout_wave_timeout_s: Option<u64>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            rental_simulation: false,
            rental_queued_delivery: false,
            rental_agent_approval: false,
            rental_agent_limits: None,
            agent_image: "ghcr.io/ever-co/ever-one-runner:latest".into(),
            max_servers: 10,
            platform_workspace: None,
            agent_binary_url: None,
            agent_binary_sha256: None,
            agent_release_public_key: None,
            rollout_wave_timeout_s: None,
        }
    }
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    projects: ProjectDirectory,
    runners: Runners,
    sealer: Arc<ever_one_crypto::Sealer>,
    clouds: ever_one_cloud_api::Clouds,
    /// The providers of connected accounts (spec 081): with [`Deps::clouds`], the providers a
    /// server's `provider` may name.
    accounts: ever_one_account_api::AccountProviders,
    gates: ever_one_billing_api::BillingGates,
    /// Who is elevated staff (platform targets and their offers).
    staff: ever_one_staff_api::Staff,
    /// The workload adapters by target kind (they compute a target's capabilities).
    adapters: ever_one_deploy_api::workload_target::WorkloadTargets,
    /// What is still placed on a target, asked before one is removed.
    usage: ever_one_deploy_api::workload_target::TargetUsage,
    public_url: String,
    settings: Arc<Settings>,
    /// Servers with a long-poll open on this instance (one at a time per server).
    polls: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// The node links this process holds (spec 025 / H04).
    links: Arc<link::Hub>,
    /// The SSH client the bootstrap uses (spec 025 / H04 decision 4).
    ssh: Arc<dyn ssh::Client>,
    /// Starts durable programs (the bootstrap), when the engine is composed.
    programs: Option<ever_one_programs::Starter>,
    /// The installation's node CA and command key, once loaded (spec 025 / H04 decision 8).
    node_ca: Arc<OnceLock<Arc<identity::NodeCa>>>,
}

/// The plugin.
#[derive(Default)]
pub struct ComputePlugin {
    deps: OnceLock<Deps>,
}

impl ComputePlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

#[derive(Debug, Clone, Default)]
struct Row_ {
    runner: Option<String>,
    sandbox: Option<String>,
}

async fn rows(pool: &PgPool, workspace: WorkspaceId) -> Result<BTreeMap<String, Row_>, OneError> {
    let rows = sqlx::query(
        "SELECT scope, runner, sandbox FROM p_compute.selections WHERE workspace_id = $1",
    )
    .bind(workspace.to_string())
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let mut out = BTreeMap::new();
    for r in rows {
        out.insert(
            r.try_get::<String, _>("scope").map_err(pg)?,
            Row_ {
                runner: r.try_get("runner").map_err(pg)?,
                sandbox: r.try_get("sandbox").map_err(pg)?,
            },
        );
    }
    Ok(out)
}

/// One axis (runner or sandbox) as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct Choice {
    /// What this scope chose, if anything.
    pub selected: Option<String>,
    /// What is in effect.
    pub effective: String,
    /// `project`, `team` or `default`.
    pub source: String,
    /// `provisioned`, `selected-but-unprovisioned`, `local-default`.
    pub status: String,
}

fn runner_status(runners: &Runners, servers: &[String], id: &str, source: &str) -> String {
    // A server is a runner only while it exists (the resolver names any `byo:` id).
    let known = if id.starts_with(servers::PREFIX) {
        servers.iter().any(|s| s == id)
    } else {
        runners.get(id).is_some()
    };
    if !known {
        "selected-but-unprovisioned".into()
    } else if source == "default" {
        "local-default".into()
    } else {
        "provisioned".into()
    }
}

fn sandbox_provisioned(id: &str) -> bool {
    SANDBOXES.iter().any(|(s, vars)| {
        *s == id
            && (vars.is_empty()
                || vars.iter().any(|v| {
                    ever_one_plugin_api::env::var(&crate::MANIFEST, v).is_ok_and(|x| !x.is_empty())
                }))
    })
}

fn choose(
    project: Option<&Row_>,
    team: Option<&Row_>,
    pick: impl Fn(&Row_) -> Option<String>,
    fallback: &str,
) -> (Option<String>, String, String) {
    let own = project.and_then(&pick);
    if let Some(v) = own.clone() {
        return (own, v, "project".into());
    }
    if let Some(v) = team.and_then(&pick) {
        let selected = if project.is_none() {
            Some(v.clone())
        } else {
            None
        };
        return (selected, v, "team".into());
    }
    (None, fallback.to_owned(), "default".into())
}

fn view(
    deps: &Deps,
    servers: &[String],
    project: Option<&Row_>,
    team: Option<&Row_>,
    scoped: bool,
) -> Value {
    let default_runner = deps
        .runners
        .select(&[None])
        .map_or_else(|| "local".to_owned(), |r| r.id().to_owned());
    let empty = Row_::default();
    let proj = if scoped {
        Some(project.unwrap_or(&empty))
    } else {
        None
    };
    let (sel, eff, src) = choose(proj, team, |r| r.runner.clone(), &default_runner);
    let runner = Choice {
        status: runner_status(&deps.runners, servers, &eff, &src),
        selected: sel,
        effective: eff,
        source: src,
    };
    let (sel, eff, src) = choose(proj, team, |r| r.sandbox.clone(), DEFAULT_SANDBOX);
    let sandbox = Choice {
        status: if !sandbox_provisioned(&eff) {
            "selected-but-unprovisioned".into()
        } else if src == "default" {
            "local-default".into()
        } else {
            "provisioned".into()
        },
        selected: sel,
        effective: eff,
        source: src,
    };
    json!({
        "runner": runner,
        "sandbox": sandbox,
        "runners": KNOWN_RUNNERS.iter().map(|id| json!({ "id": id, "provisioned": deps.runners.get(id).is_some() }))
            .chain(servers.iter().map(|id| json!({ "id": id, "provisioned": true })))
            .collect::<Vec<_>>(),
        "sandboxes": SANDBOXES.iter().map(|(id, _)| json!({ "id": id, "provisioned": sandbox_provisioned(id) })).collect::<Vec<_>>(),
    })
}

#[derive(Debug, Deserialize)]
struct ScopeQuery {
    project: Option<String>,
}

async fn resolve(deps: &Deps, a: &Access, slug: Option<&str>) -> ApiResult<Option<ProjectRef>> {
    match slug.filter(|s| !s.is_empty()) {
        Some(s) => Ok(Some(deps.projects.resolve(a.workspace, s).await?)),
        None => Ok(None),
    }
}

async fn show(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<ScopeQuery>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:read").await?;
    let project = resolve(&deps, &a, q.project.as_deref()).await?;
    let all = rows(&deps.pool, a.workspace).await?;
    let proj = project.as_ref().and_then(|p| all.get(&p.id));
    let servers = servers::runner_ids(&deps, a.workspace).await?;
    Ok(Json(view(
        &deps,
        &servers,
        proj,
        all.get(TEAM),
        project.is_some(),
    )))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::option_option,
    reason = "absent, null and a value are three answers"
)]
struct Update {
    project: Option<String>,
    /// A runner id, `null` to clear, absent to leave.
    #[serde(default, with = "nullable")]
    runner: Option<Option<String>>,
    /// A sandbox id, `null` to clear, absent to leave.
    #[serde(default, with = "nullable")]
    sandbox: Option<Option<String>>,
}

/// `absent` → `None`, `null` → `Some(None)`, a value → `Some(Some(v))`.
mod nullable {
    use serde::{Deserialize, Deserializer};

    #[allow(
        clippy::option_option,
        reason = "absent, null and a value are three answers"
    )]
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Option<String>>, D::Error> {
        Ok(Some(Option::<String>::deserialize(d)?))
    }
}

async fn update(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Update>,
) -> ApiResult<Json<Value>> {
    let permission = if body.project.is_some() {
        "compute:write"
    } else {
        "compute:manage"
    };
    let a = Access::require(&deps.pool, &deps.tenancy, &p, permission).await?;
    let project = resolve(&deps, &a, body.project.as_deref()).await?;
    if let Some(Some(r)) = &body.runner
        && !KNOWN_RUNNERS.contains(&r.as_str())
        && !servers::belongs(&deps, &a.workspace.to_string(), r).await?
    {
        return Err(ApiError::invalid(format!("unknown runner `{r}`")));
    }
    // The local runner runs jobs as the server's own user: only where the operator offers it
    // (security walkthrough T1).
    if matches!(&body.runner, Some(Some(r)) if r == "local") && deps.runners.get("local").is_none()
    {
        return Err(ApiError::invalid(
            "the local runner is not offered on this installation",
        ));
    }
    if let Some(Some(s)) = &body.sandbox
        && !SANDBOXES.iter().any(|(id, _)| id == s)
    {
        return Err(ApiError::invalid(format!("unknown sandbox `{s}`")));
    }
    // Git first for a project's sandbox: the framework reads `ever.yml`.
    let mut git: Option<ConfigWrite> = None;
    if let (Some(proj), Some(sandbox)) = (&project, &body.sandbox) {
        git = Some(
            deps.projects
                .patch_config(
                    a.workspace,
                    Some(proj),
                    ConfigFile::ProjectConfig,
                    a.account,
                    &json!({ "sandbox": sandbox }),
                )
                .await?,
        );
    }
    let scope = project.as_ref().map_or(TEAM, |p| p.id.as_str());
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    sqlx::query(
        "INSERT INTO p_compute.selections (workspace_id, scope, runner, sandbox, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5, now())
         ON CONFLICT (workspace_id, scope) DO UPDATE SET
            runner = CASE WHEN $6 THEN EXCLUDED.runner ELSE p_compute.selections.runner END,
            sandbox = CASE WHEN $7 THEN EXCLUDED.sandbox ELSE p_compute.selections.sandbox END,
            updated_by = EXCLUDED.updated_by, updated_at = now()",
    )
    .bind(a.workspace.to_string())
    .bind(scope)
    .bind(body.runner.clone().flatten())
    .bind(body.sandbox.clone().flatten())
    .bind(a.account.to_string())
    .bind(body.runner.is_some())
    .bind(body.sandbox.is_some())
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    let data = json!({ "project": project.as_ref().map(|p| p.slug.clone()),
                       "runner": body.runner, "sandbox": body.sandbox });
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&a.principal, "compute.selected")
            .in_workspace(a.workspace)
            .target(
                project
                    .as_ref()
                    .map_or_else(|| "team".to_owned(), |p| format!("project:{}", p.id)),
            )
            .data(data.clone()),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(format!("compute:{}", a.workspace), "compute.selected", data),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    let all = rows(&deps.pool, a.workspace).await?;
    let proj = project.as_ref().and_then(|p| all.get(&p.id));
    let servers = servers::runner_ids(&deps, a.workspace).await?;
    let mut out = view(&deps, &servers, proj, all.get(TEAM), project.is_some());
    if let (Some(obj), Some(git)) = (out.as_object_mut(), git) {
        obj.insert(
            "git".into(),
            serde_json::to_value(git).unwrap_or(Value::Null),
        );
    }
    Ok(Json(out))
}

/// The team view: every project's effective runner and sandbox, in one query (R74).
async fn projects(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Value>>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "compute:read").await?;
    let all = rows(&deps.pool, a.workspace).await?;
    let team = all.get(TEAM);
    let servers = servers::runner_ids(&deps, a.workspace).await?;
    Ok(Json(
        deps.projects
            .list(a.workspace)
            .await?
            .into_iter()
            .filter(|p| p.status != "archived")
            .map(|p| {
                let v = view(&deps, &servers, all.get(&p.id), team, true);
                json!({ "slug": p.slug, "name": p.name, "runner": v["runner"], "sandbox": v["sandbox"] })
            })
            .collect(),
    ))
}

struct Choose(Deps);

#[async_trait]
impl RunnerChoice for Choose {
    async fn runner_for(
        &self,
        workspace: WorkspaceId,
        project_id: Option<&str>,
    ) -> Result<Option<String>, OneError> {
        let all = rows(&self.0.pool, workspace).await?;
        Ok(project_id
            .and_then(|p| all.get(p))
            .and_then(|r| r.runner.clone())
            .or_else(|| all.get(TEAM).and_then(|r| r.runner.clone())))
    }
}

#[async_trait]
impl Plugin for ComputePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Spec 044 / H23: a role binding on a target grants `compute:*` on it: reading it, its
    /// capabilities, and removing it. Servers, clouds, SSH keys, groups, placement policies and
    /// the compute settings stay with the workspace role.
    fn hosting_verbs(&self) -> bool {
        true
    }

    fn extra_verbs(&self) -> &'static [(&'static str, &'static str)] {
        // The rental actions require the workspace role. A target binding alone
        // cannot delegate the team's budget.
        &[("spend", "admin")]
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[
            ever_one_plugin_api::SealedColumn {
                table: "p_compute.clouds",
                column: "token_sealed",
                key: &["workspace_id", "provider"],
                aad: "compute:cloud:{workspace_id}:{provider}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_compute.server_jobs",
                column: "env_sealed",
                key: &["id"],
                aad: "compute:job:{id}",
                seals_plain: false,
            },
            // A server's SSH private key, in its two slots (spec 025 / H04 decisions 5, 5a).
            ever_one_plugin_api::SealedColumn {
                table: "p_compute.servers",
                column: "ssh_key_sealed",
                key: &["id"],
                aad: "compute:ssh:{id}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_compute.servers",
                column: "ssh_key_next_sealed",
                key: &["id"],
                aad: "compute:ssh:{id}",
                seals_plain: false,
            },
            // The node CA's key and One's command key (spec 025 / H04 decisions 8, 14).
            ever_one_plugin_api::SealedColumn {
                table: "p_compute.node_ca",
                column: "key_sealed",
                key: &["id"],
                aad: "compute:node-ca:{id}:key",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_compute.node_ca",
                column: "sign_sealed",
                key: &["id"],
                aad: "compute:node-ca:{id}:sign",
                seals_plain: false,
            },
        ]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_compute",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let settings: Settings = if cx.config().is_null() {
            Settings::default()
        } else {
            serde_json::from_value(cx.config().clone())
                .map_err(|e| ever_one_plugin_api::PluginError::config(MANIFEST.id, e))?
        };
        if let Some(limits) = settings.rental_agent_limits {
            limits
                .validate()
                .map_err(|why| ever_one_plugin_api::PluginError::config(MANIFEST.id, why))?;
        }
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            runners: r.require::<Runners>(MANIFEST.id)?,
            sealer: r.require::<Arc<ever_one_crypto::Sealer>>(MANIFEST.id)?,
            clouds: r.get::<ever_one_cloud_api::Clouds>().unwrap_or_default(),
            accounts: r
                .get::<ever_one_account_api::AccountProviders>()
                .unwrap_or_default(),
            gates: r
                .get::<ever_one_billing_api::BillingGates>()
                .unwrap_or_default(),
            staff: r.get::<ever_one_staff_api::Staff>().unwrap_or_default(),
            adapters: r
                .get::<ever_one_deploy_api::workload_target::WorkloadTargets>()
                .unwrap_or_default(),
            usage: r
                .get::<ever_one_deploy_api::workload_target::TargetUsage>()
                .unwrap_or_default(),
            public_url: r
                .get::<ever_one_http_api::PublicUrl>()
                .map_or_else(String::new, |u| u.0.trim_end_matches('/').to_owned()),
            settings: Arc::new(settings),
            polls: Arc::default(),
            links: link::Hub::new(
                r.get::<ever_one_node_proto::NodeSinks>()
                    .unwrap_or_default(),
            ),
            ssh: r
                .get::<Arc<dyn ssh::Client>>()
                .unwrap_or_else(|| Arc::new(ssh::russh::Russh)),
            programs: r.get::<ever_one_programs::Starter>(),
            node_ca: Arc::default(),
        };
        // What One answers when a node asks (H04): the handlers other plugins registered.
        deps.links
            .set_asks(r.get::<ever_one_node_proto::NodeAsks>().unwrap_or_default());
        // Every command to a node is signed with the installation's command key (decision 14).
        deps.links
            .set_signer(Arc::new(identity::PgSigner(deps.clone())));
        // Probe readings become debounced findings (decision 17a).
        deps.links
            .add_sink(Arc::new(findings::Findings(deps.clone())));
        deps.links
            .add_sink(Arc::new(link::FactsRefresh(deps.clone())));
        // Commands for links other replicas hold go through the database.
        let relay = Arc::new(relay::Relay::new(deps.pool.clone(), deps.links.replica()));
        deps.links.set_relay(relay.clone());
        relay::start(deps.links.clone(), relay);
        // The command channel (spec 025 decision 13): other plugins reach a node through it.
        if let Some(commands) = r.get::<ever_one_node_proto::NodeCommands>() {
            commands
                .install(Arc::new(link::Dispatcher(deps.links.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        r.require::<RunnerSelection>(MANIFEST.id)?
            .install(Arc::new(Choose(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        deps.runners
            .add_resolver(Arc::new(servers::Resolver(deps.clone())));
        // The target directory (spec 024 decision 7b): adapter plugins register their targets here.
        if let Some(directory) = r.get::<ever_one_deploy_api::workload_target::TargetDirectory>() {
            directory
                .install(Arc::new(targets::Registrar(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Placement validation (spec 024 decision 9): the `resources` plugin asks this slot
        // whether a resource may be placed on a target.
        if let Some(placement) = r.get::<ever_one_resources_api::Placement>() {
            placement
                .install(Arc::new(placement::Validator(deps.clone())))
                .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e))?;
        }
        // Spec 083 / H62: whether the target a deploy runs on is ready for it.
        if let Some(checks) = r.get::<ever_one_preflight_api::PreflightChecks>() {
            checks.register(Arc::new(preflight::TargetReady(deps.clone())));
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        &[CoreAccess::Programs]
    }

    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    ever_one_programs::contribute(bootstrap::ServersBootstrap(d.clone())),
                    ever_one_programs::contribute(rotate::ServersSshRotate(d.clone())),
                    ever_one_programs::contribute(rollout::AgentRollout(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/settings/compute")?,
            registrar.page("/settings/compute/targets")?,
            registrar.page("/projects/:project/compute")?,
        ])
    }

    fn event_consumers(&self) -> Vec<Arc<dyn ever_one_plugin_api::EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![Arc::new(servers::TeamDeleted(d.clone()))
                    as Arc<dyn ever_one_plugin_api::EventConsumer>]
            })
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn ever_one_plugin_api::JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                let mut handlers = vec![
                    Arc::new(servers::Meter(d.clone())) as Arc<dyn ever_one_plugin_api::JobHandler>,
                    Arc::new(targets::Sweep(d.clone())),
                ];
                if d.settings.rental_simulation {
                    handlers.push(Arc::new(rentals::events::Finish(d.pool.clone())));
                    // Finish existing reservations even after switching back to immediate delivery.
                    handlers.push(Arc::new(rentals::placement::Place::new(
                        d.pool.clone(),
                        d.tenancy.clone(),
                        d.settings.rental_queued_delivery,
                        d.settings.rental_agent_approval,
                        d.settings.rental_agent_limits,
                    )));
                    handlers.push(Arc::new(rentals::placement::Confirm(d.pool.clone())));
                }
                handlers
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<ever_one_plugin_api::Schedule> {
        vec![
            ever_one_plugin_api::Schedule {
                kind: servers::METER_JOB,
                every: std::time::Duration::from_secs(300),
                payload: json!({}),
            },
            // Node health follows the heartbeat (every 20 s): a change is written down and
            // announced within half a minute.
            ever_one_plugin_api::Schedule {
                kind: targets::SWEEP_JOB,
                every: std::time::Duration::from_secs(30),
                payload: json!({}),
            },
        ]
    }

    fn actions(&self) -> Vec<Arc<dyn ever_one_plugin_api::Action>> {
        self.deps
            .get()
            .map(|d| {
                let mut all = targets::actions(d);
                // Spec 081: no routes of their own (`POST /v1/compute/servers` and
                // `POST /v1/compute/servers/{id}/token` stay as they are).
                all.extend(server_create::actions(Some(d)));
                all
            })
            .unwrap_or_default()
    }
}

impl HttpSurface for ComputePlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        let router = Router::new()
            .route("/", get(show).put(update))
            .route("/projects", get(projects))
            .route("/servers", get(servers::list).post(servers::create))
            .route(
                "/servers/{id}",
                get(servers::get_one).delete(servers::remove),
            )
            .route("/servers/{id}/link-history", get(servers::link_history))
            .route("/servers/{id}/token", post(servers::rotate))
            .route("/clouds", get(servers::clouds))
            .route(
                "/clouds/{provider}",
                put(servers::connect_cloud).delete(servers::disconnect_cloud),
            );
        let http = targets::Http::new(&deps);
        let targets = targets::router(http.clone())
            .merge(placement::router(http.clone()))
            .merge(ssh_surface::router(http.clone()))
            .merge(inventory::router(http.clone()))
            .merge(policy::router(http.clone()))
            .merge(enrolment::router(http.clone()))
            .merge(groups::router(http.clone()))
            .merge(rentals::router(http.clone()))
            .merge(rollout::router(http));
        link::routes(servers::agent_routes(router))
            .with_state(deps)
            .merge(targets)
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        // The target routes are actions, which describe themselves without a running plugin.
        targets::openapi(&targets::described())
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "compute:",
            access: TopicAccess::Workspace {
                permission: "compute:read",
            },
        }]
    }
    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("compute.selected", &["project", "runner", "sandbox"]),
            (rentals::events::OPENED, rentals::events::FIELDS),
            (rentals::events::CLOSED, rentals::events::FIELDS),
            ("compute.servers_changed", &["id"]),
            (link::NODE_LINKED, &["target", "server"]),
            (
                ever_one_deploy_api::workload_target::TARGETS_CHANGED,
                &["id"],
            ),
            ("compute.placement_policy_changed", &["version"]),
        ]
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_sandbox_credential_is_declared() {
        assert!(
            super::SANDBOXES
                .iter()
                .flat_map(|(_, vars)| vars.iter())
                .all(|v| super::MANIFEST.env.contains(v))
        );
    }

    use super::{Row_, choose};

    #[test]
    fn project_then_team_then_default() {
        let team = Row_ {
            runner: Some("k8s".into()),
            sandbox: None,
        };
        let proj = Row_ {
            runner: Some("docker".into()),
            sandbox: None,
        };
        let empty = Row_::default();
        assert_eq!(
            choose(Some(&proj), Some(&team), |r| r.runner.clone(), "local").1,
            "docker"
        );
        let (sel, eff, src) = choose(Some(&empty), Some(&team), |r| r.runner.clone(), "local");
        assert_eq!((sel, eff.as_str(), src.as_str()), (None, "k8s", "team"));
        let (_, eff, src) = choose(Some(&empty), None, |r| r.sandbox.clone(), "node:vm");
        assert_eq!((eff.as_str(), src.as_str()), ("node:vm", "default"));
    }
}
