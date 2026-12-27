//! `secrets-doppler` — secret values in Doppler (spec 005 decision 5; rule R80).
//!
//! Each **binding** (a team, or one of its projects) names its Doppler project, the Doppler config
//! per environment (`production` → `prd`, …) and **its own** service token, sealed at rest. There is
//! never a platform-wide token (a shared token would let any tenant address any project). A scope
//! without a binding answers `backend-token-unavailable`.
//!
//! Values are written with `POST /v3/configs/config/secrets` (a `null` value deletes), names
//! listed with `…/secrets/names`, and resolved for runs with `…/secrets/download`; values never
//! leave through the platform's API (R80). Bindings are managed at
//! `/v1/secrets-doppler/bindings` with `secrets:manage`.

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
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_crypto::Sealer;
use ever_one_db::{DbError, PgPool};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal, HttpSurface};
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginId, PluginManifest,
    PluginResult, Registrar, Registration,
};
use ever_one_project_registry_api::ProjectDirectory;
use ever_one_secrets_api::{
    SecretMeta, SecretTarget, SecretValue, SecretsBackend, SecretsBackends, SecretsError,
};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("secrets-doppler"),
    name: "Doppler secrets",
    version: "0.1.0",
    description: "Secret values in Doppler, one service token per binding.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::HttpOutbound,
        Capability::SecretsRead,
    ],
    permissions: &[],
    outbound_hosts: &["api.doppler.com"],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_024_500_000,
    name: "bindings",
    sql: include_str!("../migrations/20261024500000_bindings.sql"),
}];

mod manager;

const TEAM: &str = "_team";

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    projects: ProjectDirectory,
    sealer: Arc<Sealer>,
    http: reqwest::Client,
    base: String,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

fn upstream(message: impl std::fmt::Display) -> SecretsError {
    SecretsError::Other(OneError::Upstream {
        service: "doppler".into(),
        message: message.to_string(),
    })
}

/// A Doppler project or config name: `[A-Za-z0-9_-]{1,64}`.
#[must_use]
pub fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

struct Binding {
    project: String,
    configs: BTreeMap<String, String>,
    token: String,
}

/// The backend.
struct Doppler(Deps);

impl Doppler {
    /// The binding of a target. Reads (`inherit`) take the project's own, else the team's; writes
    /// take only the target's own, so a project without a binding never writes into the team's
    /// Doppler config (which every other project reads).
    async fn binding(&self, target: &SecretTarget, inherit: bool) -> Result<Binding, SecretsError> {
        let ws = target.workspace.to_string();
        let scope = target.project.as_ref().map_or(TEAM, |p| p.id.as_str());
        let row = sqlx::query(
            "SELECT scope, doppler_project, configs, token_sealed FROM p_secrets_doppler.bindings
              WHERE workspace_id = $1 AND (scope = $2 OR ($3 AND scope = '_team'))
              ORDER BY (scope = '_team') LIMIT 1",
        )
        .bind(&ws)
        .bind(scope)
        .bind(inherit)
        .fetch_optional(&self.0.pool)
        .await
        .map_err(|e| SecretsError::Other(pg(e)))?
        .ok_or_else(|| {
            SecretsError::TokenUnavailable(if inherit || scope == TEAM {
                "no Doppler binding for this team or project (Settings → Secrets)".into()
            } else {
                "this project reads the team's Doppler binding; bind the project itself before \
                 changing its secrets (Settings → Secrets)"
                    .into()
            })
        })?;
        let row_scope: String = row
            .try_get("scope")
            .map_err(|e| SecretsError::Other(pg(e)))?;
        let sealed: String = row
            .try_get("token_sealed")
            .map_err(|e| SecretsError::Other(pg(e)))?;
        let token = self
            .0
            .sealer
            .open_str(&sealed, &format!("secrets-doppler:{ws}:{row_scope}"))
            .map_err(|e| SecretsError::Other(OneError::internal(e.to_string())))?;
        let configs: Value = row
            .try_get("configs")
            .map_err(|e| SecretsError::Other(pg(e)))?;
        Ok(Binding {
            project: row
                .try_get("doppler_project")
                .map_err(|e| SecretsError::Other(pg(e)))?,
            configs: serde_json::from_value(configs).unwrap_or_default(),
            token,
        })
    }

