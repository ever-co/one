//! `secrets` — project and team secrets (rules R80, R81, R104).
//!
//! Values live in a backend (`secrets-ever` by default, `secrets-openbao`, `secrets-github`); this
//! plugin owns which backend a project uses, the API, the owner's export, and the resolver runs
//! and sites get their env from.
//!
//! - **Selection** (R80): the project's choice → its binding → the team default → `ever`. A
//!   project's choice is written **Git-first** to its data repo's `ever.yml` (`secrets.provider`,
//!   the file the framework reads) and mirrored here; reading compares the two and flags
//!   divergence. A new project takes the team default at creation. Switching never copies values.
//! - **Values never come back** (R80): set, delete and list names. Only `secrets:manage` (admins
//!   and owners) can export readable values (R81, no lock-in).
//! - Typed errors: `backend-unsupported`, `backend-token-unavailable`; never a silent fallback.
//!
//! **Variables for hosted resources** (spec 030 / H09): variables of six kinds at four scopes
//! (workspace → project → environment → resource) in `p_secrets.variables`, the configuration
//! resolver behind the `ConfigResolver` slot, and the `variables.*` actions (the plugin's
//! declared token prefix) on every surface. Zero projects keep the model above unchanged.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{AccountId, Event, OneError, PendingEvent, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, TopicAccess, TopicRule,
};
use ever_one_plugin_api::Action;
use ever_one_plugin_api::{
    Capability, EventConsumer, JobHandler, Migration, MigrationSet, Plugin, PluginContext,
    PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_project_registry_api::{ConfigFile, ConfigWrite, ProjectDirectory, ProjectRef};
use ever_one_resources_api::ResourceKinds;
use ever_one_resources_api::slots::ResourceCatalog;
use ever_one_secrets_api::config::ConfigResolver;
use ever_one_secrets_api::{
    DEFAULT_BACKEND, KNOWN_BACKENDS, SecretEnv, SecretMeta, SecretTarget, SecretValue,
    SecretsBackend, SecretsBackends, SecretsDirectory, SecretsError, valid_environment,
    valid_secret_name,
};

mod actions;
mod bindings;
mod dotenv;
mod drift;
mod envfile;
mod external;
mod files;
mod generate;
mod http;
mod ops;
mod purge;
mod readers;
mod resolve;
mod rotate;
mod vars;
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("secrets"),
    name: "Secrets",
    version: "0.1.0",
    description: "Project and team secrets: names, backend selection, export; values in a backend.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::SecretsRead,
        Capability::AssistantTool,
        Capability::McpTool,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
    ],
    permissions: &["secrets:read", "secrets:write", "secrets:manage"],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_110_000,
        name: "selections",
        sql: include_str!("../migrations/20261021110000_selections.sql"),
    },
    Migration {
        version: 20_261_107_210_000,
        name: "variables",
        sql: include_str!("../migrations/20261107210000_variables.sql"),
    },
    Migration {
        version: 20_261_112_100_000,
        name: "value_version",
        sql: include_str!("../migrations/20261112100000_value_version.sql"),
    },
    Migration {
        version: 20_261_122_190_000,
        name: "generations",
        sql: include_str!("../migrations/20261122190000_generations.sql"),
    },
    Migration {
        version: 20_261_122_210_000,
        name: "retired_values",
        sql: include_str!("../migrations/20261122210000_retired_values.sql"),
    },
];

/// The scope key for team-wide rows.
const TEAM: &str = "_team";

/// Where a workspace-scope hosting secret is kept unless the person names a backend (decision 18).
const DEFAULT_BACKEND_FOR_WORKSPACE: &str = DEFAULT_BACKEND;

/// The `ever.yml` token for a backend id (the default store is `ever`; R104).
fn yml_token(backend: &str) -> &str {
    backend
}

