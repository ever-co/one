//! `volumes` — persistent data for every workload (spec 034 / H13).
//!
//! The plugin owns the `volume` resource kind ([`kind::VOLUME`], decision 2), which replaces the
//! `resources` plugin's provisional one when both are present, and the `p_volumes` schema (plan
//! §1): a row per volume (its driver, pool or class, size, access, encryption with its key sealed,
//! IO limits, state and usage), its snapshots, its transfers (tickets stored as hashes only), the
//! nodes' storage pools, and the index of who mounts what.
//!
//! Creating and growing a volume is desired state, rolled out by H03 like any resource. What is
//! not (snapshots, restores, moves, clones, key rotation, deleting data) goes through the
//! `VolumeTarget` seam of the `deploy` contract, driven by this plugin's programs: today
//! `volumes.snapshot`, `volumes.snapshot_delete`, `volumes.restore` and `volumes.reset`
//! ([`programs`]), started by the actions of the same names; `volumes.destroy` ([`destroy`]),
//! started when a volume resource is purged; and the hourly expiry pass ([`expiry`]).
//!
//! Permissions: `volumes:read` (metadata), `volumes:write` (snapshot, clone), `volumes:manage`
//! (restore, move, rekey, reencrypt, reset, adopt, pools), and `volumes:bind` (creating a bind
//! volume, off for members by default).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod actions;
pub mod destroy;
pub mod expiry;
mod keys;
pub mod kind;
mod placed;
pub mod programs;
pub mod rotation;
pub mod snapshots;
pub mod usage;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_deploy_api::pipeline::DeployRequests;
use ever_one_deploy_api::volume_target::VolumeTargets;
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_plugin_api::{
    Action, Capability, CoreAccess, EventConsumer, JobHandler, Migration, MigrationSet, Plugin,
    PluginContext, PluginError, PluginId, PluginManifest, PluginResult, ProgramDefinition,
    Registrar, Registration, Schedule, SealedColumn,
};
use ever_one_programs::Starter;
use ever_one_resources_api::{ResourceKinds, ResourceSpecs};

/// Reading volumes' metadata.
pub const READ: &str = "volumes:read";

/// Taking snapshots and clones.
pub const WRITE: &str = "volumes:write";

/// Restores, moves, key rotation, resets, adoption and storage pools.
pub const MANAGE: &str = "volumes:manage";

/// Creating a bind volume (a host path on a BYO node).
pub const BIND: &str = "volumes:bind";

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("volumes"),
    name: "Volumes",
    version: "0.1.0",
    description: "Volumes and storage: the volume resource kind, snapshots, moves, clones and encryption at rest.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::ProgramsRun,
    ],
    permissions: &[READ, WRITE, MANAGE, BIND],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_116_100_000,
        name: "volumes",
        sql: include_str!("../migrations/20261116100000_volumes.sql"),
    },
    Migration {
        version: 20_261_122_100_000,
        name: "volume_key_rotation",
        sql: include_str!("../migrations/20261122100000_volume_key_rotation.sql"),
    },
    Migration {
        version: 20_261_201_100_000,
        name: "volume_usage_level",
        sql: include_str!("../migrations/20261201100000_volume_usage_level.sql"),
    },
];

/// The plugin.
#[derive(Default)]
pub struct VolumesPlugin {
    /// What the actions, programs and the expiry pass need, once started (and on).
    deps: OnceLock<actions::Deps>,
}

impl std::fmt::Debug for VolumesPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumesPlugin")
            .field("started", &self.deps.get().is_some())
            .finish()
    }
}

impl VolumesPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            deps: OnceLock::new(),
        }
    }
}

