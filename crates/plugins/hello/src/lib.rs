//! `hello` — the reference plugin, kept forever.
//!
//! It exists to prove the plugin contract end to end with the least product logic possible: a
//! manifest, an owned schema with one migration, two routes under `/v1/hello`, a live topic, a
//! durable program started by a route (`hello.wave`, spec 023), and a frontend half
//! (`@ever-one/plugin-hello`). Removing it from the composition root must leave the
//! build green and ship zero bytes of it to the browser — a standing test checks both.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod wave;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{Authorizer, PendingEvent};
use ever_one_db::{OutboxWriter, PgPool};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface, SignedIn, TopicAccess, TopicRule};
use ever_one_plugin_api::{
    Capability, CoreAccess, Migration, MigrationSet, Plugin, PluginContext, PluginId,
    PluginManifest, PluginResult, ProgramDefinition, Registrar, Registration,
};
use ever_one_programs::{StartOptions, Starter};

use serde::{Deserialize, Serialize};
use sqlx::Row;
use time::OffsetDateTime;
pub use wave::{WRITE, Wave, WaveState};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("hello"),
    name: "Hello",
    version: "0.1.0",
    description: "The reference plugin: one table, two routes, one live topic, one program.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::Page,
        Capability::ProgramsRun,
    ],
    permissions: &[WRITE],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// The live topic every greeting is published on.
pub const TOPIC: &str = "hello:greetings";

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_020_010_000,
    name: "greetings",
    sql: include_str!("../migrations/20261020010000_greetings.sql"),
}];

/// A greeting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Greeting {
    /// Row id.
    pub id: i64,
    /// Who was greeted.
    pub name: String,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// The request body for a new greeting.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct NewGreeting {
    /// Who to greet, 1–64 characters.
    pub name: String,
}

/// The request body that starts a wave.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct NewWave {
    /// Who to wave back to, 1–64 characters.
    pub name: String,
    /// Kept in the program's state only, at most 500 characters.
    #[serde(default)]
    pub note: String,
}

/// The plugin. Holds its pool once `init` has run.
#[derive(Default)]
pub struct HelloPlugin {
    pool: OnceLock<PgPool>,
    programs: OnceLock<Starter>,
    authorizer: OnceLock<Arc<dyn Authorizer>>,
}

impl std::fmt::Debug for HelloPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelloPlugin").finish_non_exhaustive()
    }
}

impl HelloPlugin {
    /// A fresh, uninitialised plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for HelloPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_hello",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let pool = cx.resources().require::<PgPool>(MANIFEST.id)?;
        let _ = self.pool.set(pool);
        // Optional: without the program engine (a composition that has none) waves are off.
        if let Some(programs) = cx.resources().get::<Starter>() {
            let _ = self.programs.set(programs);
        }
        if let Some(authorizer) = cx.resources().get::<Arc<dyn Authorizer>>() {
            let _ = self.authorizer.set(authorizer);
        }
        Ok(())
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        &[CoreAccess::Programs]
    }

    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        vec![ever_one_programs::contribute(Wave)]
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![registrar.page("/hello")?, registrar.topic("hello:")?])
    }
}

#[derive(Clone)]
struct HelloState {
    pool: Option<PgPool>,
    programs: Option<Starter>,
    authorizer: Option<Arc<dyn Authorizer>>,
}

impl HelloState {
    fn pool(&self) -> ApiResult<&PgPool> {
        self.pool
            .as_ref()
            .ok_or_else(|| ApiError::not_configured("the hello plugin has no database"))
    }
}

impl HttpSurface for HelloPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let state = HelloState {
            pool: self.pool.get().cloned(),
            programs: self.programs.get().cloned(),
            authorizer: self.authorizer.get().cloned(),
        };
        Router::new()
            .route("/greetings", get(list).post(create))
            .route("/waves", post(start_wave))
            .with_state(state)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "hello:",
            access: TopicAccess::Public,
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[("hello.greeted", &["id", "name", "created_at"])]
    }
}

async fn list(State(state): State<HelloState>) -> ApiResult<Json<Vec<Greeting>>> {
    let rows =
        sqlx::query("SELECT id, name, created_at FROM p_hello.greetings ORDER BY id DESC LIMIT 50")
            .fetch_all(state.pool()?)
            .await
            .map_err(|e| {
                ApiError::from(ever_one_core::OneError::from(ever_one_db::DbError::sql(e)))
            })?;
    rows.iter()
        .map(|row| {
            Ok(Greeting {
                id: row.try_get("id").map_err(internal)?,
                name: row.try_get("name").map_err(internal)?,
                created_at: row.try_get("created_at").map_err(internal)?,
            })
        })
        .collect::<ApiResult<Vec<_>>>()
        .map(Json)
}

async fn create(
    State(state): State<HelloState>,
    Json(body): Json<NewGreeting>,
) -> ApiResult<Json<Greeting>> {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::invalid("name must be 1–64 characters"));
    }
    let mut tx = state.pool()?.begin().await.map_err(internal)?;
    let row = sqlx::query(
        "INSERT INTO p_hello.greetings (name) VALUES ($1) RETURNING id, name, created_at",
    )
    .bind(name)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    let greeting = Greeting {
        id: row.try_get("id").map_err(internal)?,
        name: row.try_get("name").map_err(internal)?,
        created_at: row.try_get("created_at").map_err(internal)?,
    };
    // Same transaction: the event exists if and only if the greeting does.
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            TOPIC,
            "hello.greeted",
            serde_json::to_value(&greeting).map_err(internal)?,
        ),
    )
    .await
    .map_err(|e| ApiError::from(ever_one_core::OneError::from(e)))?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(greeting))
}

/// `POST /v1/hello/waves`: starts `hello.wave` in the active workspace and answers with the
/// program's id. The handler only starts the program, in its own transaction; the program does
/// the rest (spec 023 decision 10a).
async fn start_wave(
    State(state): State<HelloState>,
    signed_in: SignedIn,
    Json(body): Json<NewWave>,
) -> ApiResult<Json<serde_json::Value>> {
    let (Some(programs), Some(authorizer)) = (&state.programs, &state.authorizer) else {
        return Err(ApiError::not_configured("this build runs no programs"));
    };
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::invalid("name must be 1–64 characters"));
    }
    if body.note.chars().count() > 500 {
        return Err(ApiError::invalid("note must be at most 500 characters"));
    }
    let pool = state.pool()?;
    let workspace = ever_one_tenancy::active_workspace(pool, &signed_in.principal).await?;
    authorizer
        .authorize(&signed_in.principal, workspace, WRITE)
        .await?;
    let mut tx = pool.begin().await.map_err(internal)?;
    let started = programs
        .start::<Wave>(
            &mut tx,
            None,
            &WaveState {
                name: name.to_owned(),
                note: body.note,
            },
            StartOptions {
                workspace: Some(workspace),
                created_by: Some(signed_in.account.to_string()),
                on_conflict: None,
            },
        )
        .await?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(serde_json::json!({ "program": started.id })))
}

fn internal(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(%error, "hello plugin");
    ApiError::internal()
}

#[cfg(test)]
mod tests {
    use super::{HelloPlugin, MANIFEST};
    use ever_one_plugin_api::Plugin;

    #[test]
    fn the_manifest_is_valid_and_owns_its_schema() {
        assert!(MANIFEST.id.is_valid());
        let set = HelloPlugin::new().migrations().expect("owns a schema");
        assert_eq!(set.schema, MANIFEST.id.schema_name());
        assert!(set.is_well_ordered());
    }
}
