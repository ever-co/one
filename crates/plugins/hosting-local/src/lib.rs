//! `hosting-local` — sites served from this machine (self-host and development; spec 001 D16's
//! "BYO" at its simplest). Deploy target `local`.
//!
//! - **Deploy** = a runner task (`tasks`) that runs the framework build (`0 build --json --target
//!   <env>` by default) in the project's checkout and uploads `ever.output/` as an immutable
//!   render. When the task finishes, the render is recorded, the environment points at it, and the
//!   deployment is `ready` at `http://<project>[-<env>].<zone>:<port>`.
//! - **Serve**: a Host-routed reverse proxy on its own listener (`bind`, default
//!   `127.0.0.1:8971`). The first request for a site extracts its render and starts it
//!   (`node server/index.mjs` by default, `PORT` given), with only the env its `ever.yml`
//!   declares from secrets (R81). Its output becomes `runtime` log records.
//! - **Promote / rollback** re-point the environment at another render: the running process is
//!   swapped on the next request, never rebuilt (R76).
//!
//! Opt-in: `{"enabled": true}` (or `ONE_HOSTING_LOCAL=1`). Sites run in the process that serves
//! HTTP, so use `ever-one serve --with-worker` on a single machine.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod meter;
mod proxy;
mod sites;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use ever_one_core::{Event, OneError};
use ever_one_db::{DbError, PgPool};
use ever_one_deploy_api::{
    Accepted, DeployRequest, DeployStatus, DeployTarget, DeployTargets, DeployUpdate,
    DeploymentReports, ENVIRONMENTS, HostRequest, PreviewRef, RuntimeDirectory, RuntimeEndpoint,
    Runtimes, SiteAlias, site_host,
};
use ever_one_http_api::HttpSurface;
use ever_one_logs_api::LogSinks;
use ever_one_plugin_api::{
    Capability, EventConsumer, Migration, MigrationSet, Plugin, PluginContext, PluginError,
    PluginId, PluginManifest, PluginResult, Registrar, Registration,
};
use ever_one_project_registry_api::{ConfigFile, ProjectDirectory, ProjectRef};
use ever_one_runner_api::{TASK_FINISHED, TaskSpec, Tasks};
use ever_one_secrets_api::SecretsDirectory;
use ever_one_storage_api::Storages;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::sites::Sites;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("hosting-local"),
    name: "Local hosting",
    version: "0.1.0",
    description: "Sites served from this machine: render builds as runner tasks, a Host-routed proxy.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Storage,
        Capability::SecretsRead,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &[
        "ONE_HOSTING_LOCAL",
        "PATH",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "TEMP",
        "TMP",
        "LANG",
    ],
    storage: &["artifacts/tasks/"],
};

/// Candidate hosts tried for one site before giving up (spec 012, R151): the readable form, then
/// distinct hashes.
const HOST_ATTEMPTS: u32 = 5;

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_170_000,
        name: "sites",
        sql: include_str!("../migrations/20261021170000_sites.sql"),
    },
    Migration {
        version: 20_261_022_120_000,
        name: "hosts",
        sql: include_str!("../migrations/20261022120000_hosts.sql"),
    },
    Migration {
        version: 20_261_022_230_000,
        name: "metering",
        sql: include_str!("../migrations/20261022230000_metering.sql"),
    },
    Migration {
        version: 20_261_023_300_000,
        name: "metering_backfill",
        sql: include_str!("../migrations/20261023300000_metering_backfill.sql"),
    },
    Migration {
        version: 20_261_028_100_100,
        name: "preview_refs",
        sql: include_str!("../migrations/20261028100100_preview_refs.sql"),
    },
    Migration {
        version: 20_261_029_100_100,
        name: "preview_ref_keys",
        sql: include_str!("../migrations/20261029100100_preview_ref_keys.sql"),
    },
];

