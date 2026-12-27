//! What a driver hands back besides a workload: the ops run inside the database process
//! (decision 2), health and metric probes, connection URLs, backup methods, plans.
//!
//! **An op holds no secret value.** Passwords reach the process as environment references the
//! target resolves just in time (H04 decision 12); a statement names them through the engine's
//! own variable syntax (`:'pw'` after psql's `\getenv pw PW`). A planted-value scan of every op is
//! part of A-H14-6.

use std::collections::BTreeMap;

use ever_one_deploy_api::workload::SecretRef;
use serde::{Deserialize, Serialize};

use crate::spec::{RoleSpec, Slot};

/// Who an op runs as inside the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpRole {
    /// The platform's admin credential (superuser on a dedicated instance).
    Admin,
    /// The logical database's owner role.
    Owner,
}

/// One thing done inside the database process, through the target's `exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum EngineOp {
    /// Statements run by the engine's own client, in one session.
    Sql {
        /// The statements, in order.
        statements: Vec<String>,
        /// Who runs them.
        as_role: OpRole,
        /// The logical database; the engine's default when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        database: Option<String>,
        /// Environment variables the session reads, by reference.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env_refs: BTreeMap<String, SecretRef>,
    },
    /// A command run in the process's container.
    Cli {
        /// The command and its arguments (never a secret).
        argv: Vec<String>,
        /// Environment variables it reads, by reference.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env_refs: BTreeMap<String, SecretRef>,
    },
}

impl EngineOp {
    /// The references the op reads.
    #[must_use]
    pub const fn env_refs(&self) -> &BTreeMap<String, SecretRef> {
        match self {
            Self::Sql { env_refs, .. } | Self::Cli { env_refs, .. } => env_refs,
        }
    }

    /// Every text the op carries (statements or arguments), for a planted-value scan.
    #[must_use]
    pub fn texts(&self) -> Vec<&str> {
        match self {
            Self::Sql { statements, .. } => statements.iter().map(String::as_str).collect(),
            Self::Cli { argv, .. } => argv.iter().map(String::as_str).collect(),
        }
    }
}

/// Where a database's references live: the secret names a driver reads its credentials from.
/// The `databases` plugin fills it (`db/<resource>/<role>`, decision 17); a driver never
/// invents a name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Credentials {
    /// The platform's admin credential.
    pub admin: Option<SecretRef>,
    /// The monitoring credential (`ever_monitor`, decision 28).
    pub monitor: Option<SecretRef>,
    /// Each role's password per slot, keyed `<database>/<role>`.
    pub roles: BTreeMap<String, RolePasswords>,
}

/// A role's two passwords, by reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolePasswords {
    /// Slot `a`'s.
    pub a: SecretRef,
    /// Slot `b`'s.
    pub b: SecretRef,
}

impl RolePasswords {
    /// The password of `slot`.
    #[must_use]
    pub const fn of(&self, slot: Slot) -> &SecretRef {
        match slot {
            Slot::A => &self.a,
            Slot::B => &self.b,
        }
    }
}

impl Credentials {
    /// The key a role's passwords are held under.
    #[must_use]
    pub fn key(database: &str, role: &str) -> String {
        format!("{database}/{role}")
    }

    /// The passwords of `role` (its logical database filled in).
    #[must_use]
    pub fn role(&self, role: &RoleSpec) -> Option<&RolePasswords> {
        self.roles.get(&Self::key(
            role.database.as_deref().unwrap_or(""),
            &role.name,
        ))
    }
}

/// What changes in a database's roles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleDiff {
    /// Roles to create.
    pub add: Vec<RoleSpec>,
    /// Roles whose limits, timeout or grants change: (before, after).
    pub change: Vec<(RoleSpec, RoleSpec)>,
    /// Roles to drop.
    pub remove: Vec<RoleSpec>,
}

impl RoleDiff {
    /// The diff that creates every role of `roles`.
    #[must_use]
    pub fn create(roles: &[RoleSpec]) -> Self {
        Self {
            add: roles.to_vec(),
            ..Self::default()
        }
    }
}

/// The two halves of a rotation (decision 18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RotateStep {
    /// Give the inactive slot's login the new password and enable it; both slots work.
    WriteInactive,
    /// Disable the old slot's login once its consumers moved and its sessions drained.
    DisableOld,
}

