//! The deploy block of a resource spec (spec 031 / H10 decisions 5, 9, 12, 15): whether a source
//! change deploys the resource, its queue, its release commands and its rollout policy. Its
//! schema, `schema/deploy.schema.json`, is merged into a kind's schema like the `source` block
//! ([`crate::KindRegistration::with_deploy`]); [`DeployPolicy::of`] reads it with every default the
//! spec names.
//!
//! What a resource's environment decides (the queue default, whether the environment is
//! protected) is not in the block: [`DeployPolicy::queue_or`] and
//! [`DeployPolicy::cancel_building_in`] take it. The environment's own deploy settings (its deploy
//! windows, queue default and group concurrency, decisions 9–11) are [`EnvironmentDeploy`].

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::schema::{Problem, Schema};
use crate::window::MaintenanceWindow;

/// The schema's text.
pub const DEPLOY_SCHEMA: &str = include_str!("../schema/deploy.schema.json");

/// The field a kind's spec holds the deploy block in.
pub const FIELD: &str = "deploy";

/// Adds the `deploy` field (and the schema's definitions) to a kind's schema.
///
/// # Errors
/// A kind schema that is not an object, already declares `deploy`, or defines one of the deploy
/// schema's `$defs` names itself.
pub fn compose(kind_schema: &mut Value) -> Result<(), String> {
    crate::source::compose_block(
        kind_schema,
        DEPLOY_SCHEMA,
        FIELD,
        "How the resource is deployed (spec H10).",
        "#/$defs/deploy",
    )
}

fn compiled() -> Option<&'static Schema> {
    static SCHEMA: OnceLock<Option<Schema>> = OnceLock::new();
    SCHEMA
        .get_or_init(|| {
            serde_json::from_str(DEPLOY_SCHEMA)
                .ok()
                .and_then(|root| Schema::compile(root).ok())
        })
        .as_ref()
}

/// Every problem a deploy block has on its own (empty when it is valid).
#[must_use]
pub fn validate(block: &Value) -> Vec<Problem> {
    match compiled() {
        Some(schema) => schema.validate(block),
        None => vec![Problem::new("", "the deploy schema does not compile")],
    }
}

/// What a new pipeline does to the older ones of its resource (decision 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuePolicy {
    /// Ends every older pipeline that has not reached approval (`superseded`).
    Supersede,
    /// Up to 20 queue.
    All,
}

/// When a release command runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandPhase {
    /// Before any replica changes, while the old release serves.
    #[default]
    Pre,
    /// After the switch.
    Post,
}

/// Which deployments run a release command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandWhen {
    /// Every deployment.
    #[default]
    Every,
    /// Only a resource's first deployment.
    First,
}

/// What a failing release command does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnFailure {
    /// Ends the deployment (`pre`) or rolls it back (`post`).
    #[default]
    Fail,
    /// Recorded in the deployment's notes (`post` only).
    Continue,
}

/// A release command (decision 12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseCommand {
    /// Its name (`migrate`).
    pub name: String,
    /// When it runs.
    pub phase: CommandPhase,
    /// Which deployments run it.
    #[serde(default)]
    pub when: CommandWhen,
    /// The process whose image and configuration it uses (the first when `None`).
    #[serde(default)]
    pub process: Option<String>,
    /// The command and its arguments.
    pub command: Vec<String>,
    /// Extra variables (plain values or H09 expressions).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Its time limit.
    #[serde(default = "command_timeout")]
    pub timeout_seconds: u32,
    /// What a failure does.
    #[serde(default)]
    pub on_failure: OnFailure,
}

const fn command_timeout() -> u32 {
    600
}

/// How the target replaces the replicas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Strategy {
    /// New replicas before old ones stop.
    #[default]
    Rolling,
    /// Stop all, start all.
    Recreate,
}

/// Where a smoke check runs from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    /// From the node, to the container.
    #[default]
    Internal,
    /// From the control plane, to the resource's URL.
    Public,
}

