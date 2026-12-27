//! `hosting` — Ever-hosted sites on Kubernetes (spec 001 D16, D17; plan §3.10). Deploy target
//! `ever`.
//!
//! - **Deploy** = a runner task that runs the framework build and uploads `ever.output/` as an
//!   immutable render (like `hosting-local`).
//! - **Serve**: per project environment, a Secret (the site's env: its declared secrets, its
//!   revalidate and UI tokens, a signed URL of its render), a Deployment running `ever-one site`
//!   (fetch → unpack → run; non-root, read-only root, no service-account token), a Service and an
//!   Ingress for `one-<project>[-<env>].ever.app` plus the custom domains attached to it (wildcard
//!   TLS for the zone, cert-manager for custom domains). Objects are written with server-side
//!   apply, so a re-apply is idempotent.
//! - **Promote / rollback** re-point the environment at another render: the pod template's
//!   render annotation changes and the site rolls over — never a rebuild (R76).
//! - Render bundles are served to sites at `GET /v1/hosting/renders/<id>?exp=&sig=` (HMAC-signed
//!   with `ONE_HOSTING_URL_KEY`, or the variable `url_key_env` names; bound to the render and an
//!   expiry).
//!
//! Dormant outside a cluster unless `api_server` is configured (tests use a fake API server).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod manifests;
mod meter;
mod previews;
mod removed;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ever_one_core::{Event, OneError};
use ever_one_db::{DbError, PgPool};
use ever_one_deploy_api::{
    Accepted, DeployRequest, DeployStatus, DeployTarget, DeployTargets, DeployUpdate,
    DeploymentReports, ENVIRONMENTS, HostRequest, PreviewRef, RuntimeDirectory, RuntimeEndpoint,
    Runtimes, SiteAlias, site_host,
};
use ever_one_http_api::{HttpSurface, PublicUrl};
use ever_one_k8s_apply::Client as Kube;
#[cfg(test)]
use ever_one_k8s_apply::connect::cluster_ca;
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
use time::OffsetDateTime;

use crate::manifests::{Site, site_name};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("hosting"),
    name: "Ever One hosting",
    version: "0.1.0",
    description: "Sites hosted on Kubernetes at one-<project>.ever.app and attached domains.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::HttpOutbound,
        Capability::Storage,
        Capability::SecretsRead,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
    ],
    permissions: &[],
    outbound_hosts: &["kubernetes.default.svc"],
    env: &[
        "ONE_K8S_TOKEN",
        "ONE_K8S_CA_CERT",
        "KUBERNETES_SERVICE_HOST",
        "KUBERNETES_SERVICE_PORT",
        "ONE_HOSTING_URL_KEY",
    ],
    storage: &["artifacts/tasks/"],
};

/// Candidate hosts tried for one site before giving up (spec 012, R151): the readable form, then
/// distinct hashes.
const HOST_ATTEMPTS: u32 = 5;

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_200_000,
        name: "sites",
        sql: include_str!("../migrations/20261021200000_sites.sql"),
    },
    Migration {
        version: 20_261_022_130_000,
        name: "hosts_domains",
        sql: include_str!("../migrations/20261022130000_hosts_domains.sql"),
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
        version: 20_261_028_100_000,
        name: "preview_refs",
        sql: include_str!("../migrations/20261028100000_preview_refs.sql"),
    },
    Migration {
        version: 20_261_029_100_000,
        name: "preview_ref_keys",
        sql: include_str!("../migrations/20261029100000_preview_ref_keys.sql"),
    },
    Migration {
        version: 20_261_030_200_000,
        name: "domain_order",
        sql: include_str!("../migrations/20261030200000_domain_order.sql"),
    },
    Migration {
        version: 20_261_031_200_000,
        name: "site_logs_token",
        sql: include_str!("../migrations/20261031200000_site_logs_token.sql"),
    },
    Migration {
        version: 20_261_031_300_000,
        name: "site_removing",
        sql: include_str!("../migrations/20261031300000_site_removing.sql"),
    },
];

