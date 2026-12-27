//! `inference-gateway` — the inference gateway (spec 014; spec 017; inference-gateway spec).
//!
//! Stands between every agent instance and the model providers: holds the provider keys, routes
//! per task class, meters every call, enforces USD-per-working-hour budgets and spend caps, and is
//! the kill switch for runaway cost; usage passes through **at cost** to the provider.
//!
//! - **Inference control API** (IG §3.2) on the platform listener, with tenant + quota semantics:
//!   policy layers, instance registration (with the five-layer intersection and the per-instance
//!   token), activity, budget overrides, usage, the hourly cost feed, the signed usage statement
//!   with totals per model provider, kill switches, events.
//! - **Instance data plane** (IG §3.1) on the instance listener (spec 017 decision 1): the
//!   Anthropic Messages and `OpenAI` Chat Completions / Responses routes, authenticated by the
//!   instance certificate **and** its `etlp_` token, forwarded to the configured model provider.
//!
//! What is not built yet is listed in spec 017 decision 27 (capture answers `501`).

#![allow(
    clippy::result_large_err,
    reason = "Problem is the platform API's one error body"
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod api;
mod budget;
pub mod config;
mod control;
mod costs;
mod proxy;
pub mod resolve;
pub mod statement;
mod store;
pub mod tokens;
pub mod usage;

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use ever_one_db::PgPool;
use ever_one_http_api::HttpSurface;
use ever_one_platform_api::server::json;
use ever_one_platform_api::{Code, Problem};
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration,
};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row as _};

pub use config::Settings;
pub use tokens::memory_token;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("inference-gateway"),
    name: "Inference gateway",
    version: "0.2.0",
    description: "The inference gateway: per-instance tokens, budgets, usage at cost and kill switches for agent instances' model calls.",
    capabilities: &[Capability::DbOwnSchema, Capability::PlatformApi],
    permissions: &[],
    outbound_hosts: &[
        "api.anthropic.com",
        "api.openai.com",
        "openrouter.ai",
        "generativelanguage.googleapis.com",
    ],
    env: &["ONE_INFERENCE_STATEMENT_KEY"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_024_100_000,
        name: "inference_tenants",
        sql: include_str!("../migrations/20261024100000_inference_tenants.sql"),
    },
    Migration {
        version: 20_261_025_200_000,
        name: "gateway_v0",
        sql: include_str!("../migrations/20261025200000_gateway_v0.sql"),
    },
];

pub(crate) type Outcome = Result<(StatusCode, Value), Problem>;
pub(crate) type Op = Box<
    dyn for<'c> FnOnce(&'c mut PgConnection) -> Pin<Box<dyn Future<Output = Outcome> + Send + 'c>>
        + Send,
>;

/// The running service.
pub(crate) struct Service {
    pub(crate) pool: PgPool,
    pub(crate) settings: Settings,
    pub(crate) prices: resolve::PriceBook,
    pub(crate) sink: tokens::Sink,
    pub(crate) http: reqwest::Client,
    pub(crate) key: statement::StatementKey,
    /// Calls in flight per instance and per tenant (`proxy::admit`).
    pub(crate) inflight: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    /// Charges a database failure held back, per instance (`proxy::settle`).
    pub(crate) unsettled: std::sync::Mutex<std::collections::HashMap<String, Vec<budget::Call>>>,
    last_prune: AtomicI64,
}

impl Service {
    pub(crate) fn db(error: &sqlx::Error) -> Problem {
        tracing::error!(%error, "inference-gateway: database");
        Problem::internal()
    }

    /// A provider's key, from the variable its configuration names.
    pub(crate) fn provider_key(&self, provider: &str) -> Option<String> {
        let name = self
            .settings
            .model_providers
            .get(provider)?
            .key_env
            .as_ref()?;
        ever_one_plugin_api::env::operator_named(&MANIFEST, name)
            .ok()
            .filter(|k| !k.is_empty())
    }