/// A smoke check of the verification window (decision 16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmokeCheck {
    /// The path asked (`/healthz`).
    pub path: String,
    /// The route used (the resource's first when `None`).
    #[serde(default)]
    pub route: Option<String>,
    /// The port asked (internal checks).
    #[serde(default)]
    pub port: Option<u16>,
    /// The status that passes.
    #[serde(default = "expect_status")]
    pub expect_status: u16,
    /// A substring the body must contain.
    #[serde(default)]
    pub expect_body: Option<String>,
    /// Where it runs from.
    #[serde(default)]
    pub via: Via,
    /// Its time limit.
    #[serde(default = "smoke_timeout")]
    pub timeout_seconds: u32,
}

const fn expect_status() -> u16 {
    200
}

const fn smoke_timeout() -> u32 {
    10
}

/// The rollout policy (decision 15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RolloutPolicy {
    /// The strategy.
    pub strategy: Strategy,
    /// Replicas above the desired count during a rolling update.
    pub max_surge: u32,
    /// Replicas below the desired count during a rolling update.
    pub max_unavailable: u32,
    /// How long a replica is ready before it counts.
    pub min_ready_seconds: u32,
    /// How long the rollout may take.
    pub timeout_seconds: u32,
    /// How long the new release is watched after the switch.
    pub verify_seconds: u32,
    /// The smoke checks.
    pub smoke: Vec<SmokeCheck>,
    /// Whether a failed verification rolls back.
    pub auto_rollback: bool,
    /// The process that rolls out first: the others begin their rollout only once it is ready on
    /// the new release, and the rollout fails with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
}

impl Default for RolloutPolicy {
    fn default() -> Self {
        Self {
            strategy: Strategy::Rolling,
            max_surge: 1,
            max_unavailable: 0,
            min_ready_seconds: 0,
            timeout_seconds: 600,
            verify_seconds: 60,
            smoke: Vec::new(),
            auto_rollback: true,
            gate: None,
        }
    }
}

/// A resource's deploy block with its defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DeployPolicy {
    /// Whether a source change deploys the resource.
    pub auto: bool,
    /// The queue policy the block names (the environment's when `None`).
    pub queue: Option<QueuePolicy>,
    /// Whether a superseded build is cancelled (`None`: true, false on protected environments).
    pub cancel_building: Option<bool>,
    /// The release commands, in order.
    pub release_commands: Vec<ReleaseCommand>,
    /// The rollout policy.
    pub rollout: RolloutPolicy,
    /// The pre-deploy snapshot.
    pub snapshot: SnapshotPolicy,
}

/// What is snapshotted before a deployment touches the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SnapshotPolicy {
    /// Whether a snapshot is taken at all (off by default).
    pub before: bool,
    /// Of the resource's volumes.
    pub volumes: bool,
    /// Of the database its connection variables name.
    pub database: bool,
}

impl Default for SnapshotPolicy {
    fn default() -> Self {
        Self {
            before: false,
            volumes: true,
            database: true,
        }
    }
}

impl SnapshotPolicy {
    /// Whether a deployment takes a snapshot: asked for, and of something.
    #[must_use]
    pub const fn wanted(&self) -> bool {
        self.before && (self.volumes || self.database)
    }
}

impl Default for DeployPolicy {
    fn default() -> Self {
        Self {
            auto: true,
            queue: None,
            cancel_building: None,
            release_commands: Vec::new(),
            rollout: RolloutPolicy::default(),
            snapshot: SnapshotPolicy::default(),
        }
    }
}

impl DeployPolicy {
    /// The policy a resource's spec states (every default when it has no `deploy` block).
    ///
    /// # Errors
    /// A block the schema refuses, with the first problem.
    pub fn of(spec: &Value) -> Result<Self, String> {
        let Some(block) = spec.get(FIELD).filter(|b| !b.is_null()) else {
            return Ok(Self::default());
        };
        if let Some(p) = validate(block).into_iter().next() {
            return Err(format!("{FIELD}{}: {}", p.pointer, p.message));
        }
        serde_json::from_value(block.clone()).map_err(|e| format!("{FIELD}: {e}"))
    }

