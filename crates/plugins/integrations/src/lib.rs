//! `integrations` — a project's framework plugins, managed through the framework's own
//! `@ever-zero/plugin-admin` module (rules R83, R103).
//!
//! Ever One keeps **no catalogue of its own**: every list and every change is `0 plugin
//! list|enable|disable|config … --json`, run as a runner task in the project's checkout, as the
//! person. Writes push `ever.yml` back as them (Git first). The last census is kept as a snapshot
//! for the page and refreshed after each change.
//!
//! - `library` and `docs` plugins have no toggle; a plugin the census marks
//!   `deployerConfigurable: false` is refused.
//! - Options are rejected when they hold secret **values** (tokens, keys, credentials in URLs):
//!   options name secrets, the values live in `secrets`.
//! - Every write reports what the framework says (`restart`, `requiresReboot`).
//! - Adding goes through `0 add` and only for names in the framework's own catalogue
//!   (`@ever-zero/catalog`, vendored in [`catalog`]); removing is `0 remove`, reversing it.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{Event, OneError, PendingEvent, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, TopicAccess, TopicRule,
};
use ever_one_plugin_api::{
    Capability, EventConsumer, Migration, MigrationSet, Plugin, PluginContext, PluginError,
    PluginId, PluginManifest, PluginResult, Registrar, Registration,
};
use ever_one_project_registry_api::{ProjectDirectory, ProjectRef};
use ever_one_runner_api::{TASK_FINISHED, TaskSpec, Tasks};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

mod catalog;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("integrations"),
    name: "Integrations",
    version: "0.1.0",
    description: "A project's framework plugins, through the framework's own plugin admin (0 plugin).",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
    ],
    permissions: &["integrations:read", "integrations:write"],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_190_000,
        name: "snapshots",
        sql: include_str!("../migrations/20261021190000_snapshots.sql"),
    },
    Migration {
        version: 20_261_027_000_000,
        name: "declared",
        sql: include_str!("../migrations/20261027000000_declared.sql"),
    },
];

/// How long a change or a census may run before another one is allowed anyway (a runner that
/// died never reports).
const BUSY_MINUTES: i32 = 15;

/// The task purpose.
const PURPOSE: &str = "plugins";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// On by default; `false` leaves the plugin dormant.
    enabled: bool,
    /// The `0` CLI (whitespace-split prefix, e.g. `0`, or `node /path/to/cli.js`).
    cli: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            cli: "0".into(),
        }
    }
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    projects: ProjectDirectory,
    tasks: Tasks,
    settings: Arc<Settings>,
}

/// The plugin.
#[derive(Default)]
pub struct IntegrationsPlugin {
    deps: OnceLock<Deps>,
}

impl IntegrationsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// R83: an option value that looks like a secret is refused (tokens, keys, PEM, URL credentials).
fn looks_secret(value: &Value) -> bool {
    match value {
        Value::String(s) => {
            let t = s.trim();
            [
                "ghp_",
                "gho_",
                "ghu_",
                "ghs_",
                "github_pat_",
                "sk-",
                "sk_live_",
                "glpat-",
                "xoxb-",
                "xoxp-",
                "AKIA",
            ]
            .iter()
            .any(|p| t.starts_with(p))
                || t.contains("-----BEGIN")
                || url::Url::parse(t).is_ok_and(|u| u.password().is_some())
        }
        Value::Array(items) => items.iter().any(looks_secret),
        Value::Object(map) => map.values().any(looks_secret),
        _ => false,
    }
}

/// A plugin name the CLI accepts as one argument (`@scope/name` or `name`).
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 214
        && !name.starts_with('-')
        && name.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(b, b'@' | b'/' | b'-' | b'_' | b'.')
        })
}

fn argv(deps: &Deps, rest: &[&str]) -> Vec<String> {
    deps.settings
        .cli
        .split_whitespace()
        .map(str::to_owned)
        .chain(rest.iter().map(|s| (*s).to_owned()))
        .collect()
}