/// The task purpose this plugin starts and consumes.
const PURPOSE: &str = "render";
/// This target's id.
const TARGET: &str = "local";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Settings {
    enabled: bool,
    /// Where the proxy listens (`127.0.0.1:0` picks a free port).
    pub(crate) bind: String,
    /// The zone sites are named under (`<project>.<zone>`); `localhost` resolves to loopback.
    pub(crate) zone: String,
    /// The build, `{env}` replaced by the environment.
    build_command: String,
    /// What the build leaves behind (uploaded as the render).
    artifact_dir: String,
    /// Install the project's dependencies (lockfile first, scripts off) before the build: `0`
    /// finds a project's plugins in `node_modules`, which a fresh checkout does not have.
    install_deps: bool,
    /// How a render starts, run inside the extracted render (`PORT` given).
    pub(crate) run_command: String,
    /// Where renders are extracted.
    pub(crate) data_dir: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1:8971".into(),
            zone: "localhost".into(),
            build_command: "0 build --json --target {env}".into(),
            artifact_dir: "ever.output".into(),
            install_deps: true,
            run_command: "node server/index.mjs".into(),
            data_dir: std::env::temp_dir()
                .join("ever-one-sites")
                .to_string_lossy()
                .into_owned(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) projects: ProjectDirectory,
    pub(crate) storages: Storages,
    pub(crate) secrets: SecretsDirectory,
    pub(crate) logs: LogSinks,
    tasks: Tasks,
    reports: DeploymentReports,
    pub(crate) settings: Arc<Settings>,
    pub(crate) sites: Sites,
}

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

impl Deps {
    /// The public URL of a host (`http://<host>:<port>`).
    pub(crate) fn url_for(&self, host: &str) -> String {
        match self.sites.port() {
            Some(80) | None => format!("http://{host}"),
            Some(port) => format!("http://{host}:{port}"),
        }
    }

    /// The host reserved for a project environment or preview ref, reserving one on first use: the
    /// preferred `<project>[-<env>|-<ref>].<zone>`, or a stable suffixed one when another site
    /// already holds it.
    pub(crate) async fn host_for(
        &self,
        project: &ProjectRef,
        alias: &SiteAlias,
    ) -> Result<String, OneError> {
        let (env, ref_key) = (alias.environment.as_str(), alias.ref_key());
        if let Some(h) = self.reserved_host(&project.id, env, &ref_key).await? {
            return Ok(h);
        }
        // A ref never takes an environment's host: the built-in ones, and the project's own.
        let mut envs: Vec<String> = ENVIRONMENTS.iter().map(|e| (*e).to_owned()).collect();
        if alias.preview.is_some() {
            envs.extend(
                sqlx::query(
                    "SELECT env FROM p_hosting_local.hosts WHERE project_id = $1 AND ref_key = ''",
                )
                .bind(&project.id)
                .fetch_all(&self.pool)
                .await
                .map_err(pg)?
                .iter()
                .filter_map(|r| r.try_get("env").ok()),
            );
        }
        let env_names: Vec<&str> = envs.iter().map(String::as_str).collect();
        for attempt in 0..HOST_ATTEMPTS {
            let host = site_host(&HostRequest {
                slug: &project.slug,
                project_id: &project.id,
                alias,
                zone: &self.settings.zone,
                prefix: "",
                env_names: &env_names,
                attempt,
            });
            let taken = sqlx::query(
                "INSERT INTO p_hosting_local.hosts (project_id, env, ref_key, host) VALUES ($1, $2, $3, $4)
                 ON CONFLICT DO NOTHING",
            )
            .bind(&project.id)
            .bind(env)
            .bind(&ref_key)
            .bind(&host)
            .execute(&self.pool)
            .await
            .map_err(pg)?
            .rows_affected();
            if taken == 1 {
                return Ok(host);
            }
            if let Some(h) = self.reserved_host(&project.id, env, &ref_key).await? {
                return Ok(h);
            }
        }
        Err(OneError::Conflict("no free host for this site".into()))
    }

    pub(crate) async fn reserved_host(
        &self,
        project_id: &str,
        env: &str,
        ref_key: &str,
    ) -> Result<Option<String>, OneError> {
        sqlx::query(
            "SELECT host FROM p_hosting_local.hosts WHERE project_id = $1 AND env = $2 AND ref_key = $3",
        )
        .bind(project_id)
        .bind(env)
        .bind(ref_key)
        .fetch_optional(&self.pool)
            .await
            .map_err(pg)?
            .map(|r| r.try_get::<String, _>("host"))
            .transpose()
            .map_err(pg)
    }
}

/// The deploy target.
struct Target(Deps);