    /// The queue policy, or the environment's.
    #[must_use]
    pub fn queue_or(&self, environment: QueuePolicy) -> QueuePolicy {
        self.queue.unwrap_or(environment)
    }

    /// Whether a superseded pipeline's build is cancelled in an environment that is (or is not)
    /// protected.
    #[must_use]
    pub fn cancel_building_in(&self, protected: bool) -> bool {
        self.cancel_building.unwrap_or(!protected)
    }
}

/// An environment's deploy settings (decisions 9–11), kept on the environment's row under
/// `settings.deploy`. Every field is optional; [`Self::default`] is "no windows, `supersede`, five
/// pipelines at once".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EnvironmentDeploy {
    /// When automatic deploys may start (UTC, H01's window type; empty: at any time).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<MaintenanceWindow>,
    /// The queue policy of the environment's resources unless their spec names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueuePolicy>,
    /// How many pipelines a group deploy runs at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
    /// The environments (by name) a release may be promoted from into this one (decision 19);
    /// any when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_sources: Option<Vec<String>>,
}

impl EnvironmentDeploy {
    /// The key under an environment's `settings`.
    pub const KEY: &'static str = "deploy";
    /// At most this many windows.
    pub const MAX_WINDOWS: usize = 20;
    /// A group deploy's pipelines at once unless the environment says otherwise.
    pub const DEFAULT_CONCURRENCY: u32 = 5;
    /// At most this many at once.
    pub const MAX_CONCURRENCY: u32 = 20;

    /// The settings an environment's `settings` object holds (the defaults when it holds none or
    /// a block that no longer reads: the block is checked when written).
    #[must_use]
    pub fn of(settings: &Value) -> Self {
        settings
            .get(Self::KEY)
            .and_then(|d| serde_json::from_value(d.clone()).ok())
            .unwrap_or_default()
    }

    /// Refuses what the settings cannot hold, in words for a person.
    ///
    /// # Errors
    /// Too many windows, or a concurrency outside 1–20.
    pub fn check(&self) -> Result<(), String> {
        if self.windows.len() > Self::MAX_WINDOWS {
            return Err(format!(
                "deploy.windows: at most {} windows",
                Self::MAX_WINDOWS
            ));
        }
        if self
            .allowed_sources
            .as_ref()
            .is_some_and(|a| a.len() > Self::MAX_WINDOWS)
        {
            return Err(format!(
                "deploy.allowed_sources: at most {} environments",
                Self::MAX_WINDOWS
            ));
        }
        if let Some(n) = self.concurrency
            && !(1..=Self::MAX_CONCURRENCY).contains(&n)
        {
            return Err(format!(
                "deploy.concurrency: between 1 and {}",
                Self::MAX_CONCURRENCY
            ));
        }
        Ok(())
    }

    /// The queue policy the environment gives its resources.
    #[must_use]
    pub fn queue(&self) -> QueuePolicy {
        self.queue.unwrap_or(QueuePolicy::Supersede)
    }

    /// How many pipelines a group deploy runs at once.
    #[must_use]
    pub fn concurrency(&self) -> u32 {
        self.concurrency.unwrap_or(Self::DEFAULT_CONCURRENCY)
    }

    /// Whether a release of the environment `source` may be promoted into this one.
    #[must_use]
    pub fn accepts_from(&self, source: &str) -> bool {
        self.allowed_sources
            .as_ref()
            .is_none_or(|a| a.iter().any(|s| s == source))
    }

    /// Whether an automatic deploy may start at `at`: no windows, or one is open.
    #[must_use]
    pub fn open_at(&self, at: OffsetDateTime) -> bool {
        self.windows.is_empty() || self.windows.iter().any(|w| w.contains(at))
    }