const PURPOSE: &str = "render";
const TARGET: &str = "ever";
/// How long a render URL stays valid (renders are immutable; the key can be rotated).
const URL_TTL: Duration = Duration::from_hours(24 * 365);

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    namespace: String,
    image: String,
    zone: String,
    /// The label prefix of every host this installation gives a site
    /// ([`ever_one_deploy_api::valid_zone_prefix`]): `one-` in production, `one-dev-` /
    /// `one-stage-` on One's own dev and stage, which share the zone `ever.app` with it and with
    /// Ever Works' managed Apps (`one-dev-<project>.ever.app`). Unset: `one-` on `ever.app`,
    /// empty on any other zone ([`ever_one_deploy_api::default_host_prefix`]).
    host_prefix: Option<String>,
    ingress_class: Option<String>,
    tls_secret: Option<String>,
    cluster_issuer: Option<String>,
    cpu: Option<String>,
    memory: Option<String>,
    build_command: String,
    artifact_dir: String,
    /// Install the project's dependencies (lockfile first, scripts off) before the build: `0`
    /// finds a project's plugins in `node_modules`, which a fresh checkout does not have.
    install_deps: bool,
    /// API server override (outside a cluster); the token then comes from `ONE_K8S_TOKEN`, and a
    /// cluster CA the public roots don't cover from `ONE_K8S_CA_CERT` (PEM).
    api_server: Option<String>,
    /// Where sites fetch their render (default: the public URL).
    render_base_url: Option<String>,
    /// Where a site's runtime posts its logs (default: the render base's `/v1/logs/ingest`). In a
    /// cluster, the platform's internal service URL keeps log traffic off the edge.
    logs_ingest_url: Option<String>,
    /// The namespace of the ingress controller (the only source of traffic into sites).
    ingress_namespace: String,
    /// CIDRs sites may reach besides the public internet (e.g. the platform's in-cluster service).
    egress_allow: Vec<String>,
    /// A per-ref preview's site is removed this many days after its last deploy (its host stays
    /// reserved, so deploying the ref again brings back the same URL).
    preview_ttl_days: u32,
    /// The variable holding the key render URLs are signed with (32+ chars); without it the plugin
    /// stays dormant.
    url_key_env: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            namespace: "ever-one-sites".into(),
            image: "ghcr.io/ever-co/ever-one-runner:latest".into(),
            zone: ever_one_deploy_api::SHARED_ZONE.into(),
            host_prefix: None,
            ingress_class: None,
            tls_secret: None,
            cluster_issuer: None,
            cpu: Some("500m".into()),
            memory: Some("512Mi".into()),
            build_command: "0 build --json --target {env}".into(),
            artifact_dir: "ever.output".into(),
            install_deps: true,
            api_server: None,
            render_base_url: None,
            logs_ingest_url: None,
            ingress_namespace: "kube-system".into(),
            egress_allow: Vec::new(),
            preview_ttl_days: 7,
            url_key_env: "ONE_HOSTING_URL_KEY".into(),
        }
    }
}

impl Settings {
    /// The installation's label prefix: the configured one, or the zone's default.
    fn prefix(&self) -> &str {
        self.host_prefix
            .as_deref()
            .unwrap_or_else(|| ever_one_deploy_api::default_host_prefix(&self.zone))
    }
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    projects: ProjectDirectory,
    storages: Storages,
    secrets: SecretsDirectory,
    tasks: Tasks,
    reports: DeploymentReports,
    kube: Kube,
    url_key: Arc<Vec<u8>>,
    render_base: String,
    settings: Arc<Settings>,
    /// Render bundles held in memory at once.
    bundles: Arc<tokio::sync::Semaphore>,
    /// Seals the site tokens at rest (security walkthrough T8).
    sealer: Arc<ever_one_crypto::Sealer>,
    /// Mints each site's log-ingest token (empty when no logs plugin is in the build).
    logs: LogSinks,
}

/// The associated data a site token is sealed under: one project, one environment (or preview
/// ref of it), one purpose. An environment's is what it always was; a ref's appends its key, which
/// always holds a `:` an environment name cannot, so no two sites share one.
fn token_aad(project: &str, env: &str, ref_key: &str, which: &str) -> String {
    format!("hosting:{project}:{env}{ref_key}:{which}")
}

impl Deps {
    fn seal_token(
        &self,
        project: &str,
        alias: &SiteAlias,
        which: &str,
        plain: &str,
    ) -> Result<String, OneError> {
        self.sealer
            .seal_str(
                plain,
                &token_aad(project, &alias.environment, &alias.ref_key(), which),
            )
            .map_err(OneError::internal)
    }

    /// Where a site's runtime posts its logs.
    fn logs_url(&self) -> String {
        self.settings
            .logs_ingest_url
            .clone()
            .unwrap_or_else(|| format!("{}/v1/logs/ingest", self.render_base.trim_end_matches('/')))
    }

    /// The site's log-ingest token, best effort: `None` (logged) when it cannot be had, and when no
    /// logs plugin is in the build.
    async fn logs_token(
        &self,
        project: &ProjectRef,
        alias: &SiteAlias,
        stored: Option<String>,
    ) -> Option<String> {
        match self.try_logs_token(project, alias, stored).await {
            Ok(token) => token,
            Err(e) => {
                tracing::warn!(error = %e, project = %project.slug, "hosting: no log shipping for this site");
                None
            }
        }
    }