    fn config<'a>(binding: &'a Binding, environment: &str) -> Result<&'a str, SecretsError> {
        binding
            .configs
            .get(environment)
            .map(String::as_str)
            .ok_or_else(|| {
                SecretsError::Unsupported(format!(
                    "the Doppler binding has no config for `{environment}`"
                ))
            })
    }

    async fn names(&self, binding: &Binding, config: &str) -> Result<Vec<String>, SecretsError> {
        let body = self
            .call(
                binding,
                self.0
                    .http
                    .get(format!("{}/v3/configs/config/secrets/names", self.0.base))
                    .query(&[("project", binding.project.as_str()), ("config", config)]),
            )
            .await?;
        Ok(body
            .get("names")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            // Doppler's own variables are not the team's.
            .filter(|n| !n.starts_with("DOPPLER_"))
            .map(str::to_owned)
            .collect())
    }

    async fn call(
        &self,
        binding: &Binding,
        request: reqwest::RequestBuilder,
    ) -> Result<Value, SecretsError> {
        let response = request
            .bearer_auth(&binding.token)
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status();
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(body);
        }
        if matches!(status.as_u16(), 401 | 403) {
            return Err(SecretsError::TokenUnavailable(
                "Doppler refused the binding's token".into(),
            ));
        }
        let message = body
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|m| m.first())
            .and_then(Value::as_str)
            .unwrap_or("request failed")
            .to_owned();
        Err(upstream(format!("{status}: {message}")))
    }
}

#[async_trait]
impl SecretsBackend for Doppler {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::ids::DOPPLER
    }

    fn readable(&self) -> bool {
        true
    }

    async fn list(
        &self,
        target: &SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        let binding = self.binding(target, true).await?;
        let environments: Vec<(String, String)> = match environment {
            Some(env) => vec![(env.to_owned(), Self::config(&binding, env)?.to_owned())],
            None => binding
                .configs
                .iter()
                .map(|(e, c)| (e.clone(), c.clone()))
                .collect(),
        };
        let mut out = Vec::new();
        for (env, config) in environments {
            for name in self.names(&binding, &config).await? {
                out.push(SecretMeta {
                    name,
                    environment: env.clone(),
                    readable: true,
                    updated_at: None,
                });
            }
        }
        Ok(out)
    }

    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        let binding = self.binding(target, false).await?;
        let config = Self::config(&binding, environment)?;
        self.call(
            &binding,
            self.0
                .http
                .post(format!("{}/v3/configs/config/secrets", self.0.base))
                .json(&json!({ "project": binding.project, "config": config,
                               "secrets": { name: value.expose() } })),
        )
        .await?;
        Ok(())
    }

    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        let binding = self.binding(target, false).await?;
        let config = Self::config(&binding, environment)?;
        let existed = self
            .names(&binding, config)
            .await?
            .iter()
            .any(|n| n == name);
        if !existed {
            return Ok(false);
        }
        self.call(
            &binding,
            self.0
                .http
                .post(format!("{}/v3/configs/config/secrets", self.0.base))
                .json(&json!({ "project": binding.project, "config": config,
                               "secrets": { name: Value::Null } })),
        )
        .await?;
        Ok(true)
    }

    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        let binding = self.binding(target, true).await?;
        let config = Self::config(&binding, environment)?;
        let body = self
            .call(
                &binding,
                self.0
                    .http
                    .get(format!(
                        "{}/v3/configs/config/secrets/download",
                        self.0.base
                    ))
                    .query(&[
                        ("project", binding.project.as_str()),
                        ("config", config),
                        ("format", "json"),
                        ("include_dynamic_secrets", "false"),
                    ]),
            )
            .await?;
        Ok(names
            .iter()
            .filter_map(|n| {
                body.get(n)
                    .and_then(Value::as_str)
                    .map(|v| (n.clone(), SecretValue::new(v)))
            })
            .collect())
    }
}

// ── bindings ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bind {
    /// A project slug; absent for the team's binding.
    #[serde(default)]
    project: Option<String>,
    doppler_project: String,
    /// Environment → Doppler config.
    configs: BTreeMap<String, String>,
    /// A Doppler service (or service-account) token with access to those configs.
    token: String,
}

async fn scope_of(deps: &Deps, a: &Access, project: Option<&str>) -> ApiResult<String> {
    match project.filter(|p| !p.is_empty()) {
        Some(slug) => Ok(deps.projects.resolve(a.workspace, slug).await?.id),
        None => Ok(TEAM.to_owned()),
    }
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Value>>> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "secrets:read").await?;
    let rows = sqlx::query(
        "SELECT scope, doppler_project, configs, updated_at FROM p_secrets_doppler.bindings
          WHERE workspace_id = $1 ORDER BY scope",
    )
    .bind(a.workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    // The token is never returned (write-only).
    Ok(Json(
        rows.iter()
            .map(|r| {
                json!({
                    "scope": r.try_get::<String, _>("scope").unwrap_or_default(),
                    "doppler_project": r.try_get::<String, _>("doppler_project").unwrap_or_default(),
                    "configs": r.try_get::<Value, _>("configs").unwrap_or(Value::Null),
                })
            })
            .collect(),
    ))
}