    /// The input schema of the block (for the environment update action).
    #[must_use]
    pub fn schema() -> Value {
        json!({ "type": "object", "properties": {
            "windows": { "type": "array", "maxItems": Self::MAX_WINDOWS, "items": {
                "type": "object", "properties": {
                    "days": { "type": "array", "minItems": 1, "items": { "type": "string",
                        "enum": ["mon", "tue", "wed", "thu", "fri", "sat", "sun"] } },
                    "start_utc": { "type": "string", "pattern": "^[0-2][0-9]:[0-5][0-9]$" },
                    "minutes": { "type": "integer", "minimum": 1, "maximum": 1440 }
                }, "required": ["days", "start_utc", "minutes"], "additionalProperties": false } },
            "queue": { "type": "string", "enum": ["supersede", "all"] },
            "concurrency": { "type": "integer", "minimum": 1, "maximum": Self::MAX_CONCURRENCY },
            "allowed_sources": { "type": "array", "maxItems": Self::MAX_WINDOWS,
                "items": { "type": "string" },
                "description": "The environments a release may be promoted from (any when absent)" }
        }, "additionalProperties": false,
        "description": "Deploy windows (UTC), the queue default and how many pipelines a group deploy runs at once" })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        CommandPhase, CommandWhen, DEPLOY_SCHEMA, DeployPolicy, EnvironmentDeploy, OnFailure,
        QueuePolicy, Strategy, Via, compose, validate,
    };

    #[test]
    fn an_environment_without_settings_deploys_at_any_time() {
        let d = EnvironmentDeploy::of(&json!({}));
        assert_eq!(d, EnvironmentDeploy::default());
        assert_eq!(d.queue(), QueuePolicy::Supersede);
        assert_eq!(d.concurrency(), 5);
        assert!(d.open_at(time::macros::datetime!(2026-11-14 03:00 UTC)));
        assert!(d.check().is_ok());
    }

    #[test]
    fn an_environment_holds_automatic_deploys_outside_its_windows() {
        let d = EnvironmentDeploy::of(&json!({ "deploy": {
            "windows": [{ "days": ["mon", "tue", "wed", "thu"], "start_utc": "08:00", "minutes": 420 }],
            "queue": "all", "concurrency": 2
        }}));
        assert_eq!(d.queue(), QueuePolicy::All);
        assert_eq!(d.concurrency(), 2);
        // Thursday 2026-11-12 10:00 UTC is inside; Saturday is not.
        assert!(d.open_at(time::macros::datetime!(2026-11-12 10:00 UTC)));
        assert!(!d.open_at(time::macros::datetime!(2026-11-14 10:00 UTC)));
        assert!(!d.open_at(time::macros::datetime!(2026-11-12 15:00 UTC)));
        // It writes back as it was read.
        let again: EnvironmentDeploy =
            serde_json::from_value(serde_json::to_value(&d).unwrap()).unwrap();
        assert_eq!(again, d);
    }

    #[test]
    fn environment_settings_refuse_what_they_cannot_hold() {
        let many = EnvironmentDeploy {
            concurrency: Some(0),
            ..EnvironmentDeploy::default()
        };
        assert!(many.check().unwrap_err().contains("concurrency"));
        assert!(
            serde_json::from_value::<EnvironmentDeploy>(json!({ "queue": "sometimes" })).is_err()
        );
        assert!(serde_json::from_value::<EnvironmentDeploy>(json!({ "window": [] })).is_err());
        // A block that no longer reads is the defaults (it was checked when written).
        assert_eq!(
            EnvironmentDeploy::of(&json!({ "deploy": { "queue": 3 } })),
            EnvironmentDeploy::default()
        );
    }
    use crate::schema::Schema;

    fn problems(block: &Value) -> Vec<String> {
        validate(block).iter().map(ToString::to_string).collect()
    }

    #[test]
    fn the_schema_compiles() {
        let root: Value = serde_json::from_str(DEPLOY_SCHEMA).unwrap();
        Schema::compile(root).unwrap();
    }

