//! `tasks` — work that runs to completion on a runner: render builds, `0 plugins …` (the
//! framework's `rebake` and `task` kinds, rule R102).
//!
//! Other plugins start tasks through the `Tasks` slot of the runner contract. A task:
//! 1. gets a per-task token (only its hash is stored) and an **explicit** environment: the
//!    callback base, the command, the clone URL with the person's own token (R56), the artifact
//!    directory, the paths to push back, and whatever the caller adds (resolved secrets);
//! 2. runs on the runner the project (or team) chose — a chosen runner that is not set up here is
//!    a typed error, never a silent fallback;
//! 3. reports back over three callbacks: `log` (stored as `build` records through the logs
//!    sink), `artifact` (a tar.gz kept in storage under `artifacts/`), `result`;
//! 4. publishes `task.finished` (topic `tasks:<workspace>`) with the caller's payload, so the
//!    caller reacts in its own consumer.
//!
//! A task a person started (`TaskSpec::actor` with `started_by_actor`) also tells its program who
//! that is: `EVER_AUTH_URL` + `EVER_AUTH_TOKEN` (an `onej_…` token, only its hash stored), written
//! last so neither the caller's environment nor a project's can replace them, and answered by
//! `ever-auth` only while the task runs (spec 009). A system task gets neither, and neither does
//! platform-started work that only runs as someone (a watch re-bake as the project's creator):
//! that person never chose to run the code.
//!
//! Tasks that never start (30 minutes) or run too long (`max_minutes`) are failed by a reaper.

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
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{AccountId, OneError, PendingEvent, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_deploy_api::PreviewRef;
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, PublicUrl, TopicAccess, TopicRule,
};
use ever_one_logs_api::{Level, LogEntry, LogSinks, Provenance, Source};
use ever_one_plugin_api::{
    Capability, JobHandler, JobOutcome, Migration, MigrationSet, Plugin, PluginContext,
    PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_project_registry_api::{ProjectDirectory, ProjectRef};
use ever_one_runner_api::{
    EndedReason, JobIdentities, JobIdentity, JobIdentityResolver, JobSpec, RunnerSelection,
    Runners, TASK_FINISHED, TaskHandle, TaskService, TaskSpec, Tasks, agent_env, program_env,
    start_checked,
};
use ever_one_storage_api::{MAX_ARTIFACT_BYTES, Storages};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use ever_one_vcs_api::VcsProviders;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("tasks"),
    name: "Tasks",
    version: "0.1.0",
    description: "Builds and other run-to-completion work on a runner, with logs and artifacts.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::Storage,
    ],
    permissions: &["tasks:read"],
    outbound_hosts: &[],
    env: &["ONE_LOGS_RETAIN_BODIES"],
    storage: &["artifacts/tasks/"],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_160_000,
        name: "tasks",
        sql: include_str!("../migrations/20261021160000_tasks.sql"),
    },
    Migration {
        version: 20_261_028_100_000,
        name: "identity",
        sql: include_str!("../migrations/20261028100000_identity.sql"),
    },
    Migration {
        version: 20_261_030_000_000,
        name: "scoped",
        sql: include_str!("../migrations/20261030000000_scoped.sql"),
    },
];

const REAP_JOB: &str = "tasks.reap";
/// Lines one log callback may carry.
const MAX_LINES: usize = 1000;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// The base runners call back to (default: the public URL); in a cluster, an internal URL.
    callback_url: Option<String>,
    /// The runner when neither the project nor the team chose one.
    default_runner: Option<String>,
    /// The longest a task may run.
    max_minutes: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            callback_url: None,
            default_runner: None,
            max_minutes: 60,
        }
    }
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    runners: Runners,
    selection: RunnerSelection,
    projects: ProjectDirectory,
    vcs: VcsProviders,
    storages: Storages,
    logs: LogSinks,
    public_url: PublicUrl,
    settings: Arc<Settings>,
    /// Artifact uploads held in memory at once.
    uploads: Arc<tokio::sync::Semaphore>,
    /// Billing's say before metered work starts (open without a billing plugin).
    gates: ever_one_billing_api::BillingGates,
    /// Where a task's program asks who it runs as (`ever-auth`), and where tasks answer for
    /// their identity tokens.
    identities: JobIdentities,
}