#[allow(
    clippy::too_many_arguments,
    reason = "what the task runs and records, passed straight through"
)]
async fn start(
    deps: &Deps,
    project: &ProjectRef,
    actor: Option<ever_one_core::AccountId>,
    scoped: bool,
    action: &str,
    name: Option<&str>,
    args: Vec<String>,
    push: &[&str],
    claim: Claim,
) -> Result<String, OneError> {
    // The snapshot is claimed for this task before it starts, with the task's own id, so a
    // fast task cannot report before the snapshot waits for it, and two changes cannot both
    // pass. A run that never reported stops holding the claim after a while.
    let id = ulid::Ulid::new().to_string().to_lowercase();
    let claimed = sqlx::query(
        "INSERT INTO p_integrations.snapshots (project_id, workspace_id, state, task_id, updated_at)
         VALUES ($1, $2, 'refreshing', $3, now())
         ON CONFLICT (project_id) DO UPDATE SET state = 'refreshing', task_id = EXCLUDED.task_id,
             updated_at = now()
          WHERE $4 OR NOT (p_integrations.snapshots.state = 'refreshing'
                           AND p_integrations.snapshots.updated_at
                               > now() - make_interval(mins => $5))
         RETURNING project_id",
    )
    .bind(&project.id)
    .bind(project.workspace.to_string())
    .bind(&id)
    .bind(claim == Claim::FollowUp)
    .bind(BUSY_MINUTES)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    if claimed.is_none() {
        return Err(OneError::Conflict(
            "busy: a change or a refresh is running; try again when it is done".into(),
        ));
    }
    publish(
        deps,
        project.workspace,
        "integrations.refreshing",
        &project.id,
    )
    .await?;
    let started = deps
        .tasks
        .start(TaskSpec {
            id: Some(id.clone()),
            purpose: PURPOSE.into(),
            workspace: project.workspace,
            project_id: Some(project.id.clone()),
            actor,
            // A member's own change or refresh; the census that follows one runs as the
            // project's creator, who did not start it, so its program gets no identity.
            started_by_actor: claim == Claim::Exclusive,
            scoped,
            command: args.join(" "),
            argv: args,
            push_paths: push.iter().map(|p| (*p).to_owned()).collect(),
            // The census and every change read the plugins in `node_modules`.
            install_deps: true,
            payload: json!({ "project_id": project.id, "action": action, "name": name,
                             "scoped": scoped }),
            ..TaskSpec::default()
        })
        .await;
    match started {
        Ok(handle) => Ok(handle.id),
        Err(e) => {
            // Refused before it ran (a paused team, no runner): nothing will report, so the
            // snapshot must not wait.
            sqlx::query(
                "UPDATE p_integrations.snapshots SET state = 'failed', error = $3, updated_at = now()
                  WHERE project_id = $1 AND task_id = $2",
            )
            .bind(&project.id)
            .bind(&id)
            .bind(e.to_string())
            .execute(&deps.pool)
            .await
            .map_err(pg)?;
            publish(deps, project.workspace, "integrations.updated", &project.id).await?;
            Err(e)
        }
    }
}

/// Whether a task may only start when nothing else runs, or follows the change that ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Claim {
    /// Someone asked for it: refused while a change or a census runs.
    Exclusive,
    /// The census that follows a finished change, under that change's claim.
    FollowUp,
}

async fn publish(
    deps: &Deps,
    workspace: WorkspaceId,
    kind: &str,
    project_id: &str,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("integrations:{workspace}"),
            kind,
            json!({ "project_id": project_id }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

// ── HTTP ────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct ProjectQuery {
    project: String,
}

async fn show(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<ProjectQuery>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "integrations:read").await?;
    let project = deps.projects.resolve(a.workspace, &q.project).await?;
    let row = sqlx::query(
        "SELECT state, plugins, last_result, error, refreshed_at, updated_at,
                state = 'refreshing' AND updated_at > now() - make_interval(mins => $2) AS busy
           FROM p_integrations.snapshots
          WHERE project_id = $1",
    )
    .bind(&project.id)
    .bind(BUSY_MINUTES)
    .fetch_optional(&deps.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    let Some(r) = row else {
        return Ok(Json(json!({ "state": "empty", "plugins": [] })));
    };
    let get = |c: &str| r.try_get::<Option<Value>, _>(c).ok().flatten();
    Ok(Json(json!({
        "state": r.try_get::<String, _>("state").unwrap_or_default(),
        "plugins": get("plugins").unwrap_or_else(|| json!([])),
        "last_result": get("last_result"),
        "error": r.try_get::<Option<String>, _>("error").ok().flatten(),
        "refreshed_at": r.try_get::<Option<time::OffsetDateTime>, _>("refreshed_at").ok().flatten()
            .and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()),
        "updated_at": r.try_get::<time::OffsetDateTime, _>("updated_at").ok()
            .and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()),
        // A change or a census holds the project (stale runs stop holding it).
        "busy": r.try_get::<bool, _>("busy").unwrap_or(false),
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Refresh {
    project: String,
}

async fn refresh(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Refresh>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "integrations:read").await?;
    let project = deps.projects.resolve(a.workspace, &body.project).await?;
    let task = start(
        &deps,
        &project,
        Some(a.account),
        p.team_sso(),
        "list",
        None,
        argv(&deps, &["plugin", "list", "--json"]),
        &[],
        Claim::Exclusive,
    )
    .await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "task": task }))))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    project: String,
    /// `config` only: the options object.
    options: Option<Value>,
}