#[async_trait]
impl Plugin for VolumesPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_volumes",
            migrations: MIGRATIONS,
        })
    }

    fn hosting_verbs(&self) -> bool {
        true
    }

    /// `volumes:bind` comes with the `admin` level only, so members cannot mount a host path
    /// unless someone grants it.
    fn extra_verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("bind", "admin")]
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        // No pages yet.
        Ok(Vec::new())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        // `{"enabled": false}` turns the plugin off in a build that has it: the provisional kind
        // of the `resources` plugin stands in, as in a build without it.
        if !enabled(cx.config()) {
            return Ok(());
        }
        // Without the resource model there is no kind to register: the schema still migrates.
        if let Some(kinds) = cx.resources().get::<ResourceKinds>() {
            kinds
                .register(kind::VOLUME)
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Encrypted volumes' keys (decision 19), leased just in time to their node.
        let r = cx.resources();
        if let (Some(slot), Some(pool), Some(sealer)) = (
            r.get::<ever_one_deploy_api::volume_target::VolumeKeys>(),
            r.get::<sqlx::PgPool>(),
            r.get::<std::sync::Arc<ever_one_crypto::Sealer>>(),
        ) {
            slot.register(std::sync::Arc::new(keys::KeyStore { pool, sealer }))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Snapshots through the volume's target (decision 25), as programs.
        if let Some(pool) = r.get::<sqlx::PgPool>() {
            let lookup = placed::Lookup {
                pool: pool.clone(),
                specs: r.get::<ResourceSpecs>().unwrap_or_default(),
                directory: r.get::<TargetDirectory>().unwrap_or_default(),
                targets: r.get::<VolumeTargets>().unwrap_or_default(),
            };
            let _ = self.deps.set(actions::Deps {
                snapshots: snapshots::Snapshots::new(pool.clone()),
                pool,
                starter: r.get::<Starter>(),
                deploys: r.get::<DeployRequests>().unwrap_or_default(),
                lookup,
            });
        }
        Ok(())
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        &[CoreAccess::Programs]
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }

    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    ever_one_programs::contribute(programs::Take {
                        lookup: d.lookup.clone(),
                        snapshots: d.snapshots.clone(),
                    }),
                    ever_one_programs::contribute(programs::Delete {
                        lookup: d.lookup.clone(),
                        snapshots: d.snapshots.clone(),
                    }),
                    ever_one_programs::contribute(programs::Restore {
                        lookup: d.lookup.clone(),
                        snapshots: d.snapshots.clone(),
                        deploys: d.deploys.clone(),
                    }),
                    ever_one_programs::contribute(programs::Reset(programs::Restore {
                        lookup: d.lookup.clone(),
                        snapshots: d.snapshots.clone(),
                        deploys: d.deploys.clone(),
                    })),
                    ever_one_programs::contribute(destroy::Destroy {
                        lookup: d.lookup.clone(),
                        snapshots: d.snapshots.clone(),
                    }),
                ]
            })
            .unwrap_or_default()
    }

    /// `volumes.destroy`'s trigger: a volume's deletion, restoration and purge.
    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![Arc::new(destroy::Watcher {
                    lookup: d.lookup.clone(),
                    starter: d.starter.clone(),
                }) as Arc<dyn EventConsumer>]
            })
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(expiry::Expire {
                        lookup: d.lookup.clone(),
                        snapshots: d.snapshots.clone(),
                    }) as Arc<dyn JobHandler>,
                    Arc::new(usage::Usage {
                        lookup: d.lookup.clone(),
                    }),
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        if self.deps.get().is_none() {
            return Vec::new();
        }
        vec![
            Schedule {
                kind: expiry::EXPIRE_JOB,
                every: expiry::EVERY,
                payload: serde_json::json!({}),
            },
            Schedule {
                kind: usage::USAGE_JOB,
                every: usage::EVERY,
                payload: serde_json::json!({}),
            },
        ]
    }

    fn sealed_columns(&self) -> &'static [SealedColumn] {
        // A volume's LUKS key (decision 19) and a rotation's next one (decision 21), so
        // `ever-one reseal` re-seals them with the ring.
        &[
            SealedColumn {
                table: "p_volumes.volumes",
                column: "key_sealed",
                key: &["resource_id"],
                aad: "volumes:{resource_id}:{key_version}",
                seals_plain: false,
            },
            SealedColumn {
                table: "p_volumes.volumes",
                column: "key_next_sealed",
                key: &["resource_id"],
                aad: "volumes:{resource_id}:{key_next_version}",
                seals_plain: false,
            },
        ]
    }
}

/// Whether the plugin's settings leave it on (the default).
fn enabled(config: &serde_json::Value) -> bool {
    config
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_on_unless_its_settings_say_off() {
        assert!(enabled(&serde_json::json!({})));
        assert!(enabled(&serde_json::Value::Null));
        assert!(enabled(&serde_json::json!({ "enabled": true })));
        assert!(!enabled(&serde_json::json!({ "enabled": false })));
    }

    #[test]
    fn the_manifest_names_the_permissions_of_spec_section_5() {
        assert_eq!(MANIFEST.permissions, [READ, WRITE, MANAGE, BIND]);
        let plugin = VolumesPlugin::new();
        // Every token is a hosting verb or the declared extra one.
        for token in MANIFEST.permissions {
            let verb = token.strip_prefix("volumes:").unwrap();
            assert!(
                ever_one_core::access::HOSTING_VERBS.contains(&verb)
                    || plugin.extra_verbs().iter().any(|(v, _)| *v == verb),
                "{token}"
            );
        }
        assert_eq!(plugin.extra_verbs(), [("bind", "admin")]);
        assert_eq!(plugin.migrations().unwrap().schema, "p_volumes");
        let [sealed, next] = plugin.sealed_columns() else {
            panic!("the current key and a rotation's next one")
        };
        assert_eq!(next.aad_columns(), ["resource_id", "key_next_version"]);
        assert_eq!(sealed.aad_columns(), ["resource_id", "key_version"]);
        let aad = sealed.aad_for(|c| Some(if c == "resource_id" { "res_1" } else { "2" }.into()));
        assert_eq!(aad.as_deref(), Some("volumes:res_1:2"));
    }

    #[test]
    fn the_migration_has_the_plans_tables() {
        let sql = MIGRATIONS[0].sql;
        for table in ["volumes", "snapshots", "transfers", "pools", "mounts"] {
            assert!(
                sql.contains(&format!("CREATE TABLE IF NOT EXISTS p_volumes.{table} (")),
                "{table}"
            );
        }
        // Tickets are hashes only (decision 30).
        assert!(sql.contains("ticket_hash") && !sql.contains("ticket_secret"));
    }
}