/// A temporary login for a person (decision 20).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TempLogin {
    /// The login (`tmp_<account>_<ulid>`).
    pub login: String,
    /// Its password, by reference.
    pub password: SecretRef,
    /// The role whose grants it gets (`ro`, or `app` with `write`).
    pub member_of: RoleSpec,
    /// Seconds until the engine itself refuses it.
    pub ttl_seconds: u32,
}

/// How a connection is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UrlMode {
    /// Straight to the engine.
    Direct,
    /// Through the pooler in transaction mode.
    Pooled,
    /// Through the pooler in session mode.
    Session,
}

/// Where a database answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    /// The host name.
    pub host: String,
    /// The port.
    pub port: u16,
}

/// A connection URL's parts; the password stays a reference, so the URL is only ever written
/// out where secrets are (the secrets backend).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlParts {
    /// `postgresql`, `redis`, `mongodb`.
    pub scheme: String,
    /// The login.
    pub user: String,
    /// The password, by reference.
    pub password: SecretRef,
    /// The host.
    pub host: String,
    /// The port.
    pub port: u16,
    /// The path (the logical database), if the engine has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Query parameters (`sslmode=require`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
}

impl UrlParts {
    /// The URL with `password` written in (only for a value that goes to the secrets backend).
    #[must_use]
    pub fn render(&self, password: &str) -> String {
        let mut url = format!(
            "{}://{}:{}@{}:{}",
            self.scheme, self.user, password, self.host, self.port
        );
        if let Some(db) = &self.database {
            url.push('/');
            url.push_str(db);
        }
        if !self.params.is_empty() {
            let query: Vec<String> = self
                .params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            url.push('?');
            url.push_str(&query.join("&"));
        }
        url
    }
}

/// How an op runs through the target's `exec`: the process it runs in, the
/// client's argv and the script the client reads on standard input. The op runner writes the
/// preamble that gives each of the op's `env_refs` its value first ([`Preamble`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpExec {
    /// The process it runs in.
    pub process: String,
    /// The client's argv: never a value, and echoing nothing it reads.
    pub argv: Vec<String>,
    /// The op's script, as the client reads it after the preamble.
    pub script: String,
    /// How a preamble line gives an environment reference its value.
    pub preamble: Preamble,
}

/// How an op's client is given a value on standard input before its script (until
/// the target's `exec` carries an environment, H04 decision 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preamble {
    /// psql's `\setenv NAME value`.
    PsqlSetenv,
    /// `NAME=value` (the fake engine's client).
    Lines,
}

impl Preamble {
    /// The line that gives `name` the `value`. The caller has checked both: a name of capitals,
    /// digits and `_`, and a value of a password's shape, which needs no quoting.
    #[must_use]
    pub fn line(self, name: &str, value: &str) -> String {
        match self {
            Self::PsqlSetenv => format!("\\setenv {name} {value}\n"),
            Self::Lines => format!("{name}={value}\n"),
        }
    }
}

/// How a database's health is read: a command run in its container exiting 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthCheck {
    /// The command (`pg_isready -q`).
    pub argv: Vec<String>,
}

/// What a parameter change needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Apply {
    /// A reload; nothing restarts.
    Reload,
    /// A restart, in the maintenance window unless "apply now".
    Restart,
}

/// A parameter change's plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigPlan {
    /// The ops that apply it.
    pub ops: Vec<EngineOp>,
    /// What it needs.
    pub apply: Apply,
}

/// The read-only statements that yield H16's series (decision 28).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricProbe {
    /// The monitoring login.
    pub login: String,
    /// Each series and the op that reads it.
    pub series: Vec<(String, EngineOp)>,
}

/// A backup method H15 runs (plan §2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupMethod {
    /// `pg_dump`, `snapshot`.
    pub id: String,
    /// Logical or a volume snapshot.
    pub kind: BackupKind,
    /// The ops that write the backup.
    pub dump: Vec<EngineOp>,
    /// The ops that restore it.
    pub restore: Vec<EngineOp>,
    /// The checks that prove a restore.
    pub verify: Vec<EngineOp>,
}

/// A backup's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackupKind {
    /// A dump the engine writes.
    Logical,
    /// A volume snapshot (H13).
    Snapshot,
}

/// A version upgrade's plan (decision 33).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradePlan {
    /// From this major.
    pub from: String,
    /// To this major.
    pub to: String,
    /// The checks before anything changes.
    pub pre_check: Vec<EngineOp>,
    /// The upgrade itself.
    pub upgrade: Vec<EngineOp>,
    /// What runs after.
    pub post: Vec<EngineOp>,
    /// The expected downtime, in seconds.
    pub downtime_seconds: u32,
}