/// The plugins the project's last census listed (`None` before the first one).
async fn census(deps: &Deps, project: &ProjectRef) -> ApiResult<Option<Value>> {
    Ok(
        sqlx::query("SELECT plugins FROM p_integrations.snapshots WHERE project_id = $1")
            .bind(&project.id)
            .fetch_optional(&deps.pool)
            .await
            .map_err(|e| ApiError::from(pg(e)))?
            .and_then(|r| r.try_get("plugins").ok()),
    )
}

/// The names in a census.
fn names(plugins: Option<&Value>) -> std::collections::HashSet<String> {
    plugins
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

/// What the project has: the census's names, and the `plugins:` entries `0 add` and `0 remove`
/// last reported (a package with no plugin manifest shows only there).
struct Installed {
    listed: bool,
    census: std::collections::HashSet<String>,
    declared: std::collections::HashSet<String>,
}

impl Installed {
    fn has(&self, package: &str) -> bool {
        self.census.contains(package) || self.declared.contains(package)
    }
}

async fn installed(deps: &Deps, project: &ProjectRef) -> ApiResult<Installed> {
    let row =
        sqlx::query("SELECT plugins, declared FROM p_integrations.snapshots WHERE project_id = $1")
            .bind(&project.id)
            .fetch_optional(&deps.pool)
            .await
            .map_err(|e| ApiError::from(pg(e)))?;
    let get = |c: &str| {
        row.as_ref()
            .and_then(|r| r.try_get::<Option<Value>, _>(c).ok().flatten())
    };
    let plugins = get("plugins");
    let declared = get("declared")
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str().map(str::to_owned))
        .collect();
    Ok(Installed {
        listed: plugins.is_some(),
        census: names(plugins.as_ref()),
        declared,
    })
}

/// Removing is for the catalogue's packages only (what `0 add` adds here): never the framework's
/// own, never any other dependency, and never one the framework locks. Returns the package.
async fn check_remove(deps: &Deps, project: &ProjectRef, name: &str) -> ApiResult<String> {
    let Some(catalog::Addition::Plugin(entry)) = catalog::find(name) else {
        return Err(ApiError::invalid(
            "not-removable: only packages from the framework's catalogue are removed here",
        ));
    };
    if !entry.addable {
        return Err(ApiError::invalid(
            "not-removable: this package is part of the framework itself",
        ));
    }
    if !installed(deps, project).await?.has(&entry.package) {
        return Err(ApiError::invalid(format!(
            "not-installed: {} is not installed in this project",
            entry.package
        )));
    }
    let plugins = census(deps, project).await?;
    let locked = plugins.as_ref().and_then(Value::as_array).is_some_and(|a| {
        a.iter().any(|p| {
            p.get("name").and_then(Value::as_str) == Some(entry.package.as_str())
                && p.get("deployerConfigurable").and_then(Value::as_bool) == Some(false)
        })
    });
    if locked {
        return Err(ApiError::forbidden(
            "this plugin cannot be changed from the platform",
        ));
    }
    Ok(entry.package.clone())
}

/// A change needs the project's repository.
fn require_active(project: &ProjectRef) -> ApiResult<()> {
    if project.status == "active" {
        Ok(())
    } else {
        Err(ApiError::invalid(format!(
            "the project is {}; reconnect it first",
            project.status
        )))
    }
}

/// Records a change in the audit log.
async fn audit(
    deps: &Deps,
    a: &Access,
    action: &str,
    project: &ProjectRef,
    name: &str,
    task: &str,
) -> ApiResult<()> {
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&a.principal, &format!("integration.{action}"))
            .in_workspace(a.workspace)
            .target(format!("project:{}", project.id))
            .data(json!({ "plugin": name, "task": task })),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    Ok(())
}