    #[test]
    fn valid_blocks_pass_and_read_with_their_defaults() {
        let full = json!({
            "auto": false, "queue": "all", "cancel_building": false,
            "release_commands": [
                { "name": "migrate", "phase": "pre", "command": ["ever-ops", "migrate"],
                  "env": { "DATABASE_URL": "${{ db.owner_url }}" }, "timeout_seconds": 900 },
                { "name": "seed", "phase": "post", "when": "first", "process": "web",
                  "command": ["./seed"], "on_failure": "continue" }
            ],
            "rollout": { "strategy": "recreate", "max_surge": 0, "max_unavailable": 1,
                         "min_ready_seconds": 5, "timeout_seconds": 1200, "verify_seconds": 0,
                         "smoke": [{ "path": "/healthz" },
                                   { "path": "/", "via": "public", "expect_status": 301,
                                     "expect_body": "ok", "timeout_seconds": 5 }],
                         "auto_rollback": false, "gate": "migrate" }
        });
        for block in [json!({}), full.clone()] {
            assert_eq!(problems(&block), Vec::<String>::new(), "{block}");
        }
        let p = DeployPolicy::of(&json!({ "image": "x", "deploy": full })).unwrap();
        assert!(!p.auto);
        assert_eq!(p.queue_or(QueuePolicy::Supersede), QueuePolicy::All);
        assert!(!p.cancel_building_in(false));
        let [migrate, seed] = p.release_commands.as_slice() else {
            panic!("{:?}", p.release_commands)
        };
        assert_eq!(
            (
                migrate.phase,
                migrate.when,
                migrate.timeout_seconds,
                migrate.on_failure
            ),
            (CommandPhase::Pre, CommandWhen::Every, 900, OnFailure::Fail)
        );
        assert_eq!(
            (seed.phase, seed.when, seed.timeout_seconds, seed.on_failure),
            (
                CommandPhase::Post,
                CommandWhen::First,
                600,
                OnFailure::Continue
            )
        );
        assert_eq!(p.rollout.strategy, Strategy::Recreate);
        assert_eq!(
            (
                p.rollout.smoke[0].expect_status,
                p.rollout.smoke[0].via,
                p.rollout.smoke[0].timeout_seconds
            ),
            (200, Via::Internal, 10)
        );
        assert_eq!(p.rollout.smoke[1].via, Via::Public);
        assert_eq!(p.rollout.gate.as_deref(), Some("migrate"));
        assert_eq!(DeployPolicy::default().rollout.gate, None);
    }

    #[test]
    fn a_snapshot_is_taken_only_when_asked_and_of_something() {
        let p = DeployPolicy::of(&json!({ "deploy": { "snapshot": { "before": true } } })).unwrap();
        assert!(p.snapshot.wanted() && p.snapshot.volumes && p.snapshot.database);
        let p = DeployPolicy::of(&json!({ "deploy": { "snapshot": {
            "before": true, "volumes": false, "database": false } } }))
        .unwrap();
        assert!(!p.snapshot.wanted(), "nothing to snapshot");
        assert!(
            DeployPolicy::of(&json!({ "deploy": { "snapshot": { "before": "yes" } } })).is_err()
        );
        assert!(DeployPolicy::of(&json!({ "deploy": { "snapshot": { "disks": true } } })).is_err());
    }

    #[test]
    fn a_spec_without_a_block_has_every_default() {
        for spec in [
            json!({ "image": "x" }),
            json!({ "deploy": null }),
            json!({ "deploy": {} }),
        ] {
            let p = DeployPolicy::of(&spec).unwrap();
            assert_eq!(p, DeployPolicy::default());
            assert!(p.auto);
            assert!(!p.snapshot.wanted(), "no snapshot unless asked");
            assert_eq!(p.queue_or(QueuePolicy::Supersede), QueuePolicy::Supersede);
            assert!(p.cancel_building_in(false));
            assert!(!p.cancel_building_in(true));
            assert_eq!(
                (
                    p.rollout.max_surge,
                    p.rollout.max_unavailable,
                    p.rollout.timeout_seconds
                ),
                (1, 0, 600)
            );
            assert_eq!(
                (p.rollout.verify_seconds, p.rollout.auto_rollback),
                (60, true)
            );
        }
    }