/// The plugin.
#[derive(Default)]
pub struct TasksPlugin {
    deps: OnceLock<Deps>,
}

impl TasksPlugin {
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

// ── starting ────────────────────────────────────────────────────────────────

struct Service(Deps);

#[async_trait]
impl TaskService for Service {
    async fn start(&self, spec: TaskSpec) -> Result<TaskHandle, OneError> {
        start(&self.0, spec).await
    }

    async fn cancel(&self, task_id: &str) -> Result<(), OneError> {
        let row = sqlx::query(
            "SELECT runner, job_id FROM p_tasks.tasks WHERE id = $1 AND state IN ('starting', 'running')",
        )
        .bind(task_id)
        .fetch_optional(&self.0.pool)
        .await
        .map_err(pg)?;
        let Some(row) = row else { return Ok(()) };
        let runner: String = row.try_get("runner").map_err(pg)?;
        let job: Option<String> = row.try_get("job_id").map_err(pg)?;
        if let (Some(r), Some(job)) = (self.0.runners.get(&runner), job) {
            let _ = r.end(&job, EndedReason::Closed).await;
        }
        finish(&self.0, task_id, false, 130, "", None, Some("canceled")).await?;
        Ok(())
    }
}

async fn clone_url(
    deps: &Deps,
    project: &ProjectRef,
    spec: &TaskSpec,
) -> Result<Option<String>, OneError> {
    let Some(actor) = spec.actor else {
        return Ok(None);
    };
    if project.provider != "github" {
        return Ok(None);
    }
    let Some(host) = deps.vcs.get("github") else {
        return Ok(None);
    };
    let Some(token) = host.user_token(actor).await.ok().flatten() else {
        return Ok(None);
    };
    // Work started from a team's SSO session never carries the person's own token (T-b): a
    // public repository is cloned without credentials, a private one is refused up front.
    if spec.scoped {
        return scoped_clone_url(host.as_ref(), &token, project)
            .await
            .map(Some);
    }
    Ok(Some(format!(
        "https://x-access-token:{token}@github.com/{}/{}.git",
        project.owner, project.repo
    )))
}

/// The clone URL of scoped work (spec 011 T-b): the repository's public URL, or a refusal when
/// it is private. The person's token only asks GitHub which, here on the server.
async fn scoped_clone_url(
    host: &dyn ever_one_vcs_api::VcsProvider,
    token: &str,
    project: &ProjectRef,
) -> Result<String, OneError> {
    let wanted = ever_one_vcs_api::RepoRef {
        host: "github".into(),
        owner: project.owner.clone(),
        repo: project.repo.clone(),
    };
    if host.repo(token, &wanted).await?.is_some_and(|r| r.private) {
        return Err(OneError::forbidden(
            "this repository is private: work started from your team's single sign-on cannot use \
             your own GitHub access; start it from your full sign-in",
        ));
    }
    Ok(format!(
        "https://github.com/{}/{}.git",
        project.owner, project.repo
    ))
}

#[allow(
    clippy::too_many_lines,
    reason = "one linear start: project, runner, environment, row, job"
)]
async fn start(deps: &Deps, spec: TaskSpec) -> Result<TaskHandle, OneError> {
    // R127: a paused team (spend cap, ended trial) starts no new metered work.
    deps.gates
        .check(spec.workspace, ever_one_billing_api::GatedWork::TaskStart)
        .await?;
    let project = match spec.project_id.as_deref() {
        Some(id) => {
            let p = deps.projects.by_id(id).await?;
            if p.workspace != spec.workspace {
                return Err(OneError::not_found("project"));
            }
            Some(p)
        }
        None => None,
    };
    let chosen = deps
        .selection
        .runner_for(spec.workspace, project.as_ref().map(|p| p.id.as_str()))
        .await?;
    if let Some(c) = chosen.as_deref()
        && deps.runners.get(c).is_none()
    {
        return Err(OneError::NotConfigured(format!(
            "runner-unprovisioned: the `{c}` runner is not set up here"
        )));
    }
    let runner = deps
        .runners
        .select(&[chosen.as_deref(), deps.settings.default_runner.as_deref()])
        .ok_or_else(|| OneError::NotConfigured("no runner is configured here".into()))?;

    let id = spec
        .id
        .clone()
        .filter(|id| {
            id.len() == 26
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        })
        .unwrap_or_else(|| ulid::Ulid::new().to_string().to_lowercase());
    let token = ever_one_auth::tokens::generate();
    let base = deps
        .settings
        .callback_url
        .clone()
        .unwrap_or_else(|| deps.public_url.0.clone());
    let mut env: BTreeMap<String, String> = spec.env.clone();
    // Nothing the caller passes may pose as the agent's variables or the program's identity.
    env.retain(|k, _| {
        !k.starts_with("ONE_RUNNER_") && !k.starts_with(program_env::RESERVED_PREFIX)
    });
    env.insert(agent_env::MODE.into(), "task".into());
    env.insert(agent_env::TOKEN.into(), token.clone());
    env.insert(
        agent_env::CALLBACK.into(),
        format!("{}/v1/tasks/{id}", base.trim_end_matches('/')),
    );
    env.insert(agent_env::COMMAND.into(), spec.command.clone());
    if !spec.argv.is_empty() {
        env.insert(
            agent_env::ARGV.into(),
            serde_json::to_string(&spec.argv).map_err(OneError::internal)?,
        );
    }
    if let Some(dir) = &spec.artifact {
        env.insert(agent_env::ARTIFACT.into(), dir.clone());
    }
    if let Some(p) = &project {
        let (branch, detached) = checkout_of(p, spec.git_ref.as_deref())?;
        env.insert(agent_env::BRANCH.into(), branch);
        if detached {
            env.insert(agent_env::DETACHED.into(), "1".into());
        }
        if let Some(url) = clone_url(deps, p, &spec).await? {
            env.insert(agent_env::CLONE_URL.into(), url);
        }
    }
    if spec.install_deps {
        env.insert(agent_env::INSTALL.into(), "1".into());
    }
    if !spec.push_paths.is_empty() {
        env.insert(agent_env::PUSH_BACK.into(), "1".into());
        env.insert(agent_env::PUSH_PATHS.into(), spec.push_paths.join(" "));
        if let Some(actor) = spec.actor {
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            if let Some(a) = ever_one_auth::accounts::get(&mut conn, actor)
                .await
                .map_err(OneError::from)?
            {
                let name = if a.name.is_empty() {
                    a.email.clone()
                } else {
                    a.name
                };
                env.insert(agent_env::AUTHOR_NAME.into(), name);
                env.insert(agent_env::AUTHOR_EMAIL.into(), a.email);
            }
        }
    }
    // The program's own identity (R109, spec 009), for a task the person it runs as started
    // (never for platform work that is only attributed to them): written last.
    let identity = match (spec.actor, deps.identities.auth_url()) {
        (Some(_), Some(url)) if spec.started_by_actor => {
            let identity_token = ever_one_auth::tokens::job_token();
            env.insert(program_env::AUTH_URL.into(), url);
            env.insert(program_env::AUTH_TOKEN.into(), identity_token.clone());
            Some(identity_token)
        }
        _ => None,
    };
    sqlx::query(
        "INSERT INTO p_tasks.tasks
            (id, workspace_id, project_id, purpose, command, runner, token_hash, payload, created_by,
             identity_hash, scoped)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(&id)
    .bind(spec.workspace.to_string())
    .bind(project.as_ref().map(|p| p.id.as_str()))
    .bind(&spec.purpose)
    .bind(&spec.command)
    .bind(runner.id())
    .bind(ever_one_auth::tokens::hash(&token))
    .bind(&spec.payload)
    .bind(spec.actor.map(|a| a.to_string()))
    .bind(identity.as_deref().map(ever_one_auth::tokens::hash))
    .bind(spec.scoped)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    let job = JobSpec {
        kind: if spec.purpose == "render" {
            "rebake".into()
        } else {
            "task".into()
        },
        job_ref: id.clone(),
        data_repo: project.as_ref().map(|p| ever_one_runner_api::DataRepoRef {
            host: p.provider.clone(),
            owner: p.owner.clone(),
            name: p.repo.clone(),
        }),
        env,
        payload: json!({ "task": id, "purpose": spec.purpose }),
    };
    // A runner that does not run this kind refuses it (055 FR-002), never fakes it.
    match start_checked(&*runner, &job).await {
        Ok(handle) => {
            // Only a task still starting becomes running: one that already reported its result
            // (fast tasks can) stays finished.
            sqlx::query(
                "UPDATE p_tasks.tasks SET job_id = $2,
                     state = CASE WHEN state = 'starting' THEN 'running' ELSE state END
                  WHERE id = $1",
            )
            .bind(&id)
            .bind(&handle.id)
            .execute(&deps.pool)
            .await
            .map_err(pg)?;
        }
        Err(e) => {
            finish(
                deps,
                &id,
                false,
                127,
                "",
                None,
                Some("the runner refused the task"),
            )
            .await?;
            return Err(e);
        }
    }
    Ok(TaskHandle {
        id,
        runner: runner.id().to_owned(),
    })
}

/// Who a task's program runs as, by its identity token (spec 009): the task's actor, in its team,
/// while it is starting or running (a finished, failed or reaped task answers nothing).
struct TaskIdentities {
    pool: PgPool,
    max_minutes: i64,
}

#[async_trait]
impl JobIdentityResolver for TaskIdentities {
    async fn resolve(&self, token_hash: &str) -> Result<Option<JobIdentity>, OneError> {
        let row = sqlx::query(
            "SELECT id, workspace_id, project_id, purpose, created_by, created_at, scoped
               FROM p_tasks.tasks
              WHERE identity_hash = $1 AND state IN ('starting', 'running')
                AND created_by IS NOT NULL",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await
        .map_err(pg)?;
        let Some(row) = row else { return Ok(None) };
        let text = |k: &str| row.try_get::<String, _>(k).map_err(pg);
        let (Ok(workspace), Ok(account)) = (
            text("workspace_id")?.parse::<WorkspaceId>(),
            text("created_by")?.parse::<AccountId>(),
        ) else {
            return Ok(None);
        };
        let created_at: OffsetDateTime = row.try_get("created_at").map_err(pg)?;
        Ok(Some(JobIdentity {
            kind: if text("purpose")? == "render" {
                "rebake"
            } else {
                "task"
            },
            job_ref: text("id")?,
            workspace,
            account,
            project_id: row.try_get("project_id").map_err(pg)?,
            expires_at: Some(
                created_at + time::Duration::minutes(self.max_minutes.clamp(1, 24 * 60)),
            ),
            git: !row.try_get::<bool, _>("scoped").map_err(pg)?,
        }))
    }
}

// ── finishing ───────────────────────────────────────────────────────────────

/// Marks a task finished (once) and publishes `task.finished` with the caller's payload.
#[allow(
    clippy::too_many_arguments,
    reason = "one terminal transition, all its facts"
)]
async fn finish(
    deps: &Deps,
    id: &str,
    ok: bool,
    exit_code: i32,
    output_tail: &str,
    result: Option<&Value>,
    error: Option<&str>,
) -> Result<bool, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let row = sqlx::query(
        "UPDATE p_tasks.tasks
            SET state = CASE WHEN $2 THEN 'done' ELSE 'failed' END, exit_code = $3,
                output_tail = $4, result = $5, error = $6, ended_at = now()
          WHERE id = $1 AND state IN ('starting', 'running')
          RETURNING workspace_id, purpose, payload, artifact_key, runner, project_id,
                    GREATEST(0, EXTRACT(EPOCH FROM ended_at - created_at))::bigint AS seconds",
    )
    .bind(id)
    .bind(ok)
    .bind(exit_code)
    .bind(output_tail)
    .bind(result)
    .bind(error)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Ok(false);
    };
    let workspace: String = row.try_get("workspace_id").map_err(pg)?;
    let purpose: String = row.try_get("purpose").map_err(pg)?;
    let payload: Value = row.try_get("payload").map_err(pg)?;
    let artifact: Option<String> = row.try_get("artifact_key").map_err(pg)?;
    let runner: String = row.try_get("runner").map_err(pg)?;
    let project_id: Option<String> = row.try_get("project_id").map_err(pg)?;
    // Runner time, metered once per task by billing (spec 001 D18).
    let seconds: i64 = row.try_get("seconds").map_err(pg)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("tasks:{workspace}"),
            TASK_FINISHED,
            json!({ "id": id, "purpose": purpose, "payload": payload, "ok": ok,
                    "exit_code": exit_code, "artifact": artifact, "result": result,
                    "error": error, "workspace_id": workspace, "runner": runner,
                    "project_id": project_id, "seconds": seconds }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(true)
}

