//! Built-in App creation (spec 092). A workspace can remember the exact starter
//! a person chose. Only their local CLI writes it, using its own bundled files.
mod actions;
mod rest;
mod rights;
mod sessions;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_db::PgPool;
use ever_one_plugin_api::{
    Action, Capability, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration,
};
use ever_one_tenancy::TenancyAuthorizer;
use serde::Deserialize;
use serde_json::Value;

const READ: &str = "app-studio:read";
const CREATE: &str = "app-studio:create";
const MANAGE: &str = "app-studio:manage";

static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("app-studio"),
    name: "App Studio",
    version: "0.1.0",
    description: "Start a private App locally from a template selected in this workspace.",
    capabilities: &[Capability::DbOwnSchema, Capability::PluginRoute],
    permissions: &[READ, CREATE, MANAGE],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    enabled: bool,
    person_limit: i64,
    workspace_limit: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            person_limit: 20,
            workspace_limit: 200,
        }
    }
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    actions: ever_one_plugin_api::ActionRegistry,
    tenancy: TenancyAuthorizer,
    settings: Settings,
}

/// The optional workspace surface for creation. No external provider is required.
#[derive(Default)]
pub struct AppStudioPlugin {
    settings: OnceLock<Settings>,
    deps: OnceLock<Deps>,
}

impl std::fmt::Debug for AppStudioPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppStudioPlugin").finish_non_exhaustive()
    }
}

impl AppStudioPlugin {
    /// Assemble a Studio plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for AppStudioPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_app_studio",
            migrations: &[
                Migration {
                    version: 20_261_231_044_500,
                    name: "sessions",
                    sql: include_str!("../migrations/20261231044500_sessions.sql"),
                },
                Migration {
                    version: 20_261_231_051_000,
                    name: "rights",
                    sql: include_str!("../migrations/20261231051000_rights.sql"),
                },
            ],
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        let settings: Settings = serde_json::from_value::<Option<Settings>>(config.clone())
            .map_err(|_| {
                PluginError::config(
                    MANIFEST.id,
                    "expected enabled, person_limit or workspace_limit",
                )
            })?
            .unwrap_or_default();
        if !(1..=20).contains(&settings.person_limit)
            || !(1..=200).contains(&settings.workspace_limit)
        {
            return Err(PluginError::config(
                MANIFEST.id,
                "person_limit must be 1–20 and workspace_limit 1–200",
            ));
        }
        let _ = self.settings.set(settings);
        Ok(())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = self.settings.get().copied().unwrap_or_default();
        if settings.enabled {
            let r = cx.resources();
            let _ = self.deps.set(Deps {
                pool: r.require::<PgPool>(MANIFEST.id)?,
                actions: r.require::<ever_one_plugin_api::ActionRegistry>(MANIFEST.id)?,
                tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
                settings,
            });
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }
}