/// Refuses toggling what the census says cannot be toggled.
async fn check_toggle(deps: &Deps, project: &ProjectRef, name: &str) -> ApiResult<()> {
    let plugins = census(deps, project).await?;
    let Some(found) = plugins.as_ref().and_then(Value::as_array).and_then(|a| {
        a.iter()
            .find(|p| p.get("name").and_then(Value::as_str) == Some(name))
    }) else {
        return Ok(());
    };
    if matches!(
        found.get("kind").and_then(Value::as_str),
        Some("library" | "docs")
    ) {
        return Err(ApiError::invalid(
            "not-selectable: library and docs plugins have no toggle",
        ));
    }
    if found.get("deployerConfigurable").and_then(Value::as_bool) == Some(false) {
        return Err(ApiError::forbidden(
            "this plugin cannot be changed from the platform",
        ));
    }
    Ok(())
}

async fn change(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((name, action)): Path<(String, String)>,
    Json(body): Json<Change>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "integrations:write").await?;
    if !valid_name(&name) {
        return Err(ApiError::invalid("unknown-plugin: not a plugin name"));
    }
    let project = deps.projects.resolve(a.workspace, &body.project).await?;
    require_active(&project)?;
    let name = if action == "remove" {
        check_remove(&deps, &project, &name).await?
    } else {
        check_toggle(&deps, &project, &name).await?;
        name
    };
    let options_json;
    let mut push = ["ever.yml"].as_slice();
    let args = match action.as_str() {
        "enable" | "disable" => argv(&deps, &["plugin", &action, &name, "--json"]),
        // `0 remove` reverses `0 add`: the `plugins:` entry and the package (disable keeps both).
        "remove" => {
            push = catalog::PACKAGE_PATHS;
            argv(&deps, &["remove", &name])
        }
        "config" => {
            let options = body
                .options
                .filter(Value::is_object)
                .ok_or_else(|| ApiError::invalid("invalid-options: options is an object"))?;
            if looks_secret(&options) {
                return Err(ApiError::invalid(
                    "secret-value-rejected: options name secrets; set the values in Secrets",
                ));
            }
            options_json =
                serde_json::to_string(&options).map_err(|e| ApiError::invalid(e.to_string()))?;
            argv(
                &deps,
                &[
                    "plugin",
                    "config",
                    &name,
                    "--options",
                    &options_json,
                    "--json",
                ],
            )
        }
        _ => return Err(ApiError::not_found("no such action")),
    };
    let task = start(
        &deps,
        &project,
        Some(a.account),
        p.team_sso(),
        &action,
        Some(&name),
        args,
        push,
        Claim::Exclusive,
    )
    .await?;
    audit(&deps, &a, &action, &project, &name, &task).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "task": task }))))
}

/// `GET /v1/integrations/catalog?project=`: the framework's catalogue (R83), each package marked
/// when the project's last census lists it.
async fn browse(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<ProjectQuery>,
) -> ApiResult<Json<Value>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "integrations:read").await?;
    let project = deps.projects.resolve(a.workspace, &q.project).await?;
    let Some(catalog) = catalog::get() else {
        return Err(ApiError::not_configured(
            "the framework catalogue is unavailable",
        ));
    };
    let has = installed(&deps, &project).await?;
    let listed = has.listed;
    let entries: Vec<Value> = catalog
        .plugins
        .iter()
        .map(|e| {
            let mut v = json!(e);
            v["installed"] = json!(has.has(&e.package));
            // In ever.yml but not in the census (no plugin manifest): Remove is offered here.
            v["declared_only"] =
                json!(has.declared.contains(&e.package) && !has.census.contains(&e.package));
            v
        })
        .collect();
    Ok(Json(json!({
        "catalog": catalog.package,
        "version": catalog.version,
        "commit": catalog.commit,
        // Without a census nothing is known to be installed yet.
        "listed": listed,
        "plugins": entries,
        "skills": catalog.skills,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    project: String,
    /// A package, one of its aliases, or a skill, as the catalogue names them.
    name: String,
}

/// `POST /v1/integrations/add`: `0 add <name>` for a name in the framework's catalogue (R83).
async fn add(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Add>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "integrations:write").await?;
    let Some(addition) = catalog::find(&body.name) else {
        return Err(ApiError::invalid(
            "unknown-plugin: not in the framework's catalogue",
        ));
    };
    if let catalog::Addition::Plugin(entry) = addition
        && !entry.addable
    {
        return Err(ApiError::invalid(
            "not-addable: this package is part of the framework itself",
        ));
    }
    let project = deps.projects.resolve(a.workspace, &body.project).await?;
    require_active(&project)?;
    if let catalog::Addition::Plugin(entry) = addition
        && installed(&deps, &project).await?.has(&entry.package)
    {
        return Err(ApiError::conflict(format!(
            "already-installed: {} is installed; enable or configure it",
            entry.package
        )));
    }
    let name = addition.name();
    let task = start(
        &deps,
        &project,
        Some(a.account),
        p.team_sso(),
        "add",
        Some(name),
        argv(&deps, &["add", name]),
        addition.paths(),
        Claim::Exclusive,
    )
    .await?;
    audit(&deps, &a, "add", &project, name, &task).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "task": task }))))
}