/// `NAME: "secret:X"` entries a project's `ever.yml` declares for `env` (`env:` and
/// `environments.<env>.env:`).
fn declared(config: &Value, env: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for map in [
        config.get("env"),
        config
            .get("environments")
            .and_then(|e| e.get(env))
            .and_then(|d| d.get("env")),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_object)
    {
        for (var, handle) in map {
            if let Some(secret) = handle.as_str().and_then(|h| h.strip_prefix("secret:"))
                && ever_one_secrets_api::valid_secret_name(var)
            {
                out.insert(var.clone(), secret.to_owned());
            }
        }
    }
    out
}

#[async_trait]
impl DeployTarget for Target {
    fn id(&self) -> &'static str {
        TARGET
    }

    fn can_repoint(&self) -> bool {
        true
    }

    async fn deploy(&self, request: &DeployRequest) -> Result<Accepted, OneError> {
        let deps = &self.0;
        // The env the site will get: read now, as the person (their access to the data repo).
        let env_names = match request.actor {
            Some(actor) => deps
                .projects
                .read_config(
                    request.project.workspace,
                    Some(&request.project),
                    ConfigFile::ProjectConfig,
                    actor,
                )
                .await
                .ok()
                .flatten()
                .map(|c| declared(&c, &request.environment))
                .unwrap_or_default(),
            None => BTreeMap::new(),
        };
        let handle = deps
            .tasks
            .start(TaskSpec {
                id: None,
                purpose: PURPOSE.into(),
                workspace: request.project.workspace,
                project_id: Some(request.project.id.clone()),
                actor: request.actor,
                started_by_actor: request.started_by_actor,
                scoped: request.scoped,
                command: deps.settings.build_command.replace(
                    "{env}",
                    ever_one_deploy_api::build_target(&request.environment),
                ),
                argv: Vec::new(),
                git_ref: request.git_ref.clone(),
                artifact: Some(deps.settings.artifact_dir.clone()),
                push_paths: Vec::new(),
                install_deps: deps.settings.install_deps,
                env: BTreeMap::new(),
                payload: json!({
                    "target": TARGET,
                    "deployment_id": request.deployment_id,
                    "project_id": request.project.id,
                    "env": request.environment,
                    "ref_key": request.preview.as_ref().map(PreviewRef::key).unwrap_or_default(),
                    "env_names": env_names,
                }),
            })
            .await?;
        deps.reports
            .report(
                &request.deployment_id,
                DeployUpdate {
                    status: Some(DeployStatus::Building),
                    ..DeployUpdate::default()
                },
            )
            .await?;
        Ok(Accepted {
            job: Some(handle.id),
        })
    }

    async fn repoint(
        &self,
        project: &ProjectRef,
        alias: &SiteAlias,
        render_id: &str,
    ) -> Result<Option<String>, OneError> {
        let deps = &self.0;
        let host = deps.host_for(project, alias).await?;
        let updated = sqlx::query(
            "INSERT INTO p_hosting_local.sites
                 (project_id, env, ref_key, workspace_id, host, render_id, updated_at)
             SELECT $1, $2, $6, $3, $4, render_id, now() FROM p_hosting_local.renders
              WHERE render_id = $5 AND project_id = $1
             ON CONFLICT (project_id, env, ref_key) DO UPDATE
               SET render_id = EXCLUDED.render_id, updated_at = now(), last_deployed_at = now()",
        )
        .bind(&project.id)
        .bind(&alias.environment)
        .bind(project.workspace.to_string())
        .bind(&host)
        .bind(render_id)
        .bind(alias.ref_key())
        .execute(&deps.pool)
        .await
        .map_err(pg)?
        .rows_affected();
        if updated == 0 {
            return Err(OneError::invalid(
                "unsupported: that render was not built by this target",
            ));
        }
        Ok(Some(deps.url_for(&host)))
    }

    async fn cancel(&self, _deployment_id: &str, job: Option<&str>) -> Result<(), OneError> {
        match job {
            Some(task) => self.0.tasks.cancel(task).await,
            None => Ok(()),
        }
    }
}

/// Where a project's runtime answers (for `surfaces` and `renderer-zero`): the site is started
/// on demand, like a first visitor would.
struct Directory(Deps);

#[async_trait]
impl RuntimeDirectory for Directory {
    async fn endpoint(
        &self,
        project: &ProjectRef,
        environment: &str,
    ) -> Result<Option<RuntimeEndpoint>, OneError> {
        let Some(host) = self.0.reserved_host(&project.id, environment, "").await? else {
            return Ok(None);
        };
        if self.0.sites.ensure(&self.0, &host).await?.is_none() {
            return Ok(None);
        }
        Ok(self
            .0
            .sites
            .tokens(&host)
            .await
            .map(|(port, revalidate, ui)| RuntimeEndpoint {
                base_url: format!("http://127.0.0.1:{port}"),
                ui_token: ui,
                revalidate_token: Some(revalidate),
            }))
    }
}

