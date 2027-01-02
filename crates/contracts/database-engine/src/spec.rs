//! A `database` resource's spec as drivers read it (decisions 12, 14–17, 19, 24–27): the engine,
//! its size, its logical databases and roles, and the variables a linked resource receives.
//!
//! The `databases` plugin validates the JSON against the kind's schema first; these types read
//! what it accepted. Fields a later spec adds default, so an older spec reads as it did.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A `database` resource's spec.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbSpec {
    /// The engine (`postgres`, `valkey`).
    pub engine: String,
    /// The major version; the catalogue's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The flavour; the catalogue's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flavour: Option<String>,
    /// CPU in thousandths of a core; the catalogue's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_millis: Option<u32>,
    /// Memory in MiB; the catalogue's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,
    /// Storage in GiB; the catalogue's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_gib: Option<u32>,
    /// Storage in MiB, as the kind's first, provisional schema had it (read when `storage_gib` is
    /// absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_mib: Option<u32>,
    /// `dedicated` (an instance of its own) or `attach` (a logical database in an existing
    /// cluster, decision 12).
    #[serde(default)]
    pub mode: Mode,
    /// `attach`: the cluster attached into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach_cluster: Option<String>,
    /// The logical database's name, as the kind's first schema had it (one database).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// The logical databases (decision 14); one named after the resource when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<LogicalSpec>,
    /// The roles (decision 15); `owner` and `app` on each logical database when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<RoleSpec>,
    /// The variable a linked resource receives for a role's URL (`{ "worker": "WORKER_URL" }`,
    /// decision 19).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub url_vars: BTreeMap<String, String>,
    /// Engine parameters (decision 24).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, Value>,
    /// The connection pooler (decision 27; off by default, Q-H14-10).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pooler: bool,
    /// A custom image (decision 7: the workspace's own targets only, after a probe).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_override: Option<String>,
    /// SQL run once at creation as `owner` (decision 26).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_sql: Option<String>,
    /// Turn read-only near a full disk (decision 29; on by default).
    #[serde(default = "yes")]
    pub disk_guard: bool,
    /// The app (by its resource's name) this database was made for, whose own network it joins
    /// on a server beside its environment's, so that app's helpers reach it (spec 089 / H68
    /// decision 12); the App document's import sets it. Absent: the environment's network alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_network: Option<String>,
}

const fn yes() -> bool {
    true
}

/// Where a database's data lives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// An instance of its own.
    #[default]
    Dedicated,
    /// A logical database and roles in an existing cluster.
    Attach,
}

/// One logical database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogicalSpec {
    /// Its name (`[a-z_][a-z0-9_]{0,62}`).
    pub name: String,
    /// Extensions enabled in it (decision 25).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
}

/// What a role may do (decision 15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoleKind {
    /// Owns the schema; DDL.
    Owner,
    /// The application: DML.
    App,
    /// Background work: DML, a limit of its own.
    Worker,
    /// Read-only.
    Ro,
    /// Explicit grants.
    Custom,
}

impl RoleKind {
    /// The kind as its word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::App => "app",
            Self::Worker => "worker",
            Self::Ro => "ro",
            Self::Custom => "custom",
        }
    }

    /// The connection limit when none is named: owner 5, app 20, worker 10, ro 5, custom 5.
    #[must_use]
    pub const fn default_conn_limit(self) -> u32 {
        match self {
            Self::App => 20,
            Self::Worker => 10,
            Self::Owner | Self::Ro | Self::Custom => 5,
        }
    }

    /// The statement timeout when none is named: 60 s for `app` and `ro`, none otherwise.
    #[must_use]
    pub const fn default_statement_timeout_ms(self) -> Option<u32> {
        match self {
            Self::App | Self::Ro => Some(60_000),
            Self::Owner | Self::Worker | Self::Custom => None,
        }
    }
}

/// One role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleSpec {
    /// Its name within the logical database (`app`, `reporting`).
    pub name: String,
    /// What it may do.
    pub kind: RoleKind,
    /// The logical database it belongs to; the first one when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Concurrent connections; the kind's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conn_limit: Option<u32>,
    /// The statement timeout in milliseconds; the kind's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement_timeout_ms: Option<u32>,
    /// `custom`: the grants, in the engine's words (`SELECT ON orders`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<String>,
    /// Rotate every so many days (decision 18; off when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_days: Option<u32>,
}

impl RoleSpec {
    /// A role of `kind` named after it, with the kind's defaults.
    #[must_use]
    pub fn of(kind: RoleKind) -> Self {
        Self {
            name: kind.as_str().to_owned(),
            kind,
            database: None,
            conn_limit: None,
            statement_timeout_ms: None,
            grants: Vec::new(),
            rotation_days: None,
        }
    }

    /// The connection limit in force.
    #[must_use]
    pub fn conn_limit(&self) -> u32 {
        self.conn_limit
            .unwrap_or_else(|| self.kind.default_conn_limit())
    }

    /// The statement timeout in force.
    #[must_use]
    pub fn statement_timeout_ms(&self) -> Option<u32> {
        self.statement_timeout_ms
            .or_else(|| self.kind.default_statement_timeout_ms())
    }
}

/// One of a role's two logins (decision 16): rotation writes the inactive one, moves the
/// consumers to it, then disables the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Slot {
    /// The first login.
    A,
    /// The second login.
    B,
}

impl Slot {
    /// The other slot.
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    /// The slot as its suffix letter.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }
}

/// A role's engine names (decision 16): roles are instance-wide, so the group is
/// `<database>_<role>` and its logins `<group>_a` and `<group>_b`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleNames {
    /// The group that holds the grants (never logs in where the engine has groups).
    pub group: String,
    /// The login of slot `a`.
    pub login_a: String,
    /// The login of slot `b`.
    pub login_b: String,
}