    /// PS §2A.2's idempotency (IG §3.2 applies the same rules): replay, mismatch, store
    /// non-retryable outcomes only.
    pub(crate) async fn idempotent(
        &self,
        caller: &str,
        key: &str,
        request_hash: &str,
        op: Op,
    ) -> Response {
        match self.run_idempotent(caller, key, request_hash, op).await {
            Ok(response) => response,
            Err(problem) => problem.into_response(),
        }
    }

    async fn run_idempotent(
        &self,
        caller: &str,
        key: &str,
        request_hash: &str,
        op: Op,
    ) -> Result<Response, Problem> {
        self.prune_now_and_then().await;
        let mut tx = self.pool.begin().await.map_err(|e| Self::db(&e))?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 15))")
            .bind(format!("inference-gateway\n{caller}\n{key}"))
            .execute(&mut *tx)
            .await
            .map_err(|e| Self::db(&e))?;
        let stored = sqlx::query(
            "SELECT request_hash, status, response FROM p_inference_gateway.idempotency
              WHERE caller = $1 AND key = $2 AND created_at > now() - interval '30 days'",
        )
        .bind(caller)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| Self::db(&e))?;
        if let Some(row) = stored {
            let hash: String = row.try_get("request_hash").map_err(|e| Self::db(&e))?;
            if hash != request_hash {
                return Err(Problem::new(
                    Code::IdempotencyMismatch,
                    "this Idempotency-Key was used for another request",
                ));
            }
            let status: i16 = row.try_get("status").map_err(|e| Self::db(&e))?;
            let body: Value = row.try_get("response").map_err(|e| Self::db(&e))?;
            return Ok(replay(u16::try_from(status).unwrap_or(500), &body));
        }
        let mut savepoint = sqlx::Connection::begin(&mut *tx)
            .await
            .map_err(|e| Self::db(&e))?;
        let (status, body) = match op(&mut savepoint).await {
            Ok((status, body)) => {
                savepoint.commit().await.map_err(|e| Self::db(&e))?;
                (status.as_u16(), body)
            }
            Err(problem) if problem.retryable => return Err(problem),
            Err(problem) => {
                savepoint.rollback().await.map_err(|e| Self::db(&e))?;
                (
                    problem.status,
                    serde_json::to_value(&problem).unwrap_or_default(),
                )
            }
        };
        sqlx::query(
            "INSERT INTO p_inference_gateway.idempotency (caller, key, request_hash, status, response)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (caller, key) DO UPDATE
               SET request_hash = EXCLUDED.request_hash, status = EXCLUDED.status,
                   response = EXCLUDED.response, created_at = now()",
        )
        .bind(caller)
        .bind(key)
        .bind(request_hash)
        .bind(i16::try_from(status).unwrap_or(500))
        .bind(&body)
        .execute(&mut *tx)
        .await
        .map_err(|e| Self::db(&e))?;
        tx.commit().await.map_err(|e| Self::db(&e))?;
        Ok(replay(status, &body))
    }

    async fn prune_now_and_then(&self) {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let last = self.last_prune.load(Ordering::Relaxed);
        if now - last < 3600
            || self
                .last_prune
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        if let Err(error) = sqlx::query("DELETE FROM p_inference_gateway.idempotency WHERE created_at < now() - interval '30 days'")
            .execute(&self.pool)
            .await
        {
            tracing::warn!(%error, "inference-gateway: idempotency prune");
        }
    }

    /// Mints a token for every live instance whose newest token is older than `rotate_after_s`
    /// (decision 10): the row commits first, then the sink is written; the previous token stays
    /// valid until its own expiry (the 2 h overlap).
    pub(crate) async fn rotate(&self) {
        let Some(sink) = self.sink.clone() else {
            return;
        };
        let due: Vec<String> = match sqlx::query_scalar(
            "SELECT i.instance_id FROM p_inference_gateway.instances i
              WHERE i.deregistered_at IS NULL AND NOT EXISTS (
                    SELECT 1 FROM p_inference_gateway.tokens t
                     WHERE t.instance_id = i.instance_id AND t.revoked_at IS NULL
                       AND t.created_at > now() - make_interval(secs => $1::double precision))
              LIMIT 200",
        )
        .bind(i64::try_from(self.settings.rotate_after_s).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "inference-gateway: token rotation");
                return;
            }
        };
        for instance in due {
            let token = tokens::mint();
            let expires = time::OffsetDateTime::now_utc()
                + time::Duration::seconds(
                    i64::try_from(self.settings.token_ttl_s).unwrap_or(i64::MAX),
                );
            let stored = async {
                let mut tx = self.pool.begin().await?;
                // One rotation per instance even with several replicas.
                let locked: bool = sqlx::query_scalar(
                    "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 17))",
                )
                .bind(format!("inference-gateway rotate\n{instance}"))
                .fetch_one(&mut *tx)
                .await?;
                if !locked {
                    return Ok::<bool, sqlx::Error>(false);
                }
                store::insert_token(&mut tx, &instance, &tokens::hash(&token), expires).await?;
                tx.commit().await?;
                Ok(true)
            }
            .await;
            match stored {
                Ok(true) => {
                    if let Err(error) = sink.write(&instance, &token, expires).await {
                        // An undelivered token must not count as the rotation:
                        // drop its row so the next tick mints and delivers another.
                        let dropped = sqlx::query(
                            "DELETE FROM p_inference_gateway.tokens WHERE token_hash = $1",
                        )
                        .bind(tokens::hash(&token))
                        .execute(&self.pool)
                        .await;
                        tracing::warn!(
                            instance,
                            error,
                            row_dropped = dropped.is_ok(),
                            "inference-gateway: the rotated token was not delivered (the previous one stays valid; retried next tick)"
                        );
                    } else {
                        tracing::info!(instance, "inference-gateway: token rotated");
                    }
                }
                Ok(false) => {}
                Err(error) => tracing::warn!(instance, %error, "inference-gateway: token rotation"),
            }
        }
    }
}