// ── callbacks (the runner agent, bearer = the task token) ───────────────────

struct Caller {
    workspace: WorkspaceId,
    project_id: Option<String>,
    payload: Value,
}

async fn caller(deps: &Deps, id: &str, headers: &HeaderMap) -> ApiResult<Caller> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(ApiError::unauthenticated)?;
    let row = sqlx::query(
        "SELECT workspace_id, project_id, payload, token_hash, state FROM p_tasks.tasks WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(api)?
    .ok_or_else(ApiError::unauthenticated)?;
    let stored: String = row.try_get("token_hash").map_err(api)?;
    if !ever_one_auth::tokens::constant_time_eq(&stored, &ever_one_auth::tokens::hash(token)) {
        return Err(ApiError::unauthenticated());
    }
    let state: String = row.try_get("state").map_err(api)?;
    if !matches!(state.as_str(), "starting" | "running") {
        return Err(ApiError::conflict("the task has already finished"));
    }
    let workspace: String = row.try_get("workspace_id").map_err(api)?;
    Ok(Caller {
        workspace: workspace
            .parse()
            .map_err(|_| ApiError::from(OneError::internal("bad workspace id")))?,
        project_id: row.try_get("project_id").map_err(api)?,
        payload: row.try_get("payload").map_err(api)?,
    })
}

