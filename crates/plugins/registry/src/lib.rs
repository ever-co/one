//! `registry` — image registries (spec 032 / H11 decisions 25–31): the platform's side.
//!
//! Builds push images to a registry and nodes pull them from it. Which registries a workspace has
//! is this plugin's: rows in `p_registry.registries` (the built-in registry, `workspace_id` NULL,
//! and any number of the workspace's own), each opened by the provider plugin of its kind through
//! the [`ever_one_image_registry_api::ImageRegistries`] slot (`registry-zot` is `builtin`,
//! `registry-oci` is `oci`, `registry-fake` is `fake`). This plugin knows no provider by name.
//!
//! - **Registries**: `registry.list|get|create|update|delete|test`. A credential's secret half is
//!   sealed with the installation's key ring (declared for `ever-one reseal`) and never shown
//!   again; a workspace has at most one default push registry; the built-in one cannot be changed
//!   by a workspace. `test` asks the registry for a grant and lists a probe repository.
//! - **Events** on topic `registry:<workspace>` through the outbox, in the transaction of the
//!   write they announce, with an audit row: `registry.created|updated|deleted`.
//! - **Push targets**: the [`PushTargets`] slot answers where a resource's images go — the
//!   workspace's default push registry, else the built-in one — and records the repository.
//! - **Signing** (decisions 31, 33): the [`ImageSigners`](ever_one_build_api::ImageSigners) slot
//!   signs what a build pushed with the workspace's ECDSA P-256 key (cosign-compatible, a referrer
//!   or the `sha256-<hex>.sig` tag), reads it back and verifies it, and records the digest in
//!   `p_registry.images`; the [`ImageVerifiers`](ever_one_build_api::ImageVerifiers) slot checks
//!   an image against the workspace's keys; `registry.keys` publishes them
//!   (`GET /v1/registry/keys/{workspace}`).
//! - **Permissions**: `registry:read` (viewers and up), `registry:push` (pushing with a personal
//!   API key through the token server, admins by default), `registry:manage` (admins and owners).
//!
//! - **Retention** (decision 30): the daily job `registry.gc` deletes the images One pushed that
//!   no release keeps, past the 10 newest of their repository and older than 7 days, from the
//!   built-in registry and from registries with `allow_delete`, in repositories One created; it
//!   marks them deleted, so builds stop reusing them.
//! - **Mirroring** (decision 30): [`PushTargets::mirror`] copies an image, by digest, into a
//!   resource's repository and records it like a pushed one.
//!
//! - **Token server** (decision 27, A-H11-11): `GET /v1/registry/token`, the distribution token
//!   protocol, for the built-in registry (`token.rs`). `docker login` with a personal API key as
//!   the password; RS256 tokens, valid 5 minutes, scoped to the key's workspace's repositories
//!   as its role allows. The key is the config's `token_key` or `ONE_REGISTRY_TOKEN_KEY` (a PEM);
//!   without one the route answers 503. The same key mints the built-in registry's grants for
//!   builders, agents and mirroring: the plugin installs a minter into the
//!   [`RegistryTokens`] slot, which `registry-zot` asks.
//! - **The built-in registry's row** (decision 27): when the installation names its registry host
//!   (`builtin_host`, else `ONE_REGISTRY_HOST`), the boot keeps the row `reg_builtin` (no
//!   workspace, provider and flavour `builtin`) at that host.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

mod actions;
mod gc;
mod http;
mod push;
mod sign;
mod store;
mod token;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use ever_one_crypto::{RsaSigner, Sealer};
use ever_one_db::PgPool;
use ever_one_http_api::{HttpSurface, PrincipalResolver, TopicAccess, TopicRule};
use ever_one_image_registry_api::{ImageRegistries, PushTargets, RegistryTokens};
use ever_one_plugin_api::{
    Action, Capability, JobHandler, Migration, MigrationSet, Plugin, PluginContext, PluginError,
    PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule, SealedColumn,
};
use ever_one_tenancy::TenancyAuthorizer;
use serde::Deserialize;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("registry"),
    name: "Image registries",
    version: "0.1.0",
    description: "Where builds push images and nodes pull them from: the built-in registry and your own registries, with their credentials.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::AssistantTool,
        Capability::McpTool,
    ],
    permissions: &["registry:read", "registry:push", "registry:manage"],
    outbound_hosts: &[],
    env: &["ONE_REGISTRY_TOKEN_KEY", "ONE_REGISTRY_HOST"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_113_170_000,
        name: "registry",
        sql: include_str!("../migrations/20261113170000_registry.sql"),
    },
    Migration {
        version: 20_261_115_180_000,
        name: "signing_keys_current",
        sql: include_str!("../migrations/20261115180000_signing_keys_current.sql"),
    },
];