fn replay(status: u16, body: &Value) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if (status.is_client_error() || status.is_server_error())
        && let Ok(problem) = serde_json::from_value::<Problem>(body.clone())
    {
        return problem.into_response();
    }
    json(status, body)
}

/// The plugin.
#[derive(Default)]
pub struct InferenceGatewayPlugin {
    service: OnceLock<Arc<Service>>,
}

impl std::fmt::Debug for InferenceGatewayPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InferenceGatewayPlugin")
            .field("started", &self.service.get().is_some())
            .finish()
    }
}

impl InferenceGatewayPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

async fn store_prices(pool: &PgPool, prices: &resolve::PriceBook) -> sqlx::Result<()> {
    for (model, p) in prices.rows() {
        sqlx::query(
            "INSERT INTO p_inference_gateway.prices (model, valid_from, input_per_m, output_per_m,
                 cache_read_per_m, cache_write_per_m, price_source)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (model, valid_from) DO UPDATE SET input_per_m = EXCLUDED.input_per_m,
                 output_per_m = EXCLUDED.output_per_m, cache_read_per_m = EXCLUDED.cache_read_per_m,
                 cache_write_per_m = EXCLUDED.cache_write_per_m, price_source = EXCLUDED.price_source",
        )
        .bind(model)
        .bind(p.valid_from)
        .bind(p.input_per_m)
        .bind(p.output_per_m)
        .bind(p.cache_read_per_m)
        .bind(p.cache_write_per_m)
        .bind(&p.source)
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[async_trait]
impl Plugin for InferenceGatewayPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_inference_gateway",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        Settings::parse(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "callers": { "type": "array", "items": { "type": "string" }, "description": "callers registered for the Inference API" },
                "model_providers": { "type": "object", "description": "model providers by id: { wire: anthropic|openai, base_url, key_env, strip_prefix, regions, trains_on_api_data }" },
                "prices": { "type": "array", "description": "the price table: { model, input_per_m, output_per_m, cache_read_per_m, cache_write_per_m, price_source, valid_from }" },
                "platform": { "type": "object", "description": "layer 1: { allowed_model_providers, allowed_models }" },
                "token_sink": { "type": "object", "description": "{ kind: openbao, addr, mount, token_env } or { kind: memory }" },
                "allow_memory_sink": { "type": "boolean" },
                "global_daily_cap_usd": { "type": ["string", "number", "null"] },
                "statement_key_env": { "type": "string" },
                "token_ttl_s": { "type": "integer" },
                "rotate_after_s": { "type": "integer" },
                "kill_check_ms": { "type": "integer" }
            }
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = Settings::parse(cx.config())?;
        let pool = cx.resources().require::<PgPool>(MANIFEST.id)?;
        let http = ever_one_outbound::builder(&MANIFEST, settings.endpoints())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(300))
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, format!("http client: {e}")))?;
        // The secrets backend gets its own short deadline: a registration waits on it inside its
        // idempotency transaction, holding a pooled connection.
        let sink_http = ever_one_outbound::builder(&MANIFEST, settings.endpoints())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, format!("http client: {e}")))?;
        let sink: tokens::Sink = match &settings.token_sink {
            Some(config::TokenSinkConfig::Openbao {
                addr,
                mount,
                token_env,
            }) => Some(Arc::new(tokens::OpenBaoSink::new(
                sink_http.clone(),
                addr,
                mount,
                token_env,
            ))),
            Some(config::TokenSinkConfig::Memory) => Some(Arc::new(tokens::MemorySink)),
            None => None,
        };
        let seed = ever_one_plugin_api::env::operator_named(&MANIFEST, &settings.statement_key_env)
            .ok()
            .filter(|s| !s.trim().is_empty());
        let key = statement::StatementKey::new(seed.as_deref()).map_err(|e| {
            PluginError::config(MANIFEST.id, format!("{}: {e}", settings.statement_key_env))
        })?;
        if key.ephemeral {
            tracing::warn!(
                key_id = %key.key_id,
                "inference-gateway: statements are signed with an ephemeral key ({} unset; development only)",
                settings.statement_key_env
            );
        }
        let prices = resolve::PriceBook::new(&settings.prices);
        store_prices(&pool, &prices)
            .await
            .map_err(|e| PluginError::init(MANIFEST.id, format!("price table: {e}")))?;
        tracing::info!(
            callers = settings.callers.len(),
            model_providers = settings.model_providers.len(),
            prices = settings.prices.len(),
            token_sink = sink.is_some(),
            "inference-gateway: started (gateway v0, spec 017)"
        );
        let service = Arc::new(Service {
            pool,
            settings,
            prices,
            sink,
            http,
            key,
            last_prune: AtomicI64::new(0),
            inflight: std::sync::Mutex::default(),
            unsettled: std::sync::Mutex::default(),
        });
        let _ = self.service.set(service.clone());
        // The provisioner's cost report reads `inference_usd` through this slot (spec 018 decision 17).
        if let Some(sources) = cx
            .resources()
            .get::<ever_one_provisioner_api::InferenceCostSources>()
        {
            sources
                .set(Arc::new(costs::GatewayCosts {
                    pool: service.pool.clone(),
                }))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Daily rotation (decision 10): checked every five minutes; stops with the service.
        let weak: Weak<Service> = Arc::downgrade(&service);
        drop(service);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            loop {
                let Some(service) = weak.upgrade() else { break };
                service.rotate().await;
                let pause = Duration::from_secs(service.settings.rotate_after_s.clamp(1, 300));
                drop(service);
                tokio::time::sleep(pause).await;
            }
        });
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for InferenceGatewayPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> axum::Router {
        axum::Router::new()
    }

    fn platform_router(&self) -> Option<axum::Router> {
        self.service.get().cloned().map(api::router)
    }

    fn instance_router(&self) -> Option<axum::Router> {
        self.service.get().cloned().map(proxy::router)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_plugin_api::Plugin;
    use serde_json::{Value, json};

    use super::{InferenceGatewayPlugin, MANIFEST};

    #[test]
    fn settings_are_checked() {
        assert!(MANIFEST.id.is_valid());
        let plugin = InferenceGatewayPlugin::new();
        assert!(plugin.configure(&Value::Null).is_ok());
        assert!(
            plugin
                .configure(&json!({ "callers": ["ever-ops"] }))
                .is_ok()
        );
        assert!(
            plugin
                .configure(&json!({ "callers": ["Ever Ops"] }))
                .is_err()
        );
        assert!(plugin.configure(&json!({ "nope": 1 })).is_err());
    }
}