#[derive(Debug, Deserialize)]
struct LogLine {
    stream: String,
    text: String,
}

#[derive(Debug, Deserialize)]
struct LogBody {
    lines: Vec<LogLine>,
}

async fn log(
    State(deps): State<Deps>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<LogBody>,
) -> ApiResult<StatusCode> {
    let c = caller(&deps, &id, &headers).await?;
    if body.lines.len() > MAX_LINES {
        return Err(ApiError::invalid(format!(
            "at most {MAX_LINES} lines per call"
        )));
    }
    let Some(project_id) = c.project_id else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let project = deps.projects.by_id(&project_id).await?;
    let deployment = c
        .payload
        .get("deployment_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let env = c
        .payload
        .get("env")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let now = OffsetDateTime::now_utc();
    let entries = body
        .lines
        .into_iter()
        .map(|l| LogEntry {
            hosting: ever_one_logs_api::Hosting::default(),
            id: None,
            request_id: String::new(),
            route: String::new(),
            tier: String::new(),
            cache_hit: false,
            provenance: Provenance::default(),
            timestamp: now,
            level: if l.stream == "stderr" {
                Level::Warn
            } else {
                Level::Info
            },
            source: Source::Build,
            deployment_id: deployment.clone(),
            env: env.clone(),
            message: Some(l.text),
            attributes: Some(BTreeMap::from([("task".to_owned(), json!(id))])),
            replay: None,
            degradation: None,
        })
        .collect();
    deps.logs.write(c.workspace, &project, entries).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn artifact(
    State(deps): State<Deps>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let _ = caller(&deps, &id, &headers).await?;
    // One upload per task, and at most two in memory at a time.
    let _permit = deps
        .uploads
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::too_many("artifact uploads are busy; retry shortly"))?;
    let already: Option<String> =
        sqlx::query("SELECT artifact_key FROM p_tasks.tasks WHERE id = $1")
            .bind(&id)
            .fetch_optional(&deps.pool)
            .await
            .map_err(api)?
            .and_then(|r| r.try_get("artifact_key").ok());
    if already.is_some() {
        return Err(ApiError::conflict(
            "this task already uploaded its artifact",
        ));
    }
    if body.len() > MAX_ARTIFACT_BYTES {
        return Err(ApiError::invalid("the artifact is too large"));
    }
    if !body.starts_with(&[0x1f, 0x8b]) {
        return Err(ApiError::invalid("an artifact is a gzip-compressed tar"));
    }
    let store = deps
        .storages
        .pick(crate::MANIFEST.storage, None)
        .ok_or_else(|| ApiError::not_configured("no file storage is configured"))?;
    let key = format!("artifacts/tasks/{id}.tar.gz");
    store.put(&key, Vec::from(body), "application/gzip").await?;
    sqlx::query("UPDATE p_tasks.tasks SET artifact_key = $2 WHERE id = $1")
        .bind(&id)
        .bind(&key)
        .execute(&deps.pool)
        .await
        .map_err(api)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct ResultBody {
    ok: bool,
    exit_code: i32,
    #[serde(default)]
    output_tail: String,
    #[serde(default)]
    json: Option<Value>,
}

async fn result(
    State(deps): State<Deps>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<ResultBody>,
) -> ApiResult<StatusCode> {
    let _ = caller(&deps, &id, &headers).await?;
    // R79: build output is a log body; it is kept only where bodies are.
    let keep = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_LOGS_RETAIN_BODIES")
        .is_ok_and(|v| v == "1");
    let output = if keep { body.output_tail.as_str() } else { "" };
    let tail: String = output
        .chars()
        .rev()
        .take(64 * 1024)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    finish(
        &deps,
        &id,
        body.ok,
        body.exit_code,
        &tail,
        body.json.as_ref(),
        None,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── reading (people) ────────────────────────────────────────────────────────

/// A task as people see it (never its token or environment).
#[derive(Debug, Serialize)]
struct View {
    id: String,
    project_id: Option<String>,
    purpose: String,
    command: String,
    runner: String,
    state: String,
    exit_code: Option<i32>,
    error: Option<String>,
    output_tail: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    ended_at: Option<OffsetDateTime>,
}

fn view(r: &sqlx::postgres::PgRow) -> Result<View, sqlx::Error> {
    Ok(View {
        id: r.try_get("id")?,
        project_id: r.try_get("project_id")?,
        purpose: r.try_get("purpose")?,
        command: r.try_get("command")?,
        runner: r.try_get("runner")?,
        state: r.try_get("state")?,
        exit_code: r.try_get("exit_code")?,
        error: r.try_get("error")?,
        output_tail: r.try_get("output_tail")?,
        created_at: r.try_get("created_at")?,
        ended_at: r.try_get("ended_at")?,
    })
}

const VIEW_COLUMNS: &str = "id, project_id, purpose, command, runner, state, exit_code, error, output_tail, created_at, ended_at";

#[derive(Debug, Deserialize)]
struct ListQuery {
    project: Option<String>,
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Vec<View>>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "tasks:read").await?;
    let project = match q.project.as_deref() {
        Some(slug) => Some(deps.projects.resolve(a.workspace, slug).await?),
        None => None,
    };
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {VIEW_COLUMNS} FROM p_tasks.tasks
          WHERE workspace_id = $1 AND ($2::text IS NULL OR project_id = $2)
          ORDER BY created_at DESC LIMIT 50"
    )))
    .bind(a.workspace.to_string())
    .bind(project.as_ref().map(|p| p.id.as_str()))
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    rows.iter()
        .map(view)
        .collect::<Result<Vec<_>, _>>()
        .map(Json)
        .map_err(api)
}