    /// The stored token when it opens, otherwise a new one minted through the logs plugin that
    /// replaces exactly the value read (a key retired without resealing leaves one that no longer
    /// opens). An apply that loses the race revokes its own token and takes the winner's.
    async fn try_logs_token(
        &self,
        project: &ProjectRef,
        alias: &SiteAlias,
        stored: Option<String>,
    ) -> Result<Option<String>, OneError> {
        if let Some(stored) = stored.as_deref().filter(|s| !s.is_empty()) {
            let plain = self.open_token(&project.id, alias, "logs", stored);
            if !plain.is_empty() {
                return Ok(Some(plain));
            }
        }
        let Some(token) = self.logs.ingest_token(project, &alias.environment).await? else {
            return Ok(None);
        };
        let replaced = sqlx::query(
            "UPDATE p_hosting.sites SET logs_token = $4
              WHERE project_id = $1 AND env = $2 AND ref_key = $3
                AND logs_token IS NOT DISTINCT FROM $5",
        )
        .bind(&project.id)
        .bind(&alias.environment)
        .bind(alias.ref_key())
        .bind(self.seal_token(&project.id, alias, "logs", &token)?)
        .bind(&stored)
        .execute(&self.pool)
        .await
        .map_err(pg)?
        .rows_affected()
            == 1;
        if replaced {
            return Ok(Some(token));
        }
        self.logs.revoke_ingest_token(&token).await?;
        let current: Option<String> = sqlx::query_scalar(
            "SELECT logs_token FROM p_hosting.sites
              WHERE project_id = $1 AND env = $2 AND ref_key = $3",
        )
        .bind(&project.id)
        .bind(&alias.environment)
        .bind(alias.ref_key())
        .fetch_optional(&self.pool)
        .await
        .map_err(pg)?
        .flatten();
        Ok(current
            .map(|c| self.open_token(&project.id, alias, "logs", &c))
            .filter(|t| !t.is_empty()))
    }