/// What the plugin's parts share.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) sealer: Arc<Sealer>,
    pub(crate) registries: ImageRegistries,
    pub(crate) releases: ever_one_resources_api::Releases,
    /// Who an API key is, for the token server's `Basic` sign-in.
    pub(crate) resolver: Arc<dyn PrincipalResolver>,
    /// The token server's key; `None` when none is configured.
    pub(crate) token_key: Option<Arc<RsaSigner>>,
}

/// The plugin's configuration.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The token server's RSA private key (PEM); else `ONE_REGISTRY_TOKEN_KEY`.
    token_key: Option<String>,
    /// The built-in registry's host; else `ONE_REGISTRY_HOST`.
    builtin_host: Option<String>,
}

fn settings(config: &serde_json::Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// The built-in registry's host, from the config or the environment, normalised; `None` when the
/// installation has no built-in registry.
fn builtin_host(config: &serde_json::Value) -> PluginResult<Option<String>> {
    let host = settings(config)?
        .builtin_host
        .or_else(|| ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_REGISTRY_HOST").ok())
        .filter(|v| !v.trim().is_empty());
    let Some(host) = host else {
        return Ok(None);
    };
    store::check_endpoint(&host)
        .map(Some)
        .map_err(|e| PluginError::config(MANIFEST.id, format!("builtin_host: {e}")))
}

/// The token server's key, from the config or the environment, checked at boot.
fn token_key(config: &serde_json::Value) -> PluginResult<Option<Arc<RsaSigner>>> {
    let settings = settings(config)?;
    let pem = settings
        .token_key
        .or_else(|| ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_REGISTRY_TOKEN_KEY").ok())
        .filter(|v| !v.trim().is_empty());
    let Some(pem) = pem else {
        return Ok(None);
    };
    RsaSigner::from_pem(&pem)
        .map(|k| Some(Arc::new(k)))
        .map_err(|e| PluginError::config(MANIFEST.id, format!("token_key: {e}")))
}

/// The plugin.
#[derive(Default)]
pub struct RegistryPlugin {
    deps: Arc<OnceLock<Deps>>,
}

impl RegistryPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for RegistryPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_registry",
            migrations: MIGRATIONS,
        })
    }

    fn config_schema(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "token_key": { "type": "string", "writeOnly": true, "description": "The token server's RSA private key (PEM, PKCS#1 or PKCS#8). Else ONE_REGISTRY_TOKEN_KEY; without either, GET /v1/registry/token answers 503." },
                "builtin_host": { "type": "string", "maxLength": 300, "description": "The built-in registry's host (registry.example.com). Else ONE_REGISTRY_HOST; without either, the installation has no built-in registry." }
            },
            "additionalProperties": false
        }))
    }

    fn sealed_columns(&self) -> &'static [SealedColumn] {
        &[
            SealedColumn {
                table: "p_registry.registries",
                column: "credential_sealed",
                key: &["id"],
                aad: "registry:registry:{id}",
                seals_plain: false,
            },
            SealedColumn {
                table: "p_registry.signing_keys",
                column: "private_key_sealed",
                key: &["workspace_id", "kid"],
                aad: "registry:signing-key:{workspace_id}:{kid}",
                seals_plain: false,
            },
        ]
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            registries: r.require::<ImageRegistries>(MANIFEST.id)?,
            releases: r
                .get::<ever_one_resources_api::Releases>()
                .unwrap_or_default(),
            resolver: r.require::<Arc<dyn PrincipalResolver>>(MANIFEST.id)?,
            token_key: token_key(cx.config())?,
        };
        match (&deps.token_key, r.get::<RegistryTokens>()) {
            // The built-in registry's grants are minted with the same key (decision 27).
            (Some(key), Some(tokens)) => tokens
                .install(Arc::new(token::Minter(Arc::clone(key))))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?,
            (Some(_), None) => {}
            (None, _) => tracing::info!(
                "registry: no token key (token_key / ONE_REGISTRY_TOKEN_KEY); the token server answers 503"
            ),
        }
        if let Some(host) = builtin_host(cx.config())? {
            store::ensure_builtin(&deps.pool, &host)
                .await
                .map_err(|e| {
                    PluginError::init(MANIFEST.id, format!("the built-in registry: {e}"))
                })?;
        }
        // Builds ask where a resource's images go (decision 26).
        if let Some(targets) = r.get::<PushTargets>() {
            targets
                .install(Arc::new(push::Resolver(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Image sources read a workspace's registry (spec 029 / H08 decision 23).
        if let Some(readers) = r.get::<ever_one_image_registry_api::RegistryReaders>() {
            readers
                .install(Arc::new(push::Reader(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Builds sign what they pushed; deployments and H30 verify (decisions 31, 33).
        if let Some(signers) = r.get::<ever_one_build_api::ImageSigners>() {
            signers
                .install(Arc::new(sign::Signer(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        if let Some(verifiers) = r.get::<ever_one_build_api::ImageVerifiers>() {
            verifiers
                .install(Arc::new(sign::Verifier(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(gc::Gc(d.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![Schedule {
            kind: gc::JOB,
            every: gc::EVERY,
            payload: serde_json::json!({}),
        }]
    }
}

impl HttpSurface for RegistryPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        let actions: BTreeMap<&'static str, Arc<dyn Action>> = actions::all(&deps)
            .into_iter()
            .map(|a| (a.name(), a))
            .collect();
        http::router(http::Http {
            deps,
            actions: Arc::new(actions),
        })
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "registry:",
            access: TopicAccess::Workspace {
                permission: "registry:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("registry.created", store::EVENT_FIELDS),
            ("registry.updated", store::EVENT_FIELDS),
            ("registry.deleted", store::EVENT_FIELDS),
        ]
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        http::openapi(&actions::described())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    #[test]
    fn the_manifest_is_valid_and_owns_its_schema() {
        assert!(super::MANIFEST.id.is_valid());
        assert!(
            super::MIGRATIONS
                .iter()
                .all(|m| m.sql.contains("p_registry."))
        );
        assert!(
            super::MANIFEST
                .permissions
                .iter()
                .all(|p| p.starts_with("registry:"))
        );
    }

    #[test]
    fn every_route_runs_a_described_action_and_takes_no_unknown_field() {
        let actions = super::actions::described();
        for action in &actions {
            assert_eq!(
                action.input_schema()["additionalProperties"],
                Value::Bool(false),
                "{}",
                action.name()
            );
            assert!(action.name().starts_with("registry."), "{}", action.name());
            assert!(
                super::MANIFEST.permissions.contains(&action.permission()),
                "{}",
                action.name()
            );
            assert!(
                super::http::ROUTES
                    .iter()
                    .any(|(_, _, n)| *n == action.name()),
                "{} has no route",
                action.name()
            );
        }
        let doc = serde_json::to_value(super::http::openapi(&actions).unwrap()).unwrap();
        for (method, path, name) in super::http::ROUTES {
            assert_eq!(
                doc["paths"][format!("/v1/registry{path}")][*method]["operationId"],
                *name,
                "{method} {path}"
            );
        }
    }

    #[test]
    fn the_token_key_is_read_at_boot_and_a_bad_one_stops_it() {
        let bad = serde_json::json!({
            "token_key": "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----"
        });
        let error = super::token_key(&bad).unwrap_err().to_string();
        assert!(error.contains("token_key"), "{error}");
        assert!(!error.contains("AAAA"), "the key is never echoed: {error}");
        assert!(super::token_key(&serde_json::json!({ "token": "x" })).is_err());
    }

    #[test]
    fn the_built_in_registrys_host_is_normalised_and_a_bad_one_stops_the_boot() {
        let host = |v: &str| super::builtin_host(&serde_json::json!({ "builtin_host": v }));
        assert_eq!(
            host("Registry.Example.com").unwrap().as_deref(),
            Some("registry.example.com")
        );
        assert_eq!(host("  ").unwrap(), None);
        assert!(host("not a host/at all").is_err());
    }

    #[test]
    fn sealed_columns_match_what_the_plugin_seals_with() {
        use ever_one_plugin_api::Plugin;
        let plugin = super::RegistryPlugin::new();
        let column = plugin.sealed_columns()[0];
        let aad = column
            .aad_for(|c| (c == "id").then(|| "reg_1".to_owned()))
            .unwrap();
        assert_eq!(aad, super::store::aad("reg_1"));
        let key = plugin.sealed_columns()[1];
        let aad = key
            .aad_for(|c| match c {
                "workspace_id" => Some("ws_1".to_owned()),
                "kid" => Some("k1".to_owned()),
                _ => None,
            })
            .unwrap();
        assert_eq!(aad, super::sign::aad("ws_1", "k1"));
    }
}