// ── results ─────────────────────────────────────────────────────────────────

/// The framework prints one `{ok, exitCode, output}` line per verb; a bare answer is taken as
/// the output itself. Returns what it said about success, and its output.
fn unwrap_envelope(result: &Value) -> (Option<bool>, Value) {
    match (result.get("ok"), result.get("output")) {
        (Some(ok), Some(output)) => (ok.as_bool(), output.clone()),
        _ => (None, result.clone()),
    }
}

/// What a finished write means.
#[derive(Debug, PartialEq)]
struct Outcome {
    ok: bool,
    /// The framework's own answer.
    output: Value,
    /// Done, with something the person should know.
    warning: Option<String>,
    /// The `plugins:` list after an add or a remove.
    declared: Option<Value>,
}

/// Reads a finished write from the task and from the framework's answer: a package manager that
/// is missing or fails means the plugin is not installed (or still is), whatever the exit code.
fn outcome(action: &str, task_ok: bool, result: &Value) -> Outcome {
    let (said_ok, mut output) = unwrap_envelope(result);
    // Whether the change reached the repository: the task ran it and pushed it.
    let landed = task_ok && said_ok != Some(false);
    let mut ok = landed;
    let mut warning = None;
    let status = |pointer: &str| {
        output
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    match action {
        "add" if output.get("kind").and_then(Value::as_str) == Some("skill") => {
            if status("/status").as_deref() == Some("exists") {
                warning = Some("The skill was already there; nothing changed.".into());
            } else if output.get("bodyPending").and_then(Value::as_bool) == Some(true) {
                warning = Some(
                    "The catalogue has only the skill's summary for now; its full text follows."
                        .into(),
                );
            }
        }
        "add" => match status("/install/status").as_deref() {
            Some("unavailable") => {
                ok = false;
                output["error"] = json!("no-package-manager");
                output["hint"] = json!(
                    "The runner has no package manager, so the package was not installed. \
                     Remove the entry, or add it where one is available."
                );
            }
            Some("failed") => ok = false,
            _ => {}
        },
        "remove"
            if matches!(
                status("/uninstall/status").as_deref(),
                Some("failed" | "unavailable")
            ) =>
        {
            ok = false;
            output["error"] = json!("uninstall-failed");
            output["hint"] = json!(
                "The plugins: entry is gone but the package is still installed; it may be a \
                 dependency of another package."
            );
        }
        _ => {}
    }
    // Only a change that reached the repository says what `plugins:` now is (even when the
    // package manager then failed: the entry was pushed). The list form
    // names packages; the map form (after a Configure) keys them.
    let declared = (landed && matches!(action, "add" | "remove"))
        .then(|| match output.get("plugins") {
            Some(Value::Array(items)) => Some(json!(
                items
                    .iter()
                    .filter_map(|p| p.as_str().or_else(|| p.get("name").and_then(Value::as_str)))
                    .collect::<Vec<_>>()
            )),
            Some(Value::Object(map)) => Some(json!(map.keys().collect::<Vec<_>>())),
            _ => None,
        })
        .flatten();
    Outcome {
        ok,
        output,
        warning,
        declared,
    }
}

struct Results(Deps);

impl Results {
    /// A census finished: keep it, if it is the one this snapshot waits for.
    async fn census_done(
        &self,
        project: &ProjectRef,
        d: &Value,
        task_ok: bool,
        result: &Value,
    ) -> Result<(), OneError> {
        let project_id = project.id.as_str();
        let task_id = d.get("id").and_then(Value::as_str).unwrap_or_default();
        let (said_ok, output) = unwrap_envelope(result);
        let ok = task_ok && said_ok != Some(false);
        // The census: `{plugins: [...]}` or a bare array.
        let plugins = output
            .get("plugins")
            .cloned()
            .or_else(|| output.is_array().then(|| output.clone()));
        // Only the census this snapshot is waiting for: an older one finishing late, or one
        // a change has since overtaken, would put back a stale list.
        sqlx::query(
            "UPDATE p_integrations.snapshots
                SET state = $2, plugins = COALESCE($3, plugins), error = $4,
                    refreshed_at = CASE WHEN $2 = 'ready' THEN now() ELSE refreshed_at END,
                    updated_at = now()
              WHERE project_id = $1 AND task_id = $5",
        )
        .bind(project_id)
        .bind(if ok && plugins.is_some() {
            "ready"
        } else {
            "failed"
        })
        .bind(plugins)
        .bind((!ok).then(|| {
            d.get("error")
                .and_then(Value::as_str)
                .unwrap_or("the plugin census failed")
                .to_owned()
        }))
        .bind(task_id)
        .execute(&self.0.pool)
        .await
        .map_err(pg)?;
        publish(
            &self.0,
            project.workspace,
            "integrations.updated",
            project_id,
        )
        .await?;
        Ok(())
    }
}

#[async_trait]
impl EventConsumer for Results {
    fn name(&self) -> &'static str {
        "integrations.results"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == TASK_FINISHED
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let d = &event.data;
        if d.get("purpose").and_then(Value::as_str) != Some(PURPOSE) {
            return Ok(());
        }
        let p = &d["payload"];
        let Some(project_id) = p.get("project_id").and_then(Value::as_str) else {
            return Ok(());
        };
        let Ok(project) = self.0.projects.by_id(project_id).await else {
            return Ok(());
        };
        let task_ok = d.get("ok").and_then(Value::as_bool) == Some(true);
        let result = d.get("result").cloned().unwrap_or(Value::Null);
        let action = p.get("action").and_then(Value::as_str).unwrap_or("list");
        if action == "list" {
            return self.census_done(&project, d, task_ok, &result).await;
        }
        // A write finished: keep what the framework said, then take a fresh census.
        let done = outcome(action, task_ok, &result);
        let verb = if matches!(action, "add" | "remove") {
            format!("`0 {action}`")
        } else {
            format!("`0 plugin {action}`")
        };
        let error = (!done.ok).then(|| {
            d.get("error")
                .and_then(Value::as_str)
                .filter(|e| !e.is_empty())
                .map_or_else(
                    || format!("{verb} failed"),
                    |e| format!("{verb} failed: {e}"),
                )
        });
        sqlx::query(
            "UPDATE p_integrations.snapshots
                SET last_result = $2, error = $3, declared = COALESCE($4, declared),
                    updated_at = now()
              WHERE project_id = $1",
        )
        .bind(project_id)
        .bind(
            json!({ "action": action, "plugin": p.get("name"), "ok": done.ok,
                      "result": done.output, "warning": done.warning }),
        )
        .bind(error)
        .bind(done.declared)
        .execute(&self.0.pool)
        .await
        .map_err(pg)?;
        let actor = project.created_by;
        // A change made from a team's SSO session keeps its census scoped too (spec 011 T-b).
        let scoped = p.get("scoped").and_then(Value::as_bool).unwrap_or(false);
        if let Err(e) = start(
            &self.0,
            &project,
            actor,
            scoped,
            "list",
            None,
            argv(&self.0, &["plugin", "list", "--json"]),
            &[],
            Claim::FollowUp,
        )
        .await
        {
            tracing::warn!(error = %e, "integrations: census refresh not started");
        }
        Ok(())
    }
}