    /// A stored site token in the clear. Rows written before sealing hold the bare 48-hex token,
    /// which is used as it is (and sealed by `ever-one reseal`).
    fn open_token(&self, project: &str, alias: &SiteAlias, which: &str, stored: &str) -> String {
        match self.sealer.open_str(
            stored,
            &token_aad(project, &alias.environment, &alias.ref_key(), which),
        ) {
            Ok(plain) => plain,
            Err(_) if stored.len() == 48 && stored.bytes().all(|b| b.is_ascii_hexdigit()) => {
                stored.to_owned()
            }
            Err(_) => String::new(),
        }
    }
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

fn token() -> String {
    let bytes: [u8; 24] = rand::random();
    hex::encode(bytes)
}

impl Deps {
    /// The host reserved for a project environment or preview ref (reserving one on first use):
    /// the preferred `<project>[-<env>|-<ref>].<zone>`, or a stable suffixed one when another site
    /// already holds it.
    async fn host(&self, project: &ProjectRef, alias: &SiteAlias) -> Result<String, OneError> {
        let (env, ref_key) = (alias.environment.as_str(), alias.ref_key());
        let reserved = || async {
            sqlx::query(
                "SELECT host FROM p_hosting.hosts WHERE project_id = $1 AND env = $2 AND ref_key = $3",
            )
            .bind(&project.id)
            .bind(env)
            .bind(&ref_key)
            .fetch_optional(&self.pool)
                .await
                .map_err(pg)?
            .map(|r| r.try_get::<String, _>("host"))
            .transpose()
            .map_err(pg)
        };
        if let Some(h) = reserved().await? {
            return Ok(h);
        }
        // A ref never takes an environment's host: the built-in ones, and the project's own.
        let mut envs: Vec<String> = ENVIRONMENTS.iter().map(|e| (*e).to_owned()).collect();
        if alias.preview.is_some() {
            envs.extend(
                sqlx::query(
                    "SELECT env FROM p_hosting.hosts WHERE project_id = $1 AND ref_key = ''",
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
                prefix: self.settings.prefix(),
                env_names: &env_names,
                attempt,
            });
            let taken = sqlx::query(
                "INSERT INTO p_hosting.hosts (project_id, env, ref_key, host) VALUES ($1, $2, $3, $4)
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
            if let Some(h) = reserved().await? {
                return Ok(h);
            }
        }
        Err(OneError::Conflict("no free host for this site".into()))
    }

    fn sign(&self, render: &str, exp: i64) -> String {
        ever_one_crypto::hmac_sha256_hex(&self.url_key, format!("{render}|{exp}").as_bytes())
    }

    fn render_url(&self, render: &str) -> String {
        let exp = (OffsetDateTime::now_utc() + URL_TTL).unix_timestamp();
        format!(
            "{}/v1/hosting/renders/{render}?exp={exp}&sig={}",
            self.render_base.trim_end_matches('/'),
            self.sign(render, exp)
        )
    }

    /// Writes (or rewrites) every object of a project environment, or preview ref, from the
    /// database.
    #[allow(
        clippy::too_many_lines,
        reason = "one site, five objects, written in order"
    )]
    async fn apply_site(&self, project: &ProjectRef, alias: &SiteAlias) -> Result<(), OneError> {
        let (env, ref_key) = (alias.environment.as_str(), alias.ref_key());
        let row = sqlx::query(
            "SELECT s.render_id, s.revalidate_token, s.ui_token, s.logs_token, r.env_names
               FROM p_hosting.sites s JOIN p_hosting.renders r ON r.render_id = s.render_id
              WHERE s.project_id = $1 AND s.env = $2 AND s.ref_key = $3
                AND s.removing_at IS NULL",
        )
        .bind(&project.id)
        .bind(env)
        .bind(&ref_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(pg)?
        .ok_or_else(|| OneError::not_found("site"))?;
        let render: String = row.try_get("render_id").map_err(pg)?;
        let env_names: Value = row.try_get("env_names").map_err(pg)?;
        let mut site_env: BTreeMap<String, String> = BTreeMap::new();
        let wanted: BTreeMap<String, String> =
            serde_json::from_value(env_names).unwrap_or_default();
        if !wanted.is_empty() {
            let names: Vec<String> = wanted.values().cloned().collect();
            match self
                .secrets
                .env_for(project.workspace, Some(project), env, &names)
                .await
            {
                Ok(values) => {
                    for (var, secret) in &wanted {
                        if let Some(v) = values.get(secret) {
                            site_env.insert(var.clone(), v.expose().to_owned());
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, project = %project.slug, "hosting: secrets not injected");
                }
            }
        }
        site_env.insert("EVER_ENV".into(), env.to_owned());
        let revalidate: String = row.try_get("revalidate_token").map_err(pg)?;
        let ui: String = row.try_get("ui_token").map_err(pg)?;
        site_env.insert(
            "EVER_REVALIDATE_TOKEN".into(),
            self.open_token(&project.id, alias, "revalidate", &revalidate),
        );
        site_env.insert(
            "EVER_UI_TOKEN".into(),
            self.open_token(&project.id, alias, "ui", &ui),
        );
        site_env.insert("EVER_RENDER_URL".into(), self.render_url(&render));
        // The runtime ships its logs with a token of its own (spec 003): stored, or minted now.
        // Best effort: a logs outage leaves the site without log shipping, never undeployed.
        let stored: Option<String> = row.try_get("logs_token").map_err(pg)?;
        if let Some(token) = self.logs_token(project, alias, stored).await {
            site_env.insert("EVER_LOGS_URL".into(), self.logs_url());
            site_env.insert("EVER_LOGS_TOKEN".into(), token);
        }

        let mut hosts = vec![self.host(project, alias).await?];
        // Custom domains serve production itself, never a preview ref of it.
        if env == "production" && alias.preview.is_none() {
            let rows = sqlx::query(
                "SELECT name FROM p_hosting.domains
                  WHERE project_id = $1 AND NOT detached ORDER BY name",
            )
            .bind(&project.id)
            .fetch_all(&self.pool)
            .await
            .map_err(pg)?;
            hosts.extend(
                rows.iter()
                    .filter_map(|r| r.try_get::<String, _>("name").ok()),
            );
        }
        let name = site_name(&project.id, env, &ref_key);
        let s = &self.settings;
        let site = Site {
            name: &name,
            namespace: &s.namespace,
            image: &s.image,
            project_id: &project.id,
            env,
            ref_key: &ref_key,
            render_id: &render,
            hosts: &hosts,
            ingress_class: s.ingress_class.as_deref(),
            tls_secret: s.tls_secret.as_deref(),
            cluster_issuer: s.cluster_issuer.as_deref(),
            zone: &s.zone,
            cpu: s.cpu.as_deref(),
            memory: s.memory.as_deref(),
        };
        let ns = &s.namespace;
        // Every write, then the re-check below on every exit, a failed write's included.
        let written: Result<(), OneError> = async {
            self.kube
                .apply(
                    &format!("/api/v1/namespaces/{ns}/secrets/{name}"),
                    &manifests::secret(&site, &site_env),
                )
                .await?;
            self.kube
                .apply(
                    &format!("/apis/apps/v1/namespaces/{ns}/deployments/{name}"),
                    &manifests::deployment(&site),
                )
                .await?;
            self.kube
                .apply(
                    &format!("/api/v1/namespaces/{ns}/services/{name}"),
                    &manifests::service(&site),
                )
                .await?;
            self.kube
                .apply(
                    &format!("/apis/networking.k8s.io/v1/namespaces/{ns}/networkpolicies/{name}"),
                    &manifests::network_policy(&site, &s.ingress_namespace, &s.egress_allow),
                )
                .await?;
            self.kube
                .apply(
                    &format!("/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses/{name}"),
                    &manifests::ingress(&site),
                )
                .await?;
            Ok(())
        }
        .await;
        // Being removed, or removed, while this applied (a deleted project's teardown marks the
        // row before it removes the objects): take back what was just written, so no objects
        // outlive their row whichever came first.
        let still: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM p_hosting.sites
              WHERE project_id = $1 AND env = $2 AND ref_key = $3 AND removing_at IS NULL",
        )
        .bind(&project.id)
        .bind(env)
        .bind(&ref_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(pg)?;
        if still.is_none() && !previews::remove_objects(self, &project.id, env, &ref_key).await {
            tracing::warn!(project = %project.slug, "hosting: a removed site's objects were not all taken back");
        }
        written
    }
}

// ── the target ──────────────────────────────────────────────────────────────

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

struct Target(Deps);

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
                git_ref: request.git_ref.clone(),
                artifact: Some(deps.settings.artifact_dir.clone()),
                payload: json!({
                    "target": TARGET,
                    "deployment_id": request.deployment_id,
                    "project_id": request.project.id,
                    "env": request.environment,
                    "ref_key": request.preview.as_ref().map(PreviewRef::key).unwrap_or_default(),
                    "env_names": env_names,
                }),
                install_deps: deps.settings.install_deps,
                ..TaskSpec::default()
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
        let updated = sqlx::query(
            "INSERT INTO p_hosting.sites
                 (project_id, env, ref_key, workspace_id, render_id, revalidate_token, ui_token)
             SELECT $1, $2, $7, $4, render_id, $5, $6 FROM p_hosting.renders
              WHERE render_id = $3 AND project_id = $1
             ON CONFLICT (project_id, env, ref_key) DO UPDATE
               SET render_id = EXCLUDED.render_id, updated_at = now(), last_deployed_at = now()",
        )
        .bind(&project.id)
        .bind(&alias.environment)
        .bind(render_id)
        .bind(project.workspace.to_string())
        .bind(deps.seal_token(&project.id, alias, "revalidate", &token())?)
        .bind(deps.seal_token(&project.id, alias, "ui", &token())?)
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
        deps.apply_site(project, alias).await?;
        Ok(Some(format!(
            "https://{}",
            deps.host(project, alias).await?
        )))
    }

