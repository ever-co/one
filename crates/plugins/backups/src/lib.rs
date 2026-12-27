//! `backups` — backups and restore (spec 036 / H15).
//!
//! The plugin owns the `p_backups` catalogue (plan §1): destinations, keys, policies, backups,
//! copies, verifications and restores. Destination providers are plugins in the
//! [`BackupDestinations`] registry (`backup-s3`, `backup-fs`, `backup-fake`): this plugin depends
//! on none of them, and none on it. It answers the backups-first gate ([`BackupProofs`],
//! decision 22) for every other spec.
//!
//! What exists so far: destinations (added only after their check passes, credentials sealed),
//! the workspace's backup key and its rotation (decision 16), and the gate's prover. Runs,
//! verification, policies and restores follow.
//!
//! Permissions: `backups:read`, `backups:write`, `backups:delete`, and `backups:keys` (a key's
//! mode and rotation; level `admin`).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod destinations;
pub mod keys;
pub mod proofs;
pub mod run;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_backup_api::{BackupDestinations, BackupProofs, BackupSources, PhysicalProofs};
use ever_one_crypto::Sealer;
use ever_one_plugin_api::{
    Action, Capability, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration, SealedColumn,
};
use sqlx::PgPool;

/// Reading backups, destinations and keys.
pub const READ: &str = "backups:read";
/// Adding and checking destinations; running backups.
pub const WRITE: &str = "backups:write";
/// Removing destinations and backups.
pub const DELETE: &str = "backups:delete";
/// A backup key's mode and rotation (decision 16; level `admin`).
pub const KEYS: &str = "backups:keys";

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("backups"),
    name: "Backups",
    version: "0.1.0",
    description: "Backups and restore: destinations, keys, policies, verified backups and the backups-first gate.",
    capabilities: &[Capability::DbOwnSchema, Capability::ProgramsRun],
    permissions: &[READ, WRITE, DELETE, KEYS],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_201_200_000,
    name: "backups",
    sql: include_str!("../migrations/20261201200000_backups.sql"),
}];

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    sealer: Option<Arc<Sealer>>,
    registry: BackupDestinations,
    /// What runs need (`backups.run`).
    runs: run::Runs,
    /// Starts `backups.run`; `None` without the programs engine.
    starter: Option<ever_one_programs::Starter>,
}

/// The plugin.
#[derive(Default)]
pub struct BackupsPlugin {
    deps: OnceLock<Deps>,
}

impl BackupsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for BackupsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_backups",
            migrations: MIGRATIONS,
        })
    }

    fn hosting_verbs(&self) -> bool {
        true
    }

    /// `backups:keys` needs `admin`: a key's mode decides who can decrypt the workspace's backups.
    fn extra_verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("keys", "admin")]
    }

    /// A destination's credentials and a key's identity (plan §1).
    fn sealed_columns(&self) -> &'static [SealedColumn] {
        &[
            SealedColumn {
                table: "p_backups.destinations",
                column: "credentials_sealed",
                key: &["id"],
                aad: "backups:destination:{id}",
                seals_plain: false,
            },
            SealedColumn {
                table: "p_backups.keys",
                column: "identity_sealed",
                key: &["id"],
                aad: "backups:key:{id}",
                seals_plain: false,
            },
        ]
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        let Some(d) = self.deps.get() else {
            return Vec::new();
        };
        let mut all: Vec<Arc<dyn Action>> = vec![
            Arc::new(destinations::Add {
                pool: d.pool.clone(),
                sealer: d.sealer.clone(),
                registry: d.registry.clone(),
            }),
            Arc::new(destinations::List {
                pool: d.pool.clone(),
            }),
            Arc::new(destinations::Check {
                pool: d.pool.clone(),
                sealer: d.sealer.clone(),
                registry: d.registry.clone(),
            }),
            Arc::new(destinations::Remove {
                pool: d.pool.clone(),
            }),
            Arc::new(destinations::Presets {
                registry: d.registry.clone(),
            }),
            Arc::new(keys::List {
                pool: d.pool.clone(),
                sealer: d.sealer.clone(),
            }),
            Arc::new(keys::Rotate {
                pool: d.pool.clone(),
                sealer: d.sealer.clone(),
            }),
        ];
        if let Some(starter) = d.starter.clone() {
            all.push(Arc::new(run::RunNow {
                pool: d.pool.clone(),
                sealer: d.sealer.clone(),
                starter,
            }));
        }
        all
    }

    /// `backups.run` runs on the core's programs engine.
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Programs]
    }

    /// `backups.run` (decision 13).
    fn programs(&self) -> Vec<Arc<dyn ever_one_plugin_api::ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| {
                vec![ever_one_programs::contribute(run::BackupRun(
                    d.runs.clone(),
                ))]
            })
            .unwrap_or_default()
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let pool = r.require::<PgPool>(MANIFEST.id)?;
        // Decision 22: the gate's prover; this plugin's copy of the slot is the provider's.
        if let Some(proofs) = r.get::<BackupProofs>() {
            proofs
                .install(Arc::new(proofs::CatalogProver {
                    pool: pool.clone(),
                    physical: r.get::<PhysicalProofs>().unwrap_or_default(),
                }))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let sealer = r.get::<Arc<Sealer>>();
        let registry = r.get::<BackupDestinations>().unwrap_or_default();
        let _ = self.deps.set(Deps {
            runs: run::Runs {
                pool: pool.clone(),
                sealer: sealer.clone(),
                registry: registry.clone(),
                sources: r.get::<BackupSources>().unwrap_or_default(),
                targets: r
                    .get::<ever_one_deploy_api::workload_target::WorkloadTargets>()
                    .unwrap_or_default(),
                directory: r
                    .get::<ever_one_deploy_api::workload_target::TargetDirectory>()
                    .unwrap_or_default(),
            },
            starter: r.get::<ever_one_programs::Starter>(),
            pool,
            sealer,
            registry,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests;