impl RoleNames {
    /// The names of `role` in logical database `database`.
    #[must_use]
    pub fn of(database: &str, role: &str) -> Self {
        let group = format!("{database}_{role}");
        Self {
            login_a: format!("{group}_a"),
            login_b: format!("{group}_b"),
            group,
        }
    }

    /// The login of `slot`.
    #[must_use]
    pub fn login(&self, slot: Slot) -> &str {
        match slot {
            Slot::A => &self.login_a,
            Slot::B => &self.login_b,
        }
    }
}

impl DbSpec {
    /// A spec of `engine` with every default.
    #[must_use]
    pub fn of(engine: impl Into<String>) -> Self {
        Self {
            engine: engine.into(),
            version: None,
            flavour: None,
            cpu_millis: None,
            memory_mib: None,
            storage_gib: None,
            size_mib: None,
            mode: Mode::default(),
            attach_cluster: None,
            database: None,
            databases: Vec::new(),
            roles: Vec::new(),
            url_vars: BTreeMap::new(),
            params: BTreeMap::new(),
            pooler: false,
            image_override: None,
            init_sql: None,
            disk_guard: true,
            app_network: None,
        }
    }

    /// The logical databases in force: the listed ones, else one named `database` or after
    /// `resource` (a resource name with `-` becomes `_`).
    #[must_use]
    pub fn logical(&self, resource: &str) -> Vec<LogicalSpec> {
        if !self.databases.is_empty() {
            return self.databases.clone();
        }
        let name = self
            .database
            .clone()
            .unwrap_or_else(|| resource.replace('-', "_"));
        vec![LogicalSpec {
            name,
            extensions: Vec::new(),
        }]
    }

    /// The roles in force, each with its logical database filled in: the listed ones, else
    /// `owner` and `app` on every logical database.
    #[must_use]
    pub fn roles_in_force(&self, resource: &str) -> Vec<RoleSpec> {
        let logical = self.logical(resource);
        let first = logical.first().map(|l| l.name.clone()).unwrap_or_default();
        if self.roles.is_empty() {
            return logical
                .iter()
                .flat_map(|l| {
                    [RoleKind::Owner, RoleKind::App].map(|kind| RoleSpec {
                        database: Some(l.name.clone()),
                        ..RoleSpec::of(kind)
                    })
                })
                .collect();
        }
        self.roles
            .iter()
            .map(|r| RoleSpec {
                database: Some(r.database.clone().unwrap_or_else(|| first.clone())),
                ..r.clone()
            })
            .collect()
    }

    /// Storage in GiB as written (`storage_gib`, else `size_mib` rounded up), when written.
    #[must_use]
    pub fn storage_gib_written(&self) -> Option<u32> {
        self.storage_gib
            .or_else(|| self.size_mib.map(|mib| mib.div_ceil(1024)))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{DbSpec, RoleKind, RoleNames, Slot};

    /// Decisions 14–16: one logical database named after the resource by default, `owner` and
    /// `app` on it, the kinds' limits and timeouts, role names unique per logical database.
    #[test]
    fn defaults_and_names_follow_the_decisions() {
        let spec: DbSpec = serde_json::from_value(json!({ "engine": "postgres" })).unwrap();
        assert!(spec.disk_guard && !spec.pooler);
        let logical = spec.logical("main-db");
        assert_eq!(logical[0].name, "main_db");
        let roles = spec.roles_in_force("main-db");
        assert_eq!(
            roles
                .iter()
                .map(|r| (r.name.as_str(), r.database.as_deref(), r.conn_limit()))
                .collect::<Vec<_>>(),
            [("owner", Some("main_db"), 5), ("app", Some("main_db"), 20)]
        );
        assert_eq!(roles[1].statement_timeout_ms(), Some(60_000));
        assert_eq!(roles[0].statement_timeout_ms(), None);

        // Ever Ops' four roles on two logical databases: names never collide.
        let spec: DbSpec = serde_json::from_value(json!({
            "engine": "postgres",
            "databases": [{ "name": "shop" }, { "name": "crm" }],
            "roles": [
                { "name": "owner", "kind": "owner" }, { "name": "app", "kind": "app" },
                { "name": "worker", "kind": "worker", "conn_limit": 3 },
                { "name": "ro", "kind": "ro", "database": "crm" }],
            "url_vars": { "worker": "EVER_OPS_WORKER_DATABASE_URL" }
        }))
        .unwrap();
        let roles = spec.roles_in_force("x");
        assert_eq!(roles[2].conn_limit(), 3);
        assert_eq!(roles[3].database.as_deref(), Some("crm"));
        assert_eq!(roles[0].database.as_deref(), Some("shop"));
        let shop = RoleNames::of("shop", "app");
        let crm = RoleNames::of("crm", "app");
        assert_ne!(shop.group, crm.group);
        assert_eq!(shop.login(Slot::B), "shop_app_b");
        assert_eq!(Slot::A.other(), Slot::B);
        assert_eq!(RoleKind::Worker.default_conn_limit(), 10);
    }

    /// The kind's first, provisional fields still read: `size_mib` and `database`.
    #[test]
    fn the_provisional_fields_still_read() {
        let spec: DbSpec = serde_json::from_value(
            json!({ "engine": "postgres", "size_mib": 1500, "database": "legacy" }),
        )
        .unwrap();
        assert_eq!(spec.storage_gib_written(), Some(2));
        assert_eq!(spec.logical("whatever")[0].name, "legacy");
        assert!(
            serde_json::from_value::<DbSpec>(json!({ "engine": "postgres", "nope": 1 })).is_err()
        );
    }
}