    async fn cancel(&self, _deployment_id: &str, job: Option<&str>) -> Result<(), OneError> {
        match job {
            Some(task) => self.0.tasks.cancel(task).await,
            None => Ok(()),
        }
    }
}

// ── consumers: finished renders, attached domains ───────────────────────────

struct Renders(Deps);

#[async_trait]
impl EventConsumer for Renders {
    fn name(&self) -> &'static str {
        "hosting.renders"
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(
            event_type,
            TASK_FINISHED | "domain.attached" | "domain.detached" | "domain.failed"
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one consumer, three event kinds, read top to bottom"
    )]
    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let deps = &self.0;
        let d = &event.data;
        match event.event_type.as_str() {
            "domain.attached" | "domain.detached" => {
                let (Some(name), Some(project_id)) = (
                    d.get("name").and_then(Value::as_str),
                    d.get("project_id").and_then(Value::as_str),
                ) else {
                    return Ok(());
                };
                let Some(workspace) = workspace_of(&event.topic) else {
                    return Ok(());
                };
                // The project must belong to the team whose domain this is.
                let Ok(project) = deps.projects.by_id(project_id).await else {
                    return Ok(());
                };
                if project.workspace.to_string() != workspace {
                    return Ok(());
                }
                // Applied only over an older event of the topic: an attach that arrives after
                // the detach that followed it changes nothing (`ever_one_plugin_api::consumers`).
                // An attach older than the domain's last failure is a detach.
                sqlx::query(
                    "INSERT INTO p_hosting.domains (project_id, name, workspace_id, seq, detached)
                     VALUES ($1, $2, $3, $4, $5 OR EXISTS (
                       SELECT 1 FROM p_hosting.domain_failures f
                        WHERE f.workspace_id = $3 AND f.name = $2 AND f.seq > $4))
                     ON CONFLICT (project_id, name) DO UPDATE
                       SET seq = EXCLUDED.seq, detached = EXCLUDED.detached
                     WHERE p_hosting.domains.seq < EXCLUDED.seq",
                )
                .bind(project_id)
                .bind(name)
                .bind(&workspace)
                .bind(i64::try_from(event.seq).unwrap_or(i64::MAX))
                .bind(event.event_type == "domain.detached")
                .execute(&deps.pool)
                .await
                .map_err(pg)?;
                return self.reapply(project_id).await;
            }
            "domain.failed" => {
                // A domain whose record disappeared stops being served (C-REVOKE).
                let (Some(name), Some(workspace)) = (
                    d.get("name").and_then(Value::as_str),
                    workspace_of(&event.topic),
                ) else {
                    return Ok(());
                };
                // Only a domain that *was* verified (and so could be attached) stops being served,
                // and only for the team whose domain it is.
                if d.get("previous").and_then(Value::as_str) != Some("verified") {
                    return Ok(());
                }
                let seq = i64::try_from(event.seq).unwrap_or(i64::MAX);
                sqlx::query(
                    "INSERT INTO p_hosting.domain_failures (workspace_id, name, seq)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (workspace_id, name) DO UPDATE SET seq = EXCLUDED.seq
                     WHERE p_hosting.domain_failures.seq < EXCLUDED.seq",
                )
                .bind(&workspace)
                .bind(name)
                .bind(seq)
                .execute(&deps.pool)
                .await
                .map_err(pg)?;
                let projects: Vec<String> = sqlx::query(
                    "UPDATE p_hosting.domains SET detached = true, seq = $3
                      WHERE name = $1 AND workspace_id = $2 AND NOT detached AND seq < $3
                     RETURNING project_id",
                )
                .bind(name)
                .bind(&workspace)
                .bind(i64::try_from(event.seq).unwrap_or(i64::MAX))
                .fetch_all(&deps.pool)
                .await
                .map_err(pg)?
                .iter()
                .filter_map(|r| r.try_get("project_id").ok())
                .collect();
                for p in projects {
                    self.reapply(&p).await?;
                }
                return Ok(());
            }
            _ => {}
        }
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
        let ok = d.get("ok").and_then(Value::as_bool) == Some(true);
        let artifact = d.get("artifact").and_then(Value::as_str);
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
            "INSERT INTO p_hosting.renders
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
        // Ready at the environment's (or ref's) URL; going live (the re-point, which applies the
        // objects) is `deployments`' decision, so an older or canceled build never replaces a
        // newer one.
        let host = deps.host(&project, &alias).await?;
        deps.reports
            .report(
                deployment,
                DeployUpdate {
                    status: Some(DeployStatus::Ready),
                    render_id: Some(render),
                    url: Some(format!("https://{host}")),
                    ..DeployUpdate::default()
                },
            )
            .await
    }
}