/// The backend id a `ever.yml` token names (`ever-one` is accepted for the hosted store).
fn backend_of_token(token: &str) -> Option<&'static str> {
    match token.trim() {
        "ever" | "ever-one" => Some("ever"),
        "openbao" | "vault" => Some("openbao"),
        "github" => Some("github"),
        "doppler" => Some("doppler"),
        _ => None,
    }
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    backends: SecretsBackends,
    projects: ProjectDirectory,
    /// Seals plain variable values at rest (spec H09 decision 1).
    sealer: Arc<Sealer>,
    /// Resources and environments, read for the resolver (spec H09).
    catalog: ResourceCatalog,
    /// Kinds, for their outputs (spec H09 decision 8).
    kinds: ResourceKinds,
    /// Where a resource answers on a cluster, for its outputs (spec 035 / H14).
    namespaces: ever_one_resources_api::ClusterNamespaces,
    /// The configuration resolver (this plugin's, through its slot).
    config: ConfigResolver,
    /// The secret managers a workspace can bind (spec H09 decision 19).
    externals: ever_one_secrets_api::ExternalManagers,
    /// Targets by id: a resource on a `GitOps` target takes a value through its store, not a
    /// restart (spec 035 / H14).
    directory: ever_one_deploy_api::workload_target::TargetDirectory,
}

/// The plugin.
#[derive(Default)]
pub struct SecretsPlugin {
    deps: OnceLock<Deps>,
}

impl SecretsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

fn api(e: sqlx::Error) -> ApiError {
    ApiError::from(pg(e))
}

/// Maps a backend error to the problem the person sees (typed, never a silent fallback).
fn backend_problem(e: SecretsError) -> ApiError {
    match e {
        SecretsError::Unsupported(detail) => ApiError {
            kind: "backend-unsupported",
            status: 422,
            title: "Not supported by this backend",
            detail,
            reason: None,
        },
        SecretsError::TokenUnavailable(detail) => ApiError {
            kind: "backend-token-unavailable",
            status: 424,
            title: "The backend needs a credential",
            detail,
            reason: None,
        },
        SecretsError::Other(e) => ApiError::from(e),
    }
}

// ── selection ───────────────────────────────────────────────────────────────

/// Where a project's (or the team's) backend choice comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Selection {
    /// The backend id in effect.
    pub backend: String,
    /// `project`, `team` or `default`.
    pub source: String,
}

async fn stored(
    pool: &PgPool,
    workspace: WorkspaceId,
    scope: &str,
) -> Result<Option<String>, OneError> {
    sqlx::query("SELECT backend FROM p_secrets.selections WHERE workspace_id = $1 AND scope = $2")
        .bind(workspace.to_string())
        .bind(scope)
        .fetch_optional(pool)
        .await
        .map_err(pg)?
        .map(|r| r.try_get::<String, _>("backend"))
        .transpose()
        .map_err(pg)
}

async fn effective(
    pool: &PgPool,
    workspace: WorkspaceId,
    project: Option<&ProjectRef>,
) -> Result<Selection, OneError> {
    if let Some(p) = project
        && let Some(backend) = stored(pool, workspace, &p.id).await?
    {
        return Ok(Selection {
            backend,
            source: "project".into(),
        });
    }
    if let Some(backend) = stored(pool, workspace, TEAM).await? {
        return Ok(Selection {
            backend,
            source: "team".into(),
        });
    }
    Ok(Selection {
        backend: DEFAULT_BACKEND.into(),
        source: "default".into(),
    })
}

async fn save_selection(
    pool: &PgPool,
    workspace: WorkspaceId,
    scope: &str,
    backend: Option<&str>,
    actor: Option<AccountId>,
) -> Result<(), OneError> {
    match backend {
        Some(b) => {
            sqlx::query(
                "INSERT INTO p_secrets.selections (workspace_id, scope, backend, updated_by, updated_at)
                 VALUES ($1, $2, $3, $4, now())
                 ON CONFLICT (workspace_id, scope)
                 DO UPDATE SET backend = EXCLUDED.backend, updated_by = EXCLUDED.updated_by, updated_at = now()",
            )
            .bind(workspace.to_string())
            .bind(scope)
            .bind(b)
            .bind(actor.map(|a| a.to_string()))
            .execute(pool)
            .await
            .map_err(pg)?;
        }
        None => {
            sqlx::query("DELETE FROM p_secrets.selections WHERE workspace_id = $1 AND scope = $2")
                .bind(workspace.to_string())
                .bind(scope)
                .execute(pool)
                .await
                .map_err(pg)?;
        }
    }
    Ok(())
}