// ── wiring ──────────────────────────────────────────────────────────────────

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

#[async_trait]
impl Plugin for IntegrationsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_integrations",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s = settings(cx.config())?;
        if !s.enabled {
            return Ok(());
        }
        let r = cx.resources();
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            tasks: r.require::<Tasks>(MANIFEST.id)?,
            settings: Arc::new(s),
        });
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![registrar.page("/projects/:project/integrations")?])
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Results(d.clone())) as Arc<dyn EventConsumer>])
            .unwrap_or_default()
    }
}

impl HttpSurface for IntegrationsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(show))
            .route("/refresh", post(refresh))
            .route("/catalog", get(browse))
            .route("/add", post(add))
            .route("/{name}/{action}", post(change))
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "integrations:",
            access: TopicAccess::Workspace {
                permission: "integrations:read",
            },
        }]
    }
    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("integrations.refreshing", &["project_id"]),
            ("integrations.updated", &["project_id"]),
        ]
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn secret_values_are_refused() {
        assert!(super::looks_secret(&json!({ "token": "ghp_abc" })));
        assert!(super::looks_secret(
            &json!({ "nested": { "k": "-----BEGIN PRIVATE KEY-----" } })
        ));
        assert!(super::looks_secret(
            &json!({ "url": "postgres://u:p@db/x" })
        ));
        assert!(!super::looks_secret(
            &json!({ "tokenName": "OPENAI_API_KEY", "port": 8080 })
        ));
        assert!(!super::looks_secret(
            &json!({ "url": "https://api.example.com" })
        ));
    }

    #[test]
    fn plugin_names() {
        assert!(super::valid_name("@ever-zero/proto-mcp-apps"));
        assert!(!super::valid_name("--json"));
        assert!(!super::valid_name("a b"));
    }

    #[test]
    fn the_frameworks_answer_decides_the_outcome() {
        let added = |install: &str| {
            json!({ "ok": true, "exitCode": 0, "output": {
                "phase": "add", "kind": "plugin", "package": "@ever-zero/deploy-vercel",
                "plugins": ["@ever-zero/deploy-vercel"], "install": { "status": install } } })
        };
        let done = super::outcome("add", true, &added("installed"));
        assert!(done.ok);
        assert_eq!(done.declared, Some(json!(["@ever-zero/deploy-vercel"])));
        assert_eq!(
            done.output["package"], "@ever-zero/deploy-vercel",
            "the output, unwrapped"
        );

        let missing = super::outcome("add", true, &added("unavailable"));
        assert!(!missing.ok, "wired but not installed is not added");
        assert_eq!(missing.output["error"], "no-package-manager");

        let failed = super::outcome(
            "add",
            false,
            &json!({ "ok": false, "exitCode": 1,
            "output": { "error": "install-failed", "hint": "check the registry" } }),
        );
        assert!(!failed.ok);
        assert_eq!(failed.output["hint"], "check the registry");

        let kept = super::outcome(
            "remove",
            true,
            &json!({ "ok": true, "exitCode": 0,
            "output": { "plugins": [], "uninstall": { "status": "failed" } } }),
        );
        assert!(!kept.ok, "the package is still there");
        assert_eq!(kept.declared, Some(json!([])), "but the entry is gone");

        // A change that never reached the repository says nothing about `plugins:`.
        let unpushed = super::outcome(
            "add",
            false,
            &json!({ "ok": false, "exitCode": 1,
            "output": { "error": "push-failed", "plugins": ["@ever-zero/x"] } }),
        );
        assert_eq!(unpushed.declared, None);
        // The map form (after a Configure) is read by its keys.
        let mapped = super::outcome(
            "add",
            true,
            &json!({ "ok": true, "exitCode": 0,
            "output": { "plugins": { "@ever-zero/x": { "options": {} } },
                        "install": { "status": "installed" } } }),
        );
        assert_eq!(mapped.declared, Some(json!(["@ever-zero/x"])));

        let skill = super::outcome(
            "add",
            true,
            &json!({ "ok": true, "exitCode": 0,
            "output": { "kind": "skill", "status": "exists" } }),
        );
        assert!(skill.ok && skill.warning.is_some());

        let bare = super::outcome("enable", true, &json!({ "plugin": "x", "changed": true }));
        assert!(bare.ok);
        assert_eq!(bare.output["plugin"], "x");
        assert_eq!(bare.declared, None);
    }

    #[test]
    fn a_census_comes_in_the_envelope() {
        let (ok, output) = super::unwrap_envelope(&json!({ "ok": true, "exitCode": 0,
            "output": { "phase": "plugin", "action": "list", "plugins": [{ "name": "a" }] } }));
        assert_eq!(ok, Some(true));
        assert_eq!(output["plugins"][0]["name"], "a");
        let (ok, output) = super::unwrap_envelope(&json!({ "plugins": [] }));
        assert_eq!(ok, None);
        assert!(output["plugins"].is_array());
    }
}