/// Finished render builds: record the immutable render and report the deployment ready.
struct Renders(Deps);

#[async_trait]
impl EventConsumer for Renders {
    fn name(&self) -> &'static str {
        "hosting-local.renders"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == TASK_FINISHED
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let d = &event.data;
        if d.get("purpose").and_then(Value::as_str) != Some(PURPOSE)
            || d["payload"].get("target").and_then(Value::as_str) != Some(TARGET)
        {
            return Ok(());
        }
        let p = &d["payload"];
        let (Some(deployment), Some(project_id), Some(env), Some(task)) = (
            p.get("deployment_id").and_then(Value::as_str),
            p.get("project_id").and_then(Value::as_str),
            p.get("env").and_then(Value::as_str),
            d.get("id").and_then(Value::as_str),
        ) else {
            return Ok(());
        };
        let ref_key = p.get("ref_key").and_then(Value::as_str).unwrap_or_default();
        let alias = SiteAlias {
            environment: env.to_owned(),
            preview: PreviewRef::from_key(ref_key),
        };
        let artifact = d.get("artifact").and_then(Value::as_str);
        let ok = d.get("ok").and_then(Value::as_bool) == Some(true);
        let deps = &self.0;
        // A ref key this version cannot read never serves under the environment's host instead.
        let (true, Some(artifact), true) = (ok, artifact, alias.ref_key() == ref_key) else {
            deps.reports
                .report(
                    deployment,
                    DeployUpdate {
                        status: Some(DeployStatus::Error),
                        pending_reason: Some(
                            if ok {
                                "upload-failed"
                            } else {
                                "publish-failed"
                            }
                            .into(),
                        ),
                        ..DeployUpdate::default()
                    },
                )
                .await?;
            return Ok(());
        };
        let Ok(project) = deps.projects.by_id(project_id).await else {
            return Ok(());
        };
        let render = format!("rnd_{task}");
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        sqlx::query(
            "INSERT INTO p_hosting_local.renders
                (render_id, project_id, env, ref_key, artifact_key, deployment_id, env_names)
             VALUES ($1, $2, $3, $7, $4, $5, $6) ON CONFLICT (render_id) DO NOTHING",
        )
        .bind(&render)
        .bind(project_id)
        .bind(env)
        .bind(artifact)
        .bind(deployment)
        .bind(p.get("env_names").cloned().unwrap_or_else(|| json!({})))
        .bind(ref_key)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        tx.commit().await.map_err(pg)?;
        // Ready, at the environment's (or ref's) URL; going live (the re-point) is `deployments`'
        // call.
        let host = deps.host_for(&project, &alias).await?;
        let commit = d
            .get("result")
            .and_then(|r| r.get("commit"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        deps.reports
            .report(
                deployment,
                DeployUpdate {
                    status: Some(DeployStatus::Ready),
                    commit,
                    render_id: Some(render),
                    url: Some(deps.url_for(&host)),
                    pending_reason: None,
                },
            )
            .await?;
        Ok(())
    }
}

/// The plugin.
#[derive(Default)]
pub struct LocalHostingPlugin {
    deps: OnceLock<Option<Deps>>,
}

impl LocalHostingPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

#[async_trait]
impl Plugin for LocalHostingPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_hosting_local",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s = settings(cx.config())?;
        if !s.enabled
            && !ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_HOSTING_LOCAL")
                .is_ok_and(|v| v == "1")
        {
            let _ = self.deps.set(None);
            return Ok(());
        }
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            storages: r.require::<Storages>(MANIFEST.id)?,
            secrets: r.get::<SecretsDirectory>().unwrap_or_default(),
            logs: r.get::<LogSinks>().unwrap_or_default(),
            tasks: r.require::<Tasks>(MANIFEST.id)?,
            reports: r.require::<DeploymentReports>(MANIFEST.id)?,
            settings: Arc::new(s),
            sites: Sites::default(),
        };
        proxy::listen(deps.clone())
            .await
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        r.require::<DeployTargets>(MANIFEST.id)?
            .register(Arc::new(Target(deps.clone())));
        if let Some(runtimes) = r.get::<Runtimes>() {
            runtimes.install(Arc::new(Directory(deps.clone())));
        }
        let _ = self.deps.set(Some(deps));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    async fn stop(&self) -> PluginResult<()> {
        if let Some(Some(d)) = self.deps.get() {
            d.sites.stop_all().await;
        }
        Ok(())
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        match self.deps.get() {
            Some(Some(d)) => vec![Arc::new(Renders(d.clone())) as Arc<dyn EventConsumer>],
            _ => Vec::new(),
        }
    }

    fn job_handlers(&self) -> Vec<Arc<dyn ever_one_plugin_api::JobHandler>> {
        match self.deps.get() {
            Some(Some(d)) => {
                vec![Arc::new(meter::Meter(d.pool.clone()))
                    as Arc<dyn ever_one_plugin_api::JobHandler>]
            }
            _ => Vec::new(),
        }
    }

    /// The meter's schedule, only when its handler runs (`job_handlers`): a dormant
    /// plugin's schedule enqueued a job every 5 minutes that no worker claimed.
    fn schedules(&self) -> Vec<ever_one_plugin_api::Schedule> {
        match self.deps.get() {
            Some(Some(_)) => vec![ever_one_plugin_api::Schedule {
                kind: meter::JOB,
                every: std::time::Duration::from_secs(300),
                payload: json!({}),
            }],
            _ => Vec::new(),
        }
    }
}