    #[test]
    fn refused_blocks_say_why() {
        let cases = [
            (json!({ "queue": "newest" }), "/queue: must be one of"),
            (json!({ "auto": "yes" }), "/auto"),
            (json!({ "retries": 3 }), "unknown field `retries`"),
            (
                json!({ "release_commands": [{ "name": "migrate", "phase": "pre" }] }),
                "/release_commands/0",
            ),
            (
                json!({ "release_commands": [{ "name": "Migrate", "phase": "pre", "command": ["x"] }] }),
                "/release_commands/0/name",
            ),
            (
                json!({ "release_commands": [{ "name": "m", "phase": "pre", "command": ["x"], "timeout_seconds": 7200 }] }),
                "/release_commands/0/timeout_seconds",
            ),
            (
                json!({ "release_commands": [{ "name": "m", "phase": "pre", "command": [] }] }),
                "/release_commands/0/command",
            ),
            (
                json!({ "rollout": { "timeout_seconds": 5 } }),
                "/rollout/timeout_seconds",
            ),
            (
                json!({ "rollout": { "verify_seconds": 3600 } }),
                "/rollout/verify_seconds",
            ),
            (
                json!({ "rollout": { "strategy": "canary" } }),
                "/rollout/strategy",
            ),
            (
                json!({ "rollout": { "smoke": [{ "path": "healthz" }] } }),
                "/rollout/smoke/0/path",
            ),
            (
                json!({ "rollout": { "smoke": [{ "path": "/", "via": "edge" }] } }),
                "/rollout/smoke/0/via",
            ),
            (
                json!({ "rollout": { "smoke": [{ "path": "/" }, { "path": "/" }, { "path": "/" },
                                               { "path": "/" }, { "path": "/" }, { "path": "/" }] } }),
                "/rollout/smoke",
            ),
            (json!({ "rollout": { "gate": "Migrate" } }), "/rollout/gate"),
            (json!("auto"), "expected"),
        ];
        for (block, want) in cases {
            let got = problems(&block);
            assert!(
                got.iter().any(|p| p.contains(want)),
                "{block}: want {want:?} in {got:?}"
            );
        }
        let err = DeployPolicy::of(&json!({ "deploy": { "queue": "newest" } })).unwrap_err();
        assert!(err.starts_with("deploy/queue"), "{err}");
    }

    #[test]
    fn a_kind_schema_gains_the_field() {
        let mut kind = json!({ "type": "object", "additionalProperties": false,
                               "properties": { "image": { "type": "string" } } });
        compose(&mut kind).unwrap();
        let schema = Schema::compile(kind.clone()).unwrap();
        assert_eq!(
            schema.validate(&json!({ "image": "x", "deploy": { "queue": "all" } })),
            [] as [crate::schema::Problem; 0]
        );
        let bad = schema.validate(&json!({ "deploy": { "queue": 1 } }));
        assert!(
            bad.iter().any(|p| p.pointer.starts_with("/deploy")),
            "{bad:?}"
        );
        assert!(
            compose(&mut kind)
                .unwrap_err()
                .contains("declares `deploy`")
        );
        // Both blocks compose into one schema.
        let mut both = json!({ "type": "object", "additionalProperties": false, "properties": {} });
        crate::source::compose(&mut both).unwrap();
        compose(&mut both).unwrap();
        let schema = Schema::compile(both).unwrap();
        assert_eq!(
            schema.validate(&json!({ "source": { "kind": "none" }, "deploy": {} })),
            [] as [crate::schema::Problem; 0]
        );
    }
}