impl Renders {
    async fn reapply(&self, project_id: &str) -> Result<(), OneError> {
        let Ok(project) = self.0.projects.by_id(project_id).await else {
            return Ok(());
        };
        let has_site: bool = sqlx::query(
            "SELECT 1 FROM p_hosting.sites WHERE project_id = $1 AND env = 'production' AND ref_key = ''",
        )
        .bind(project_id)
        .fetch_optional(&self.0.pool)
        .await
        .map_err(pg)?
        .is_some();
        if has_site
            && let Err(e) = self
                .0
                .apply_site(&project, &SiteAlias::env("production"))
                .await
        {
            tracing::warn!(error = %e, project = %project.slug, "hosting: ingress update failed");
        }
        Ok(())
    }
}

/// The workspace a topic belongs to (`<prefix>:<workspace>[:…]`).
fn workspace_of(topic: &str) -> Option<String> {
    topic.split(':').nth(1).map(str::to_owned)
}

// ── runtimes and render bundles ─────────────────────────────────────────────

struct Directory(Deps);

#[async_trait]
impl RuntimeDirectory for Directory {
    async fn endpoint(
        &self,
        project: &ProjectRef,
        environment: &str,
    ) -> Result<Option<RuntimeEndpoint>, OneError> {
        let row = sqlx::query(
            "SELECT revalidate_token, ui_token FROM p_hosting.sites
              WHERE project_id = $1 AND env = $2 AND ref_key = ''",
        )
        .bind(&project.id)
        .bind(environment)
        .fetch_optional(&self.0.pool)
        .await
        .map_err(pg)?;
        let alias = SiteAlias::env(environment);
        let open =
            |which: &str, stored: String| self.0.open_token(&project.id, &alias, which, &stored);
        Ok(row.map(|r| RuntimeEndpoint {
            base_url: format!(
                "http://{}.{}.svc.cluster.local",
                site_name(&project.id, environment, ""),
                self.0.settings.namespace
            ),
            ui_token: open("ui", r.try_get("ui_token").unwrap_or_default()),
            revalidate_token: r
                .try_get::<String, _>("revalidate_token")
                .ok()
                .map(|t| open("revalidate", t)),
        }))
    }
}

#[derive(Debug, Deserialize)]
struct Signed {
    exp: i64,
    sig: String,
}