async fn bind(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Bind>,
) -> ApiResult<StatusCode> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "secrets:manage").await?;
    if !valid_slug(&body.doppler_project)
        || body.configs.is_empty()
        || body
            .configs
            .iter()
            .any(|(e, c)| !ever_one_secrets_api::valid_environment(e) || !valid_slug(c))
    {
        return Err(ApiError::invalid(
            "a Doppler project and at least one environment → config, each [A-Za-z0-9_-]",
        ));
    }
    if body.token.trim().is_empty() || body.token.len() > 512 {
        return Err(ApiError::invalid("a Doppler token is required"));
    }
    let scope = scope_of(&deps, &a, body.project.as_deref()).await?;
    let ws = a.workspace.to_string();
    let sealed = deps
        .sealer
        .seal_str(body.token.trim(), &format!("secrets-doppler:{ws}:{scope}"))
        .map_err(|e| ApiError::from(OneError::internal(e.to_string())))?;
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    sqlx::query(
        "INSERT INTO p_secrets_doppler.bindings
             (workspace_id, scope, doppler_project, configs, token_sealed)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (workspace_id, scope) DO UPDATE SET doppler_project = EXCLUDED.doppler_project,
             configs = EXCLUDED.configs, token_sealed = EXCLUDED.token_sealed, updated_at = now()",
    )
    .bind(&ws)
    .bind(&scope)
    .bind(&body.doppler_project)
    .bind(serde_json::to_value(&body.configs).unwrap_or(Value::Null))
    .bind(&sealed)
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&a.principal, "secrets.doppler_bound")
            .in_workspace(a.workspace)
            .target(format!("scope:{scope}"))
            .data(json!({ "doppler_project": body.doppler_project,
                          "environments": body.configs.keys().collect::<Vec<_>>() })),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct Unbind {
    project: Option<String>,
}

async fn unbind(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    axum::extract::Query(q): axum::extract::Query<Unbind>,
) -> ApiResult<StatusCode> {
    let a = Access::require(&deps.pool, &deps.tenancy, &p, "secrets:manage").await?;
    let scope = scope_of(&deps, &a, q.project.as_deref()).await?;
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    sqlx::query("DELETE FROM p_secrets_doppler.bindings WHERE workspace_id = $1 AND scope = $2")
        .bind(a.workspace.to_string())
        .bind(&scope)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&a.principal, "secrets.doppler_unbound")
            .in_workspace(a.workspace)
            .target(format!("scope:{scope}")),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    Ok(StatusCode::NO_CONTENT)
}

/// The plugin.
#[derive(Default)]
pub struct DopplerPlugin {
    deps: OnceLock<Deps>,
}

impl DopplerPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for DopplerPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[ever_one_plugin_api::SealedColumn {
            table: "p_secrets_doppler.bindings",
            column: "token_sealed",
            key: &["workspace_id", "scope"],
            aad: "secrets-doppler:{workspace_id}:{scope}",
            seals_plain: false,
        }]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_secrets_doppler",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let base = cx
            .config()
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or("https://api.doppler.com")
            .trim_end_matches('/')
            .to_owned();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            // R14: only the hosts the manifest declares, and the configured endpoint.
            http: ever_one_outbound::builder(&MANIFEST, [&base])
                .timeout(Duration::from_secs(15))
                .build()
                .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e.to_string()))?,
            base,
        };
        r.require::<SecretsBackends>(MANIFEST.id)?
            .register(Arc::new(Doppler(deps.clone())))
            .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e.to_string()))?;
        // Spec H09 decision 19: also bindable by a workspace as an external secret manager.
        if let Some(managers) = r.get::<ever_one_secrets_api::ExternalManagers>() {
            managers
                .register(Arc::new(manager::DopplerManager {
                    http: deps.http.clone(),
                    base: deps.base.clone(),
                }))
                .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e.to_string()))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for DopplerPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/bindings", get(list).put(bind).delete(unbind))
            .with_state(deps)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn slugs_are_strict() {
        assert!(super::valid_slug("backend-api"));
        assert!(super::valid_slug("prd_eu"));
        assert!(!super::valid_slug("../x"));
        assert!(!super::valid_slug(""));
        assert!(!super::valid_slug("a b"));
    }
}