fn backend(deps: &Deps, id: &str) -> Result<Arc<dyn SecretsBackend>, SecretsError> {
    deps.backends.get(id).ok_or_else(|| {
        SecretsError::Unsupported(format!("the `{id}` secrets backend is not configured here"))
    })
}

// ── HTTP ────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct Scope {
    project: Option<String>,
    environment: Option<String>,
}

async fn resolve_scope(
    deps: &Deps,
    access: &Access,
    project: Option<&str>,
) -> ApiResult<Option<ProjectRef>> {
    match project.filter(|p| !p.is_empty()) {
        Some(slug) => Ok(Some(deps.projects.resolve(access.workspace, slug).await?)),
        None => Ok(None),
    }
}

fn target(access: &Access, project: Option<ProjectRef>) -> SecretTarget {
    SecretTarget {
        workspace: access.workspace,
        project,
        actor: Some(access.account),
        slot: None,
    }
}

#[derive(Debug, Serialize)]
struct Listing {
    backend: String,
    source: String,
    readable: bool,
    /// What the project's `ever.yml` says, when it could be read.
    git_backend: Option<String>,
    /// The Git file and the platform disagree.
    divergent: bool,
    secrets: Vec<SecretMeta>,
}

async fn git_choice(deps: &Deps, access: &Access, project: &ProjectRef) -> Option<String> {
    let config = deps
        .projects
        .read_config(
            access.workspace,
            Some(project),
            ConfigFile::ProjectConfig,
            access.account,
        )
        .await
        .ok()
        .flatten()?;
    let token = config.get("secrets")?.get("provider")?.as_str()?;
    Some(backend_of_token(token).map_or_else(|| token.to_owned(), str::to_owned))
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<Scope>,
) -> ApiResult<Json<Listing>> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "secrets:read").await?;
    let project = resolve_scope(&deps, &access, q.project.as_deref()).await?;
    if let Some(env) = &q.environment
        && !valid_environment(env)
    {
        return Err(ApiError::invalid("invalid environment"));
    }
    let selection = effective(&deps.pool, access.workspace, project.as_ref()).await?;
    let git_backend = match &project {
        Some(p) => git_choice(&deps, &access, p).await,
        None => None,
    };
    let divergent = project.is_some()
        && selection.source == "project"
        && git_backend
            .as_deref()
            .is_some_and(|g| g != selection.backend);
    let b = backend(&deps, &selection.backend).map_err(backend_problem)?;
    let secrets = b
        .list(&target(&access, project), q.environment.as_deref())
        .await
        .map_err(backend_problem)?;
    Ok(Json(Listing {
        readable: b.readable(),
        backend: selection.backend,
        source: selection.source,
        git_backend,
        divergent,
        secrets,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetSecret {
    project: Option<String>,
    environment: String,
    name: String,
    value: String,
}

fn check_name_env(name: &str, environment: &str) -> ApiResult<()> {
    if !valid_secret_name(name) {
        return Err(ApiError::invalid(
            "a secret name is an env-var name: A–Z, 0–9 and _, not starting with a digit or ONE_",
        ));
    }
    if !valid_environment(environment) {
        return Err(ApiError::invalid("invalid environment"));
    }
    Ok(())
}

async fn record(
    deps: &Deps,
    access: &Access,
    action: &str,
    project: Option<&ProjectRef>,
    data: Value,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&access.principal, action)
            .in_workspace(access.workspace)
            .target(project.map_or_else(|| "team".to_owned(), |p| format!("project:{}", p.id)))
            .data(data.clone()),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(format!("secrets:{}", access.workspace), action, data),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

async fn set(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<SetSecret>,
) -> ApiResult<StatusCode> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "secrets:write").await?;
    check_name_env(&body.name, &body.environment)?;
    let project = resolve_scope(&deps, &access, body.project.as_deref()).await?;
    let selection = effective(&deps.pool, access.workspace, project.as_ref()).await?;
    let b = backend(&deps, &selection.backend).map_err(backend_problem)?;
    b.set(
        &target(&access, project.clone()),
        &body.environment,
        &body.name,
        &SecretValue::new(body.value),
    )
    .await
    .map_err(backend_problem)?;
    record(
        &deps,
        &access,
        "secret.set",
        project.as_ref(),
        json!({ "name": body.name, "environment": body.environment, "backend": selection.backend,
                "project": project.as_ref().map(|p| p.slug.clone()) }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct DeleteQuery {
    project: Option<String>,
    environment: String,
    name: String,
}

async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<DeleteQuery>,
) -> ApiResult<StatusCode> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "secrets:write").await?;
    check_name_env(&q.name, &q.environment)?;
    let project = resolve_scope(&deps, &access, q.project.as_deref()).await?;
    let selection = effective(&deps.pool, access.workspace, project.as_ref()).await?;
    let b = backend(&deps, &selection.backend).map_err(backend_problem)?;
    let removed = b
        .delete(&target(&access, project.clone()), &q.environment, &q.name)
        .await
        .map_err(backend_problem)?;
    if !removed {
        return Err(ApiError::not_found("no such secret"));
    }
    record(
        &deps,
        &access,
        "secret.deleted",
        project.as_ref(),
        json!({ "name": q.name, "environment": q.environment, "backend": selection.backend,
                "project": project.as_ref().map(|p| p.slug.clone()) }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize)]
struct BackendView {
    id: String,
    configured: bool,
    readable: Option<bool>,
}

async fn backends(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<BackendView>>> {
    Access::require(&deps.pool, &deps.tenancy, &p, "secrets:read").await?;
    Ok(Json(
        KNOWN_BACKENDS
            .iter()
            .map(|id| {
                let b = deps.backends.get(id);
                BackendView {
                    id: (*id).to_owned(),
                    configured: b.is_some(),
                    readable: b.map(|b| b.readable()),
                }
            })
            .collect(),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Select {
    project: Option<String>,
    /// A backend id, or `null` to clear the choice (inherit again).
    backend: Option<String>,
}

#[derive(Debug, Serialize)]
struct Selected {
    backend: String,
    source: String,
    /// What happened to the Git write (projects only).
    git: Option<ConfigWrite>,
}

async fn select(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Select>,
) -> ApiResult<Json<Selected>> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "secrets:manage").await?;
    let project = resolve_scope(&deps, &access, body.project.as_deref()).await?;
    if let Some(b) = &body.backend {
        if !KNOWN_BACKENDS.contains(&b.as_str()) {
            return Err(ApiError::invalid(format!("unknown secrets backend `{b}`")));
        }
        backend(&deps, b).map_err(backend_problem)?;
    }
    // Git first (R80): the project's `ever.yml` is the source of truth the framework reads; the
    // team default has no Git home (Zero's workspace `ever.yml` is strict) and lives here only.
    let git = match &project {
        Some(proj) => {
            let patch =
                json!({ "secrets": { "provider": body.backend.as_deref().map(yml_token) } });
            Some(
                deps.projects
                    .patch_config(
                        access.workspace,
                        Some(proj),
                        ConfigFile::ProjectConfig,
                        access.account,
                        &patch,
                    )
                    .await?,
            )
        }
        None => None,
    };
    let scope = project.as_ref().map_or(TEAM, |p| p.id.as_str());
    save_selection(
        &deps.pool,
        access.workspace,
        scope,
        body.backend.as_deref(),
        Some(access.account),
    )
    .await?;
    record(
        &deps,
        &access,
        "secrets.backend_selected",
        project.as_ref(),
        json!({ "backend": body.backend, "project": project.as_ref().map(|p| p.slug.clone()) }),
    )
    .await?;
    let now = effective(&deps.pool, access.workspace, project.as_ref()).await?;
    Ok(Json(Selected {
        backend: now.backend,
        source: now.source,
        git,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    project: Option<String>,
    environment: String,
}

/// R81: owners (and admins) can always take their values out — no lock-in.
async fn export(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Export>,
) -> ApiResult<Json<BTreeMap<String, String>>> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "secrets:manage").await?;
    // Either kind of browser session (`Access` already holds a team-SSO session to its team).
    if !access.principal.is_browser() {
        return Err(ApiError::forbidden(
            "exporting secret values needs a browser session",
        ));
    }
    if !valid_environment(&body.environment) {
        return Err(ApiError::invalid("invalid environment"));
    }
    let project = resolve_scope(&deps, &access, body.project.as_deref()).await?;
    let selection = effective(&deps.pool, access.workspace, project.as_ref()).await?;
    let b = backend(&deps, &selection.backend).map_err(backend_problem)?;
    let t = target(&access, project.clone());
    let names: Vec<String> = b
        .list(&t, Some(&body.environment))
        .await
        .map_err(backend_problem)?
        .into_iter()
        .map(|m| m.name)
        .collect();
    let values = b
        .resolve(&t, &body.environment, &names)
        .await
        .map_err(backend_problem)?;
    record(
        &deps,
        &access,
        "secrets.exported",
        project.as_ref(),
        json!({ "environment": body.environment, "count": values.len(),
                "project": project.as_ref().map(|p| p.slug.clone()) }),
    )
    .await?;
    Ok(Json(
        values
            .into_iter()
            .map(|(k, v)| (k, v.expose().to_owned()))
            .collect(),
    ))
}

#[derive(Debug, Serialize)]
struct PostureRow {
    slug: String,
    name: String,
    backend: String,
    source: String,
}

#[derive(Debug, Serialize)]
struct Posture {
    team_default: Option<String>,
    projects: Vec<PostureRow>,
}

/// The team view: which backend each project uses, in one query (R74).
async fn posture(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Posture>> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "secrets:read").await?;
    let rows =
        sqlx::query("SELECT scope, backend FROM p_secrets.selections WHERE workspace_id = $1")
            .bind(access.workspace.to_string())
            .fetch_all(&deps.pool)
            .await
            .map_err(api)?;
    let mut chosen: BTreeMap<String, String> = BTreeMap::new();
    for r in rows {
        chosen.insert(
            r.try_get("scope").map_err(api)?,
            r.try_get("backend").map_err(api)?,
        );
    }
    let team_default = chosen.get(TEAM).cloned();
    let projects = deps
        .projects
        .list(access.workspace)
        .await?
        .into_iter()
        .filter(|p| p.status != "archived")
        .map(|p| {
            let (backend, source) = match chosen.get(&p.id) {
                Some(b) => (b.clone(), "project"),
                None => match &team_default {
                    Some(b) => (b.clone(), "team"),
                    None => (DEFAULT_BACKEND.to_owned(), "default"),
                },
            };
            PostureRow {
                slug: p.slug,
                name: p.name,
                backend,
                source: source.to_owned(),
            }
        })
        .collect();
    Ok(Json(Posture {
        team_default,
        projects,
    }))
}

// ── the resolver runs and sites use (R81) ───────────────────────────────────

struct Resolver(Deps);

#[async_trait]
impl SecretEnv for Resolver {
    async fn env_for(
        &self,
        workspace: WorkspaceId,
        project: Option<&ProjectRef>,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        let names: Vec<String> = names
            .iter()
            .filter(|n| valid_secret_name(n))
            .cloned()
            .collect();
        let mut out = BTreeMap::new();
        if let Some(p) = project {
            let selection = effective(&self.0.pool, workspace, Some(p)).await?;
            let b = backend(&self.0, &selection.backend)?;
            let t = SecretTarget {
                workspace,
                project: Some(p.clone()),
                actor: None,
                slot: None,
            };
            out = b.resolve(&t, environment, &names).await?;
        }
        let missing: Vec<String> = names
            .iter()
            .filter(|n| !out.contains_key(*n))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let selection = effective(&self.0.pool, workspace, None).await?;
            let b = backend(&self.0, &selection.backend)?;
            if b.readable() {
                let t = SecretTarget {
                    workspace,
                    project: None,
                    actor: None,
                    slot: None,
                };
                out.extend(b.resolve(&t, environment, &missing).await?);
            }
        }
        Ok(out)
    }
}

// ── a new project takes the team default at creation (R80) ───────────────────

struct Inherit(Deps);

#[async_trait]
impl EventConsumer for Inherit {
    fn name(&self) -> &'static str {
        "secrets.inherit"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "project.created"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Some(workspace) = event
            .topic
            .as_str()
            .strip_prefix("projects:")
            .and_then(|w| w.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        let Some(project) = event.data.get("id").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(default) = stored(&self.0.pool, workspace, TEAM).await? else {
            return Ok(());
        };
        sqlx::query(
            "INSERT INTO p_secrets.selections (workspace_id, scope, backend, updated_at)
             VALUES ($1, $2, $3, now()) ON CONFLICT (workspace_id, scope) DO NOTHING",
        )
        .bind(workspace.to_string())
        .bind(project)
        .bind(default)
        .execute(&self.0.pool)
        .await
        .map_err(pg)?;
        Ok(())
    }
}

// ── plugin wiring ───────────────────────────────────────────────────────────

#[async_trait]
impl Plugin for SecretsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Spec H09's actions are `variables.…` (the hosting program's conventions, H23 decision 4).
    fn token_prefixes(&self) -> &'static [&'static str] {
        &["variables"]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_secrets",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            backends: r.require::<SecretsBackends>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            catalog: r.require::<ResourceCatalog>(MANIFEST.id)?,
            kinds: r.require::<ResourceKinds>(MANIFEST.id)?,
            // Absent in compositions without the slot: no resource is on a cluster then.
            namespaces: r
                .get::<ever_one_resources_api::ClusterNamespaces>()
                .unwrap_or_default(),
            config: r.require::<ConfigResolver>(MANIFEST.id)?,
            // Absent in compositions that predate the registry: nothing can be bound then.
            externals: r
                .get::<ever_one_secrets_api::ExternalManagers>()
                .unwrap_or_default(),
            directory: r
                .get::<ever_one_deploy_api::workload_target::TargetDirectory>()
                .unwrap_or_default(),
        };
        // The server binds this plugin's copies of both slots as their provider's; a composition
        // that did not would refuse these, and the boot fails.
        r.require::<SecretsDirectory>(MANIFEST.id)?
            .install(Arc::new(Resolver(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        deps.config
            .install(Arc::new(resolve::Resolver(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        // Spec 035 / H14: which running resources read a value, by H09's drift.
        if let Some(drift) = r.get::<ever_one_secrets_api::drift::ConfigDrift>() {
            drift
                .install(Arc::new(readers::Readers(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/secrets")?,
            registrar.page("/projects/:project/secrets")?,
        ])
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(Inherit(d.clone())) as Arc<dyn EventConsumer>,
                    Arc::new(drift::DriftConsumer(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(drift::Sweep(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(purge::Purge(d.clone())),
                    Arc::new(external::Poll(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    /// Spec 030 decision 22: what an event cannot say (another resource's output changed) is
    /// found by the sweep.
    fn schedules(&self) -> Vec<Schedule> {
        vec![
            Schedule {
                kind: drift::SWEEP_JOB,
                every: std::time::Duration::from_mins(5),
                payload: json!({}),
            },
            Schedule {
                kind: purge::PURGE_JOB,
                every: std::time::Duration::from_hours(24),
                payload: json!({}),
            },
            // Decision 22: external keys are re-checked for new versions every 15 minutes.
            Schedule {
                kind: external::POLL_JOB,
                every: std::time::Duration::from_mins(15),
                payload: json!({}),
            },
        ]
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        actions::all(self.deps.get())
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[
            ever_one_plugin_api::SealedColumn {
                table: "p_secrets.variables",
                column: "value_sealed",
                key: &["id"],
                aad: "secrets-variables:{id}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_secrets.bindings",
                column: "credential_sealed",
                key: &["id"],
                aad: "secrets-bindings:{id}",
                seals_plain: false,
            },
        ]
    }
}

impl HttpSurface for SecretsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        let actions: std::collections::BTreeMap<&'static str, Arc<dyn Action>> =
            actions::all(Some(&deps))
                .into_iter()
                .map(|a| (a.name(), a))
                .collect();
        let variables = http::routes(http::Http {
            deps: deps.clone(),
            actions: Arc::new(actions),
        });
        Router::new()
            .route("/", get(list).put(set).delete(remove))
            .route("/backends", get(backends))
            .route("/selection", post(select))
            .route("/export", post(export))
            .route("/posture", get(posture))
            .with_state(deps)
            .merge(variables)
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        // Also built from an unstarted plugin (`ever-one openapi`): the routes and their schemas
        // come from the action types, which need no running state to describe themselves.
        http::openapi(&actions::all(None))
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "secrets:",
            access: TopicAccess::Workspace {
                permission: "secrets:read",
            },
        }]
    }
    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("secret.set", &["name", "environment", "backend", "project"]),
            (
                "secret.deleted",
                &["name", "environment", "backend", "project"],
            ),
            ("secrets.backend_selected", &["backend", "project"]),
            (
                "secrets.exported",
                &["environment", "count", "project", "resource_id", "phase"],
            ),
            // Spec H09 decision 28: names and places, never values.
            (
                "variables.changed",
                &[
                    "ids",
                    "names",
                    "scope",
                    "project_id",
                    "environment_id",
                    "resource_id",
                    "change",
                ],
            ),
            ("config.drifted", &["resource_id", "names", "policy"]),
            // Labels and managers, never settings or credentials.
            ("bindings.changed", &["id", "label", "backend", "change"]),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::backend_of_token;

    #[test]
    fn yml_tokens_map_to_backends() {
        assert_eq!(backend_of_token("ever"), Some("ever"));
        assert_eq!(backend_of_token("ever-one"), Some("ever"));
        assert_eq!(backend_of_token("github"), Some("github"));
        assert_eq!(backend_of_token("vault"), Some("openbao"));
        assert_eq!(backend_of_token("nope"), None);
    }

    /// A-H09-14: every action is a route and every route an action; no action's input can ask
    /// for a secret's value; the `OpenAPI` fragment lists every route under its own id.
    #[test]
    fn every_action_is_a_route_and_the_openapi_fragment_lists_them() {
        use std::collections::BTreeSet;

        use serde_json::Value;

        use super::http::ROUTES;

        let actions = super::actions::all(None);
        assert!(actions.len() >= 13, "{}", actions.len());
        for action in &actions {
            assert!(
                ROUTES.iter().any(|(_, _, name, _)| *name == action.name()),
                "{} has no route",
                action.name()
            );
            let schema = action.input_schema();
            assert_eq!(
                schema["additionalProperties"],
                Value::Bool(false),
                "{} accepts unknown fields",
                action.name()
            );
            assert!(
                schema["properties"].get("secrets").is_none(),
                "{} can be asked for secret values",
                action.name()
            );
        }
        let doc = serde_json::to_value(super::http::openapi(&actions).expect("a fragment"))
            .expect("json");
        let paths = doc["paths"].as_object().expect("paths");
        let mut ids = BTreeSet::new();
        for (method, path, name, operation) in ROUTES {
            assert!(
                actions.iter().any(|a| a.name() == *name),
                "{path} runs unknown action {name}"
            );
            let op = &paths[&format!("/v1/secrets{path}")][*method];
            assert_eq!(op["operationId"], *operation, "{method} {path}");
            assert!(ids.insert(*operation), "`{operation}` names two operations");
        }
        // What the path says is not asked for again; a listing's place is its query.
        let body = |path: &str, method: &str| {
            paths[path][method]["requestBody"]["content"]["application/json"]["schema"].clone()
        };
        let on_resource = body("/v1/secrets/resources/{id}/variables", "post");
        assert!(on_resource["properties"].get("resource").is_none());
        assert!(on_resource["properties"].get("name").is_some());
        assert!(
            body("/v1/secrets/variables", "post")["properties"]
                .get("resource")
                .is_some()
        );
        let listed: Vec<&str> = paths["/v1/secrets/variables"]["get"]["parameters"]
            .as_array()
            .expect("parameters")
            .iter()
            .filter_map(|p| p["name"].as_str())
            .collect();
        assert!(
            listed.contains(&"project") && listed.contains(&"workspace"),
            "{listed:?}"
        );
        // Decision 25: only the export route's body can ask for secret values.
        assert!(
            body("/v1/secrets/resources/{id}/variables:export", "post")["properties"]
                .get("secrets")
                .is_some()
        );
        assert!(
            paths["/v1/secrets/resources/{id}/variables:export"]["get"]
                .get("requestBody")
                .is_none()
        );
    }
}