async fn status(State(deps): State<Deps>, signed_in: ever_one_http_api::SignedIn) -> Json<Value> {
    let _ = signed_in;
    Json(json!({
        "proxy": deps.sites.port().map(|p| format!("http://127.0.0.1:{p}")),
        "zone": deps.settings.zone,
    }))
}

impl HttpSurface for LocalHostingPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(Some(deps)) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new().route("/status", get(status)).with_state(deps)
    }
}

/// Reads the render row a site points at.
pub(crate) async fn active(
    pool: &PgPool,
    host: &str,
) -> Result<Option<(String, String, String, String, Value)>, OneError> {
    let row = sqlx::query(
        "SELECT s.project_id, s.env, s.render_id, r.artifact_key, r.env_names
           FROM p_hosting_local.sites s
           JOIN p_hosting_local.renders r ON r.render_id = s.render_id
          WHERE s.host = $1",
    )
    .bind(host)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    row.map(|r| {
        Ok((
            r.try_get("project_id").map_err(pg)?,
            r.try_get("env").map_err(pg)?,
            r.try_get("render_id").map_err(pg)?,
            r.try_get("artifact_key").map_err(pg)?,
            r.try_get("env_names").map_err(pg)?,
        ))
    })
    .transpose()
}

#[cfg(test)]
mod tests {
    use ever_one_plugin_api::Plugin as _;

    /// Dormant (not started, or started without being enabled), the plugin schedules nothing, as
    /// it handles nothing: a meter schedule would enqueue a job every 5 minutes that no worker
    /// claims.
    #[test]
    fn a_dormant_plugin_schedules_nothing() {
        let unstarted = super::LocalHostingPlugin::new();
        assert!(unstarted.schedules().is_empty());
        assert!(unstarted.job_handlers().is_empty());
        let off = super::LocalHostingPlugin::new();
        let _ = off.deps.set(None);
        assert!(off.schedules().is_empty());
        assert!(off.job_handlers().is_empty());
    }

    #[test]
    fn what_a_site_inherits_is_declared() {
        assert!(
            crate::sites::PASS_ENV
                .iter()
                .all(|n| super::MANIFEST.env.contains(n))
        );
    }

    use serde_json::json;

    #[test]
    fn declared_env_comes_from_ever_yml() {
        let config = json!({
            "env": { "API": "secret:API_KEY", "PLAIN": "env:X", "lower": "secret:Y" },
            "environments": { "production": { "env": { "DB": "secret:DATABASE_URL" } } }
        });
        let prod = super::declared(&config, "production");
        assert_eq!(prod.get("API").map(String::as_str), Some("API_KEY"));
        assert_eq!(prod.get("DB").map(String::as_str), Some("DATABASE_URL"));
        assert!(!prod.contains_key("PLAIN"));
        assert!(!prod.contains_key("lower"));
        assert!(!super::declared(&config, "preview").contains_key("DB"));
    }
}