async fn show(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<View>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "tasks:read").await?;
    let r = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {VIEW_COLUMNS} FROM p_tasks.tasks WHERE id = $1 AND workspace_id = $2"
    )))
    .bind(&id)
    .bind(a.workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(api)?
    .ok_or_else(|| ApiError::not_found("task"))?;
    view(&r).map(Json).map_err(api)
}

// ── the reaper ──────────────────────────────────────────────────────────────

struct Reap(Deps);

#[async_trait]
impl JobHandler for Reap {
    fn kind(&self) -> &'static str {
        REAP_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let rows = sqlx::query(
            "SELECT id, runner, job_id,
                    CASE WHEN state = 'starting' THEN 'the task never started'
                         ELSE 'the task ran too long' END AS why
               FROM p_tasks.tasks
              WHERE (state = 'starting' AND created_at < now() - interval '30 minutes')
                 OR (state = 'running' AND created_at < now() - make_interval(mins => $1::int))",
        )
        .bind(i32::try_from(self.0.settings.max_minutes.clamp(1, 24 * 60)).unwrap_or(60))
        .fetch_all(&self.0.pool)
        .await;
        let rows = match rows {
            Ok(r) => r,
            Err(e) => return JobOutcome::Retry(e.to_string()),
        };
        for r in rows {
            let (Ok(id), Ok(runner), Ok(job), Ok(why)) = (
                r.try_get::<String, _>("id"),
                r.try_get::<String, _>("runner"),
                r.try_get::<Option<String>, _>("job_id"),
                r.try_get::<String, _>("why"),
            ) else {
                continue;
            };
            if let (Some(rn), Some(job)) = (self.0.runners.get(&runner), job) {
                let _ = rn.end(&job, EndedReason::Crashed).await;
            }
            let _ = finish(&self.0, &id, false, 124, "", None, Some(&why)).await;
        }
        JobOutcome::Done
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
impl Plugin for TasksPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Assignees (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Directory]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_tasks",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            runners: r.require::<Runners>(MANIFEST.id)?,
            selection: r.get::<RunnerSelection>().unwrap_or_default(),
            gates: r
                .get::<ever_one_billing_api::BillingGates>()
                .unwrap_or_default(),
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            vcs: r.get::<VcsProviders>().unwrap_or_default(),
            storages: r.get::<Storages>().unwrap_or_default(),
            logs: r.get::<LogSinks>().unwrap_or_default(),
            public_url: r
                .get::<PublicUrl>()
                .unwrap_or_else(|| PublicUrl("http://localhost:8970".into())),
            settings: Arc::new(settings(cx.config())?),
            uploads: Arc::new(tokio::sync::Semaphore::new(2)),
            identities: r.get::<JobIdentities>().unwrap_or_default(),
        };
        r.require::<Tasks>(MANIFEST.id)?
            .install(Arc::new(Service(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        deps.identities.register(Arc::new(TaskIdentities {
            pool: deps.pool.clone(),
            max_minutes: deps.settings.max_minutes,
        }));
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(Reap(d.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![Schedule {
            kind: REAP_JOB,
            every: Duration::from_mins(5),
            payload: json!({}),
        }]
    }
}

impl HttpSurface for TasksPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(list))
            .route("/{id}", get(show))
            .route("/{id}/log", post(log))
            .route(
                "/{id}/artifact",
                post(artifact).layer(DefaultBodyLimit::max(MAX_ARTIFACT_BYTES)),
            )
            .route("/{id}/result", post(result))
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "tasks:",
            access: TopicAccess::Workspace {
                permission: "tasks:read",
            },
        }]
    }
    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[(
            "task.finished",
            &["id", "purpose", "ok", "exit_code", "error"],
        )]
    }
}

/// What the runner fetches for a ref, and whether it is checked out detached: a branch is
/// tracked and pushed back to; a tag, a pull or merge request or a commit is not. A ref git would
/// refuse (or read as an option, like `-x`) is refused here.
fn checkout_of(project: &ProjectRef, git_ref: Option<&str>) -> Result<(String, bool), OneError> {
    let Some(raw) = git_ref else {
        return Ok((project.branch.clone(), false));
    };
    let parsed = PreviewRef::parse(raw).ok_or_else(|| OneError::invalid("invalid ref"))?;
    let fetch = match (&parsed, project.provider.as_str()) {
        (PreviewRef::Pull(n), "gitlab") => format!("refs/merge-requests/{n}/head"),
        _ => parsed.checkout_ref(),
    };
    Ok((fetch, !parsed.is_branch()))
}