async fn bundle(
    State(deps): State<Deps>,
    Path(render): Path<String>,
    Query(q): Query<Signed>,
) -> Response {
    let fresh = q.exp > OffsetDateTime::now_utc().unix_timestamp();
    let valid = ever_one_crypto::hmac_sha256_verify(
        &deps.url_key,
        format!("{render}|{}", q.exp).as_bytes(),
        &format!("sha256={}", q.sig),
    );
    if !fresh || !valid {
        return StatusCode::FORBIDDEN.into_response();
    }
    let key: Option<String> =
        sqlx::query("SELECT artifact_key FROM p_hosting.renders WHERE render_id = $1")
            .bind(&render)
            .fetch_optional(&deps.pool)
            .await
            .ok()
            .flatten()
            .and_then(|r| r.try_get("artifact_key").ok());
    let Some(key) = key else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(store) = deps.storages.pick(crate::MANIFEST.storage, None) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Ok(_permit) = deps.bundles.clone().try_acquire_owned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "5")],
        )
            .into_response();
    };
    match store.get(&key).await {
        Ok(Some((bytes, _))) => (
            [
                (header::CONTENT_TYPE, "application/gzip"),
                (
                    header::CACHE_CONTROL,
                    "private, max-age=31536000, immutable",
                ),
            ],
            bytes,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

// ── wiring ──────────────────────────────────────────────────────────────────

/// The plugin.
#[derive(Default)]
pub struct HostingPlugin {
    deps: OnceLock<Option<Deps>>,
}

impl HostingPlugin {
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
    let s: Settings =
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?;
    if !ever_one_deploy_api::valid_host_prefix(s.prefix()) {
        return Err(PluginError::config(
            MANIFEST.id,
            "host_prefix must be empty or a label start ending in one `-` (`dev-`, `stage-`), at most 16 characters",
        ));
    }
    if !ever_one_deploy_api::valid_zone_prefix(&s.zone, s.prefix()) {
        return Err(PluginError::config(
            MANIFEST.id,
            "on the shared zone `ever.app` host_prefix must start with `one-` (`one-`, `one-dev-`): Ever Works' Apps hold every other label there",
        ));
    }
    Ok(s)
}

fn kube(s: &Settings) -> PluginResult<Option<Kube>> {
    let env = |name: &str| ever_one_plugin_api::env::var(&crate::MANIFEST, name).ok();
    let Some(connection) = ever_one_k8s_apply::connect::resolve(s.api_server.as_deref(), &env)
        .map_err(|e| PluginError::init(MANIFEST.id, e))?
    else {
        return Ok(None);
    };
    if connection.ca_env_ignored {
        tracing::warn!(
            "hosting: ONE_K8S_CA_CERT applies only with api_server; in a cluster the service account's ca.crt is trusted"
        );
    }
    // R14: only the cluster: in-cluster `kubernetes.default.svc`, or the configured API server.
    let mut builder =
        ever_one_outbound::builder(&MANIFEST, s.api_server.iter()).timeout(Duration::from_secs(20));
    for cert in connection.roots {
        builder = builder.add_root_certificate(cert);
    }
    let http = builder
        .build()
        .map_err(|e| PluginError::init(MANIFEST.id, e))?;
    Ok(Some(Kube::new(http, connection.api, connection.token)))
}

#[async_trait]
impl Plugin for HostingPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        // Rows from before sealing hold the bare token, sealed on the way.
        &[
            ever_one_plugin_api::SealedColumn {
                table: "p_hosting.sites",
                column: "revalidate_token",
                key: &["project_id", "env", "ref_key"],
                aad: "hosting:{project_id}:{env}{ref_key}:revalidate",
                seals_plain: true,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_hosting.sites",
                column: "ui_token",
                key: &["project_id", "env", "ref_key"],
                aad: "hosting:{project_id}:{env}{ref_key}:ui",
                seals_plain: true,
            },
            // Always sealed from the start: there are no plain rows to seal.
            ever_one_plugin_api::SealedColumn {
                table: "p_hosting.sites",
                column: "logs_token",
                key: &["project_id", "env", "ref_key"],
                aad: "hosting:{project_id}:{env}{ref_key}:logs",
                seals_plain: false,
            },
        ]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_hosting",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s = settings(cx.config())?;
        let Some(kube) = kube(&s)? else {
            tracing::info!("hosting: not in a cluster and no api_server configured; dormant");
            let _ = self.deps.set(None);
            return Ok(());
        };
        let Some(url_key) =
            ever_one_plugin_api::env::operator_named(&crate::MANIFEST, &s.url_key_env)
                .ok()
                .filter(|k| k.len() >= 32)
        else {
            tracing::warn!(variable = %s.url_key_env, "hosting: the URL key (32+ chars) is not set; dormant");
            let _ = self.deps.set(None);
            return Ok(());
        };
        let r = cx.resources();
        let render_base = s.render_base_url.clone().unwrap_or_else(|| {
            r.get::<PublicUrl>()
                .map_or_else(|| "http://localhost:8970".into(), |u| u.0)
        });
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            storages: r.require::<Storages>(MANIFEST.id)?,
            secrets: r.get::<SecretsDirectory>().unwrap_or_default(),
            tasks: r.require::<Tasks>(MANIFEST.id)?,
            reports: r.require::<DeploymentReports>(MANIFEST.id)?,
            kube,
            url_key: Arc::new(url_key.into_bytes()),
            render_base,
            settings: Arc::new(s),
            bundles: Arc::new(tokio::sync::Semaphore::new(2)),
            sealer: r.require::<Arc<ever_one_crypto::Sealer>>(MANIFEST.id)?,
            logs: r.get::<LogSinks>().unwrap_or_default(),
        };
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

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        match self.deps.get() {
            Some(Some(d)) => vec![
                Arc::new(Renders(d.clone())) as Arc<dyn EventConsumer>,
                Arc::new(removed::Removed(d.clone())),
            ],
            _ => Vec::new(),
        }
    }

    fn job_handlers(&self) -> Vec<Arc<dyn ever_one_plugin_api::JobHandler>> {
        match self.deps.get() {
            Some(Some(d)) => vec![
                Arc::new(meter::Meter(d.pool.clone())) as Arc<dyn ever_one_plugin_api::JobHandler>,
                Arc::new(previews::Reap(d.clone())),
            ],
            _ => Vec::new(),
        }
    }

    fn schedules(&self) -> Vec<ever_one_plugin_api::Schedule> {
        vec![
            ever_one_plugin_api::Schedule {
                kind: meter::JOB,
                every: std::time::Duration::from_secs(300),
                payload: json!({}),
            },
            ever_one_plugin_api::Schedule {
                kind: previews::REAP_JOB,
                every: std::time::Duration::from_secs(3_600),
                payload: json!({}),
            },
        ]
    }
}

impl HttpSurface for HostingPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(Some(deps)) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/renders/{render}", get(bundle))
            .with_state(deps)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use serde_json::json;

    #[test]
    fn declared_env() {
        let c = json!({ "env": { "A": "secret:A_KEY", "B": "env:X" } });
        let d = super::declared(&c, "production");
        assert_eq!(d.get("A").map(String::as_str), Some("A_KEY"));
        assert!(!d.contains_key("B"));
    }

    /// A throwaway self-signed certificate, for parsing only.
    const TEST_CA: &str = "-----BEGIN CERTIFICATE-----\nMIIBjDCCATOgAwIBAgIUCqPnNtk2HVfju7kgcopfbZimGAUwCgYIKoZIzj0EAwIw\nGzEZMBcGA1UEAwwQY2xvYy1vbmUtdGVzdC1jYTAgFw0yNjEwMjMwNDA5MjJaGA8y\nMTI2MDkyOTA0MDkyMlowGzEZMBcGA1UEAwwQY2xvYy1vbmUtdGVzdC1jYTBZMBMG\nByqGSM49AgEGCCqGSM49AwEHA0IABMihxxffxs6zyJbsG446zPSmUlb5wuKvnvjz\noUdil5ZICEvCkxD/IVn4/x3HWp9vSqt2BW1dEwQ60PASG3GY21mjUzBRMB0GA1Ud\nDgQWBBTv2xDxrQTYrinJzLT/XfkA9HQKHDAfBgNVHSMEGDAWgBTv2xDxrQTYrinJ\nzLT/XfkA9HQKHDAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0cAMEQCIDKc\npv9SVlC+aGVpSzwxbM39rOHJqMJPzObMIHqW4XWPAiBPOzq6TsDrkp1629JorkfN\nWALuuE08a02WADS06cTIXg==\n-----END CERTIFICATE-----\n";

    #[test]
    fn a_cluster_ca_must_be_a_pem_certificate() {
        let error = super::cluster_ca(b"", "ONE_K8S_CA_CERT").unwrap_err();
        assert!(error.contains("ONE_K8S_CA_CERT"), "{error}");
        assert!(super::cluster_ca(b"not a certificate", "ONE_K8S_CA_CERT").is_err());
        assert_eq!(super::cluster_ca(TEST_CA.as_bytes(), "x").unwrap().len(), 1);
    }

    #[test]
    fn on_the_shared_zone_the_host_prefix_starts_with_one() {
        let prefix = |c: serde_json::Value| super::settings(&c).map(|s| s.prefix().to_owned());
        // Unset: `one-` on `ever.app` (the default zone), empty on a zone of one's own.
        assert_eq!(prefix(serde_json::Value::Null).unwrap(), "one-");
        assert_eq!(prefix(json!({})).unwrap(), "one-");
        assert_eq!(prefix(json!({ "zone": "sites.example.com" })).unwrap(), "");
        assert_eq!(
            prefix(json!({ "zone": "ever.app", "host_prefix": "one-dev-" })).unwrap(),
            "one-dev-"
        );
        assert_eq!(
            prefix(json!({ "zone": "sites.example.com", "host_prefix": "dev-" })).unwrap(),
            "dev-"
        );
        // Ever Works' Apps hold every other label on `ever.app`.
        for bad in ["", "dev-", "stage-", "onedev-"] {
            assert!(
                prefix(json!({ "zone": "ever.app", "host_prefix": bad })).is_err(),
                "{bad}"
            );
        }
        assert!(prefix(json!({ "host_prefix": "dev-" })).is_err());
        assert!(prefix(json!({ "zone": "sites.example.com", "host_prefix": "dev" })).is_err());
    }
}
