//! Per-plugin database roles (spec 010; security walkthrough §6 item 21).
//!
//! In the default mode, `off`, one login does everything, exactly as before this module existed,
//! and nothing here runs. In the role modes each plugin gets two `NOLOGIN` roles:
//!
//! - an **owner** (`one_owner_<id>`) that owns its schema `p_<id>` and everything in it, and that
//!   only the migrator can act as, by `SET ROLE`;
//! - an **app** role (`one_app_<id>`) holding what its code may do at run time: DML on its own
//!   tables, the base grants every plugin needs on the core tables, and the core groups it
//!   declares ([`CoreAccess`]). Never `TRUNCATE`, `REFERENCES` or `TRIGGER`.
//!
//! The core tables belong to `one_owner_core`; the core runtime's rights are `one_app_core`'s.
//! The running server connects through **login** roles that hold nothing themselves and inherit
//! app roles (`WITH INHERIT TRUE, SET FALSE`), so no SQL on a connection can take on another
//! identity: `split` has one login for everything (`one_login_all`), `isolated` one per domain
//! (`one_login_core`, and by default one per plugin). The plan always holds both, so a database
//! reconciled once serves either mode and switching between them is a restart.
//!
//! Roles and grants are **reconciled from this code**, never written into migrations (those are
//! forward-only, checksummed, also run in `off`, and cannot name roles that may not exist):
//! [`RolePlan::build`] is the pure planner, [`reconcile`] reads the catalogs and issues only what
//! is missing (or revokes what the plan no longer lists, from roles the plan names; every other
//! role is left alone, and roles of plugins compiled out are reported, never dropped).
//! [`bootstrap`] runs once per database as a superuser; [`migrate`] runs on every deploy as the
//! migrator: reconcile, then each set through [`crate::migrate::apply_as`] as its schema's owner.
//!
//! Login passwords are derived from one key (`ONE_DB_ROLE_KEY`) and set as SCRAM verifiers
//! computed here, so no plain password reaches a statement the server might log.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::num::NonZeroU32;

use base64::Engine as _;
use ever_one_plugin_api::{CoreAccess, MigrationSet};
use sqlx::{Acquire as _, PgConnection, PgPool, Row as _};

use crate::error::{DbError, DbResult, describe};
use crate::migrate::{AppliedReport, apply_locked, checksum, lock, plain_role, unlock};

// ── modes, keys and passwords ──────────────────────────────────────────────────────────────

/// How the runtime connects (`ONE_DB_ROLES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RoleMode {
    /// One login does everything, as before roles existed. The default, and never removed.
    #[default]
    Off,
    /// One runtime login that inherits every app role: no DDL, no `TRUNCATE`, no way to disable
    /// a trigger. Migrations run as each schema's owner, through the migrator.
    Split,
    /// A login per domain (by default the core, and each plugin on its own), each with its own
    /// pool: a plugin's SQL reaches its own schema, the base and the groups it declares.
    Isolated,
}

impl RoleMode {
    /// Parses `off`, `split` or `isolated` (empty is `off`).
    ///
    /// # Errors
    /// [`DbError::Roles`] for anything else.
    pub fn parse(value: &str) -> DbResult<Self> {
        match value.trim() {
            "" | "off" => Ok(Self::Off),
            "split" => Ok(Self::Split),
            "isolated" => Ok(Self::Isolated),
            other => Err(DbError::Roles(format!(
                "ONE_DB_ROLES is `off`, `split` or `isolated`, not `{other}`"
            ))),
        }
    }

    /// The configuration value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Split => "split",
            Self::Isolated => "isolated",
        }
    }
}

/// The key login passwords are derived from (`ONE_DB_ROLE_KEY`, 32 bytes, base64).
#[derive(Clone, PartialEq, Eq)]
pub struct RoleKey([u8; 32]);

impl std::fmt::Debug for RoleKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RoleKey(…)")
    }
}

impl RoleKey {
    /// Parses 32 bytes in base64 (standard or URL-safe, padded or not).
    ///
    /// # Errors
    /// [`DbError::Roles`] when it is not base64 of exactly 32 bytes.
    pub fn parse(text: &str) -> DbResult<Self> {
        use base64::engine::general_purpose::{
            STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD,
        };
        let text = text.trim();
        let bytes = STANDARD
            .decode(text)
            .or_else(|_| URL_SAFE.decode(text))
            .or_else(|_| STANDARD_NO_PAD.decode(text))
            .or_else(|_| URL_SAFE_NO_PAD.decode(text))
            .map_err(|_| DbError::Roles("ONE_DB_ROLE_KEY is not base64".into()))?;
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| DbError::Roles("ONE_DB_ROLE_KEY must be 32 bytes".into()))?;
        Ok(Self(key))
    }

    /// A key from raw bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// A fresh random key.
    ///
    /// # Errors
    /// [`DbError::Roles`] when the system has no randomness to give.
    pub fn generate() -> DbResult<Self> {
        let mut bytes = [0_u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .map_err(|_| DbError::Roles("no system randomness".into()))?;
        Ok(Self(bytes))
    }

    /// The key as `ONE_DB_ROLE_KEY` takes it.
    #[must_use]
    pub fn encode(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.0)
    }
}

/// The password of a login role: `base64url(HMAC-SHA256(key, "ever-one/db-role/v1/" + role))`.
/// A password that leaks opens that one login; the process holds the key, so a second secret
/// per login would add work and no protection (spec 010 §2.5).
#[must_use]
pub fn derive_password(key: &RoleKey, role: &str) -> String {
    let mac = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key.0);
    let tag = ring::hmac::sign(&mac, format!("ever-one/db-role/v1/{role}").as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(tag.as_ref())
}

/// PBKDF2 iterations of a verifier: Postgres's own default.
const SCRAM_ITERATIONS: u32 = 4096;

/// A SCRAM-SHA-256 verifier for `password` with a fresh 16-byte salt, in the form Postgres
/// stores (`SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`). Setting this as a
/// role's `PASSWORD` keeps the password itself out of every statement and log.
///
/// # Errors
/// [`DbError::Roles`] when the system has no randomness to give.
pub fn scram_verifier(password: &str) -> DbResult<String> {
    let mut salt = [0_u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut salt)
        .map_err(|_| DbError::Roles("no system randomness".into()))?;
    let iterations = NonZeroU32::new(SCRAM_ITERATIONS).unwrap_or(NonZeroU32::MIN);
    Ok(scram_verifier_with(password, &salt, iterations))
}

/// [`scram_verifier`] with a given salt (RFC 5802 §3; the password is ASCII, so `SASLprep` leaves
/// it as it is).
#[must_use]
pub fn scram_verifier_with(password: &str, salt: &[u8], iterations: NonZeroU32) -> String {
    use base64::engine::general_purpose::STANDARD;
    let mut salted = [0_u8; 32];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        iterations,
        salt,
        password.as_bytes(),
        &mut salted,
    );
    let mac = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &salted);
    let client_key = ring::hmac::sign(&mac, b"Client Key");
    let stored_key = ring::digest::digest(&ring::digest::SHA256, client_key.as_ref());
    let server_key = ring::hmac::sign(&mac, b"Server Key");
    format!(
        "SCRAM-SHA-256${iterations}:{}${}:{}",
        STANDARD.encode(salt),
        STANDARD.encode(stored_key.as_ref()),
        STANDARD.encode(server_key.as_ref())
    )
}

// ── names ──────────────────────────────────────────────────────────────────────────────────

/// Role names under one prefix (`ONE_DB_ROLE_PREFIX`). Roles belong to the whole cluster, so two
/// installations on one cluster (stage and prod, a developer's stack beside the e2e database)
/// need different prefixes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleNames {
    prefix: String,
}

impl RoleNames {
    /// The default prefix.
    pub const DEFAULT_PREFIX: &'static str = "one";
    /// The longest prefix: with a 32-byte plugin id, `<prefix>_owner_<id>` stays within
    /// Postgres's 63 bytes.
    pub const MAX_PREFIX: usize = 16;

    /// Names under `prefix`: `[a-z][a-z0-9_]*`, at most [`Self::MAX_PREFIX`] bytes, not ending
    /// in `_`.
    ///
    /// # Errors
    /// [`DbError::Roles`] for anything else.
    pub fn new(prefix: &str) -> DbResult<Self> {
        let ok = (1..=Self::MAX_PREFIX).contains(&prefix.len())
            && prefix.starts_with(|c: char| c.is_ascii_lowercase())
            && !prefix.ends_with('_')
            && prefix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !ok {
            return Err(DbError::Roles(format!(
                "ONE_DB_ROLE_PREFIX `{prefix}` must be [a-z][a-z0-9_]*, at most {} bytes",
                Self::MAX_PREFIX
            )));
        }
        Ok(Self {
            prefix: prefix.to_owned(),
        })
    }

    /// The prefix.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    fn name(&self, rest: &str) -> String {
        format!("{}_{rest}", self.prefix)
    }

    /// Owns every core table, `one_migrations` and the core trigger functions.
    #[must_use]
    pub fn owner_core(&self) -> String {
        self.name("owner_core")
    }

    /// Owns one plugin's schema and everything in it.
    #[must_use]
    pub fn owner(&self, plugin: &str) -> String {
        self.name(&format!("owner_{}", ident(plugin)))
    }

    /// The core runtime's rights on the core tables.
    #[must_use]
    pub fn app_core(&self) -> String {
        self.name("app_core")
    }

    /// One plugin's run-time rights.
    #[must_use]
    pub fn app(&self, plugin: &str) -> String {
        self.name(&format!("app_{}", ident(plugin)))
    }

    /// The grants every plugin needs on the core tables.
    #[must_use]
    pub fn base(&self) -> String {
        self.name("base")
    }

    /// One core-access group.
    #[must_use]
    pub fn bundle(&self, access: CoreAccess) -> String {
        self.name(&format!("bundle_{}", access.name()))
    }

    /// The login of one domain.
    #[must_use]
    pub fn login(&self, domain: &str) -> String {
        self.name(&format!("login_{domain}"))
    }

    /// The core runtime's login in `isolated`.
    #[must_use]
    pub fn login_core(&self) -> String {
        self.login("core")
    }

    /// The one runtime login in `split`.
    #[must_use]
    pub fn login_all(&self) -> String {
        self.login("all")
    }

    /// The migrations login.
    #[must_use]
    pub fn migrator(&self) -> String {
        self.name("migrator")
    }
}

/// A plugin id as it appears in role and domain names (`secrets-ever` → `secrets_ever`).
#[must_use]
pub fn ident(plugin: &str) -> String {
    plugin.replace('-', "_")
}

/// `[a-z][a-z0-9_]{0,20}`.
fn domain_name(name: &str) -> bool {
    (1..=21).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

// ── domains ────────────────────────────────────────────────────────────────────────────────

/// Which plugins share a login and a pool in `isolated` (`ONE_DB_DOMAINS`): a JSON object of
/// domain name → list of plugin ids, or `"*"` for every plugin listed nowhere else. A plugin not
/// listed is a domain on its own. The core is always a domain of its own: a plugin beside it
/// would get its reach (token hashes, job payloads).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomainMap {
    entries: Vec<(String, Members)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Members {
    Rest,
    Plugins(Vec<String>),
}

/// One domain: a login and the plugins whose app roles it inherits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Domain {
    /// The domain's name (`application_name = ever-one/<name>`).
    pub name: String,
    /// Its login role.
    pub login: String,
    /// The plugin ids in it.
    pub plugins: Vec<String>,
}

impl DomainMap {
    /// Parses `ONE_DB_DOMAINS` (empty is the default: one domain per plugin).
    ///
    /// # Errors
    /// [`DbError::Roles`] naming what is wrong.
    pub fn parse(json: &str) -> DbResult<Self> {
        if json.trim().is_empty() {
            return Ok(Self::default());
        }
        let bad = |why: String| DbError::Roles(format!("ONE_DB_DOMAINS: {why}"));
        let value: serde_json::Value =
            serde_json::from_str(json).map_err(|e| bad(format!("not JSON ({e})")))?;
        let Some(object) = value.as_object() else {
            return Err(bad(
                "must be an object of domain → [plugin ids] or \"*\"".into()
            ));
        };
        let mut entries = Vec::new();
        for (name, members) in object {
            if !domain_name(name) {
                return Err(bad(format!("`{name}` is not [a-z][a-z0-9_]{{0,20}}")));
            }
            if name == "core" || name == "all" {
                return Err(bad(format!(
                    "`{name}` is reserved: the core is always a domain of its own"
                )));
            }
            let members = match members {
                serde_json::Value::String(s) if s == "*" => Members::Rest,
                serde_json::Value::Array(items) => Members::Plugins(
                    items
                        .iter()
                        .map(|i| {
                            i.as_str().map(str::to_owned).ok_or_else(|| {
                                bad(format!("`{name}` lists something that is not a plugin id"))
                            })
                        })
                        .collect::<DbResult<_>>()?,
                ),
                _ => return Err(bad(format!("`{name}` is neither a list nor \"*\""))),
            };
            entries.push((name.clone(), members));
        }
        if entries.iter().filter(|(_, m)| *m == Members::Rest).count() > 1 {
            return Err(bad("at most one domain may be \"*\"".into()));
        }
        Ok(Self { entries })
    }

    /// The domains for these plugins, each plugin in exactly one.
    ///
    /// # Errors
    /// [`DbError::Roles`] when the map names the core, a plugin this build does not have, or a
    /// plugin twice, or when a plugin's own domain would take a listed domain's name.
    pub fn resolve(&self, names: &RoleNames, plugins: &[&str]) -> DbResult<Vec<Domain>> {
        let bad = |why: String| DbError::Roles(format!("ONE_DB_DOMAINS: {why}"));
        let mut placed: BTreeMap<&str, &str> = BTreeMap::new();
        for (name, members) in &self.entries {
            if let Members::Plugins(ids) = members {
                for id in ids {
                    if id == "core" {
                        return Err(bad(
                            "the core is always a domain of its own; a plugin beside it would get \
                             its reach"
                                .into(),
                        ));
                    }
                    let Some(known) = plugins.iter().find(|p| **p == id.as_str()) else {
                        return Err(bad(format!(
                            "`{name}` names `{id}`, which this build does not have"
                        )));
                    };
                    if let Some(other) = placed.insert(*known, name) {
                        return Err(bad(format!("`{id}` is in both `{other}` and `{name}`")));
                    }
                }
            }
        }
        let rest = self
            .entries
            .iter()
            .find(|(_, m)| *m == Members::Rest)
            .map(|(n, _)| n.as_str());
        let mut domains: Vec<Domain> = Vec::new();
        for (name, members) in &self.entries {
            let ids: Vec<String> = match members {
                Members::Plugins(ids) => ids.clone(),
                Members::Rest => plugins
                    .iter()
                    .filter(|p| !placed.contains_key(**p))
                    .map(|p| (*p).to_owned())
                    .collect(),
            };
            if !ids.is_empty() {
                domains.push(Domain {
                    name: name.clone(),
                    login: names.login(name),
                    plugins: ids,
                });
            }
        }
        if rest.is_none() {
            for plugin in plugins.iter().filter(|p| !placed.contains_key(**p)) {
                let name = ident(plugin);
                if name == "core" || name == "all" {
                    return Err(bad(format!(
                        "plugin `{plugin}` needs a domain of its own, and `{name}` is reserved"
                    )));
                }
                if self.entries.iter().any(|(n, _)| *n == name) {
                    return Err(bad(format!(
                        "`{name}` is also plugin `{plugin}`'s own domain: list `{plugin}` in it, \
                         or name the domain differently"
                    )));
                }
                domains.push(Domain {
                    login: names.login(&name),
                    name,
                    plugins: vec![(*plugin).to_owned()],
                });
            }
        }
        Ok(domains)
    }
}

// ── the plan ───────────────────────────────────────────────────────────────────────────────

/// What the planner needs from each plugin: its id, its schema and its declared core access.
#[derive(Debug, Clone, Copy)]
pub struct PluginRoles<'a> {
    /// The plugin id.
    pub id: &'a str,
    /// The schema its migrations own, if any.
    pub schema: Option<&'a str>,
    /// [`ever_one_plugin_api::Plugin::core_access`].
    pub core_access: &'a [CoreAccess],
}

/// One plugin in the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedPlugin {
    /// The plugin id.
    pub id: String,
    /// Its schema, if it owns one.
    pub schema: Option<String>,
    /// The role that owns the schema (only with a schema).
    pub owner: Option<String>,
    /// Its run-time role.
    pub app: String,
    /// The core groups it declared.
    pub core_access: Vec<CoreAccess>,
    /// The domain whose login inherits its app role in `isolated`.
    pub domain: String,
}

/// A role the plan wants.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PlannedRole {
    /// The role name.
    pub name: String,
    /// Whether it may log in.
    pub login: bool,
}

/// A membership the plan wants: `GRANT role TO member WITH ADMIN …, INHERIT …, SET …`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PlannedMembership {
    /// The role granted.
    pub role: String,
    /// The role it is granted to.
    pub member: String,
    /// `ADMIN OPTION`: the member may grant it on.
    pub admin: bool,
    /// The member uses its privileges without `SET ROLE`.
    pub inherit: bool,
    /// The member may `SET ROLE` to it.
    pub set: bool,
}

/// Every role, membership and plugin domain one build and configuration want.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolePlan {
    /// The names, under the prefix.
    pub names: RoleNames,
    /// The plugins, in the order given.
    pub plugins: Vec<PlannedPlugin>,
    /// The plugin domains for `isolated` (the core's own login is not among them).
    pub domains: Vec<Domain>,
    /// Every role, the migrator included.
    pub roles: Vec<PlannedRole>,
    /// Every membership.
    pub memberships: Vec<PlannedMembership>,
}

/// A plugin id: `[a-z][a-z0-9-]*`, at most 32 bytes.
fn plugin_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl RolePlan {
    /// Plans the roles for these plugins.
    ///
    /// # Errors
    /// [`DbError::Roles`] for a malformed id or schema, a plugin named `core`, a name over 63
    /// bytes, or a domain map that does not fit the plugins.
    #[allow(
        clippy::too_many_lines,
        reason = "one list of roles, then one of memberships, in the order they are read"
    )]
    pub fn build(
        names: RoleNames,
        plugins: &[PluginRoles<'_>],
        domains: &DomainMap,
    ) -> DbResult<Self> {
        for p in plugins {
            if !plugin_id(p.id) || p.id == "core" {
                return Err(DbError::Roles(format!(
                    "plugin id `{}` cannot name roles",
                    p.id
                )));
            }
            if let Some(schema) = p.schema
                && !plain_role(schema)
            {
                return Err(DbError::Roles(format!(
                    "plugin `{}`: schema `{schema}` is not a plain name",
                    p.id
                )));
            }
        }
        let ids: Vec<&str> = plugins.iter().map(|p| p.id).collect();
        let domains = domains.resolve(&names, &ids)?;
        let domain_of = |id: &str| {
            domains
                .iter()
                .find(|d| d.plugins.iter().any(|p| p == id))
                .map(|d| d.name.clone())
                .unwrap_or_default()
        };
        let planned: Vec<PlannedPlugin> = plugins
            .iter()
            .map(|p| {
                let mut core_access = p.core_access.to_vec();
                core_access.sort_unstable();
                core_access.dedup();
                PlannedPlugin {
                    id: p.id.to_owned(),
                    schema: p.schema.map(str::to_owned),
                    owner: p.schema.map(|_| names.owner(p.id)),
                    app: names.app(p.id),
                    core_access,
                    domain: domain_of(p.id),
                }
            })
            .collect();

        let mut roles = vec![
            PlannedRole {
                name: names.owner_core(),
                login: false,
            },
            PlannedRole {
                name: names.app_core(),
                login: false,
            },
            PlannedRole {
                name: names.base(),
                login: false,
            },
        ];
        for access in CoreAccess::ALL {
            roles.push(PlannedRole {
                name: names.bundle(*access),
                login: false,
            });
        }
        for p in &planned {
            if let Some(owner) = &p.owner {
                roles.push(PlannedRole {
                    name: owner.clone(),
                    login: false,
                });
            }
            roles.push(PlannedRole {
                name: p.app.clone(),
                login: false,
            });
        }
        roles.push(PlannedRole {
            name: names.login_all(),
            login: true,
        });
        roles.push(PlannedRole {
            name: names.login_core(),
            login: true,
        });
        for d in &domains {
            roles.push(PlannedRole {
                name: d.login.clone(),
                login: true,
            });
        }
        let migrator = names.migrator();
        roles.push(PlannedRole {
            name: migrator.clone(),
            login: true,
        });

        let inherit = |role: &str, member: &str| PlannedMembership {
            role: role.to_owned(),
            member: member.to_owned(),
            admin: false,
            inherit: true,
            set: false,
        };
        let mut memberships = Vec::new();
        for p in &planned {
            memberships.push(inherit(&names.base(), &p.app));
            for access in &p.core_access {
                memberships.push(inherit(&names.bundle(*access), &p.app));
            }
        }
        memberships.push(inherit(&names.app_core(), &names.login_all()));
        for p in &planned {
            memberships.push(inherit(&p.app, &names.login_all()));
        }
        memberships.push(inherit(&names.app_core(), &names.login_core()));
        for d in &domains {
            for id in &d.plugins {
                if let Some(p) = planned.iter().find(|p| p.id == *id) {
                    memberships.push(inherit(&p.app, &d.login));
                }
            }
        }
        // The migrator administers every role it manages, and can act as each owner (and only
        // as an owner) by `SET ROLE`: never inheriting, so nothing it does outside a migration
        // carries an owner's rights.
        let owners: BTreeSet<String> = planned
            .iter()
            .filter_map(|p| p.owner.clone())
            .chain([names.owner_core()])
            .collect();
        for role in roles.iter().filter(|r| r.name != migrator) {
            memberships.push(PlannedMembership {
                role: role.name.clone(),
                member: migrator.clone(),
                admin: true,
                inherit: false,
                set: owners.contains(&role.name),
            });
        }

        let mut seen = BTreeSet::new();
        for role in &roles {
            if role.name.len() > 63 {
                return Err(DbError::Roles(format!(
                    "role `{}` is longer than Postgres's 63 bytes: use a shorter prefix",
                    role.name
                )));
            }
            if !seen.insert(role.name.as_str()) {
                return Err(DbError::Roles(format!(
                    "two roles are named `{}`: a domain or plugin name collides",
                    role.name
                )));
            }
        }
        Ok(Self {
            names,
            plugins: planned,
            domains,
            roles,
            memberships,
        })
    }

    /// Every role name the plan manages.
    #[must_use]
    pub fn role_names(&self) -> Vec<String> {
        self.roles.iter().map(|r| r.name.clone()).collect()
    }

    /// The role that owns a migration set's schema (`core` → the core owner).
    #[must_use]
    pub fn owner_of_schema(&self, schema: &str) -> Option<String> {
        if schema == "core" {
            return Some(self.names.owner_core());
        }
        self.plugins
            .iter()
            .find(|p| p.schema.as_deref() == Some(schema))
            .and_then(|p| p.owner.clone())
    }

    /// The core runtime's login in a mode (`None` in `off`).
    #[must_use]
    pub fn core_login(&self, mode: RoleMode) -> Option<String> {
        match mode {
            RoleMode::Off => None,
            RoleMode::Split => Some(self.names.login_all()),
            RoleMode::Isolated => Some(self.names.login_core()),
        }
    }

    /// The domain a plugin is in.
    #[must_use]
    pub fn domain_of(&self, plugin: &str) -> Option<&Domain> {
        self.domains
            .iter()
            .find(|d| d.plugins.iter().any(|p| p == plugin))
    }

    fn schemas(&self) -> Vec<String> {
        self.plugins
            .iter()
            .filter_map(|p| p.schema.clone())
            .collect()
    }

    /// A checksum of everything the plan grants, stored by [`reconcile`] and compared by the
    /// runtime ([`plan_is_current`]): a build whose grants differ from what the database was
    /// reconciled for refuses to start, instead of failing later with `42501`.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let mut text = String::from("ever-one/db-roles/v1\n");
        for role in &self.roles {
            let _ = writeln!(text, "role {} {}", role.name, role.login);
        }
        for m in &self.memberships {
            let _ = writeln!(
                text,
                "member {} {} {} {} {}",
                m.role, m.member, m.admin, m.inherit, m.set
            );
        }
        for p in &self.plugins {
            let _ = writeln!(
                text,
                "plugin {} {:?} {:?} {} {:?} {}",
                p.id, p.schema, p.owner, p.app, p.core_access, p.domain
            );
        }
        for (grantee, grants) in self.core_grants() {
            let _ = writeln!(text, "grants {grantee} {grants:?}");
        }
        checksum(&text)
    }

    /// The core grants, by grantee.
    fn core_grants(&self) -> Vec<(String, &'static [CoreGrant])> {
        let names = &self.names;
        let mut out = vec![
            (names.base(), BASE),
            (names.app_core(), APP_CORE),
            (names.migrator(), MIGRATOR),
        ];
        for access in CoreAccess::ALL {
            out.push((names.bundle(*access), bundle(*access)));
        }
        for p in &self.plugins {
            if let Some(owner) = &p.owner {
                out.push((owner.clone(), OWNER_REFERENCES));
            }
        }
        out
    }
}

// ── core grants (spec 010 appendix B, checked against every helper's SQL) ─────────────────

/// One grant on a core table or sequence in `public`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreGrant {
    /// The table or sequence.
    pub object: &'static str,
    /// Whether it is a sequence.
    pub sequence: bool,
    /// The privileges.
    pub privileges: &'static [&'static str],
    /// The columns they are limited to; empty for the whole table.
    pub columns: &'static [&'static str],
}

const fn table(
    object: &'static str,
    privileges: &'static [&'static str],
    columns: &'static [&'static str],
) -> CoreGrant {
    CoreGrant {
        object,
        sequence: false,
        privileges,
        columns,
    }
}

const fn sequence(object: &'static str, privileges: &'static [&'static str]) -> CoreGrant {
    CoreGrant {
        object,
        sequence: true,
        privileges,
        columns: &[],
    }
}

const DML: &[&str] = &["SELECT", "INSERT", "UPDATE", "DELETE"];
const SELECT: &[&str] = &["SELECT"];

/// Every core table (`public`, `one_*` and `ledger_*`). A test reads the core migrations and
/// fails when one creates a table missing here.
pub const CORE_TABLES: &[&str] = &[
    "one_outbox",
    "one_topic_seq",
    "one_job",
    "one_consumer_offsets",
    "one_consumer_failures",
    "one_replica",
    "one_consumer_passed",
    "one_audit",
    "one_accounts",
    "one_emails",
    "one_identities",
    "one_login_tokens",
    "one_oauth_states",
    "one_sessions",
    "one_session_proofs",
    "one_api_keys",
    "one_rate_limits",
    "one_workspaces",
    "one_memberships",
    "one_roles",
    "one_invitations",
    "one_groups",
    "one_group_members",
    "one_role_bindings",
    "one_invitation_bindings",
    "one_support_grants",
    "one_federation_rules",
    "ledger_account",
    "ledger_entry",
    "ledger_posting",
    "ledger_idempotency",
    "one_migrations",
    "one_program",
    "one_program_semaphore",
    "one_program_event",
];

/// Every core sequence.
pub const CORE_SEQUENCES: &[&str] = &[
    "one_job_id_seq",
    "ledger_account_id_seq",
    "ledger_entry_id_seq",
    "ledger_posting_id_seq",
    "one_program_event_id_seq",
];

/// The session columns any plugin may read: who, which workspace, how and until when. Never the
/// token hash, the address or the browser.
const SESSION_FACTS: &[&str] = &[
    "id",
    "account_id",
    "active_workspace_id",
    "scope_workspace_id",
    "auth_method",
    "created_at",
    "expires_at",
    "revoked_at",
];

/// Every plugin (`one_base`): resolving the active workspace (`Access::require`, with its
/// fallback to the personal workspace), and appending to the outbox, the audit log and the job
/// queue inside its own transaction. Never job payloads (sign-in links) or outbox data.
pub const BASE: &[CoreGrant] = &[
    table("one_sessions", SELECT, SESSION_FACTS),
    table("one_workspaces", SELECT, &[]),
    table("one_memberships", SELECT, &[]),
    // A team SSO session's or a workflow's workspace counts only while its account is not deleted
    // (`tenancy::active_workspace`, spec 082 / H61): which accounts exist and are deleted, nothing
    // about them.
    table("one_accounts", SELECT, &["id", "deleted_at"]),
    table(
        "one_outbox",
        &["INSERT"],
        &["id", "topic", "seq", "event_type", "data"],
    ),
    table("one_outbox", SELECT, &["created_at"]),
    table(
        "one_topic_seq",
        &["INSERT", "SELECT"],
        &["topic", "last_seq"],
    ),
    table("one_topic_seq", &["UPDATE"], &["last_seq"]),
    table(
        "one_job",
        &["INSERT"],
        &["kind", "payload", "run_at", "dedupe_key"],
    ),
    table("one_job", SELECT, &["id", "dedupe_key"]),
    sequence("one_job_id_seq", &["USAGE"]),
    // Without `at`: the time of an entry is the database's, never the writer's.
    table(
        "one_audit",
        &["INSERT"],
        &[
            "id",
            "workspace_id",
            "actor",
            "action",
            "target",
            "reason",
            "undo",
            "data",
            // Spec 044 / H23: the scope the change acted in.
            "project_id",
            "environment_id",
            "resource_id",
            // Spec 044 / H23 decision 25: the support grant staff acted under.
            "support_grant_id",
            // Spec 044 / H23 decision 22: the surface the change came through, and the request
            // it came with (its id and the caller's network).
            "source",
            "request_id",
            "client_net",
        ],
    ),
    // Spec 044 / H23 decision 25: a staff member's live support grant makes the team their
    // active one (as a membership does) and tags what they audit there. Never the reason.
    table(
        "one_support_grants",
        SELECT,
        &[
            "id",
            "workspace_id",
            "staff_account_id",
            "status",
            "expires_at",
        ],
    ),
];

/// The columns of a person anyone in their teams may see.
const PERSON: &[&str] = &["id", "name", "avatar_url", "created_at", "deleted_at"];
/// An address and whether it is the primary one.
const ADDRESS: &[&str] = &["email", "account_id", "is_primary"];

const DIRECTORY: &[CoreGrant] = &[
    table("one_accounts", SELECT, PERSON),
    table("one_emails", SELECT, ADDRESS),
];

const IDENTITY: &[CoreGrant] = &[
    // Creating an account races; the loser deletes its own new row.
    table("one_accounts", DML, &[]),
    table("one_emails", &["SELECT", "INSERT"], &[]),
    table("one_identities", &["SELECT", "INSERT", "UPDATE"], &[]),
    table("one_sessions", &["INSERT"], &[]),
    table("one_sessions", &["UPDATE"], &["revoked_at"]),
    // A link flow proves a method on the person's own session (spec 011 D6).
    table("one_session_proofs", DML, &[]),
    table("one_login_tokens", DML, &[]),
    table("one_rate_limits", DML, &[]),
    table("one_oauth_states", &["SELECT", "INSERT", "DELETE"], &[]),
    // The personal workspace and its owner's membership.
    table(
        "one_workspaces",
        &["INSERT"],
        &["id", "slug", "name", "personal", "owner_account_id"],
    ),
    table(
        "one_memberships",
        &["INSERT"],
        &["workspace_id", "account_id", "role"],
    ),
];

const ACCOUNT_SELF: &[CoreGrant] = &[
    table("one_accounts", SELECT, PERSON),
    table(
        "one_accounts",
        &["UPDATE"],
        &["name", "avatar_url", "deleted_at"],
    ),
    // Whether the account holds a second factor, which a team requiring one reads (spec 044
    // decision 26a): kept as factors are confirmed and removed.
    table(
        "one_accounts",
        &["SELECT", "UPDATE"],
        &["has_second_factor"],
    ),
    table(
        "one_sessions",
        SELECT,
        &[
            "id",
            "account_id",
            "auth_method",
            "scope_workspace_id",
            "user_agent",
            "ip",
            "created_at",
            "last_seen_at",
            "expires_at",
            "revoked_at",
        ],
    ),
    table("one_sessions", &["UPDATE"], &["revoked_at"]),
    // A second-factor step-up proves the person again on their own session, and changing factors
    // reads how recent the last proof is (spec 044 decision 26a).
    table("one_session_proofs", &["SELECT", "INSERT", "UPDATE"], &[]),
    table("one_emails", &["SELECT", "DELETE"], &[]),
    table("one_identities", &["SELECT", "DELETE"], &[]),
    // Deleting an account revokes its keys.
    table("one_api_keys", SELECT, &["id", "account_id", "revoked_at"]),
    table("one_api_keys", &["UPDATE"], &["revoked_at"]),
    // Deleting an account deletes its personal workspace.
    table("one_workspaces", &["UPDATE"], &["deleted_at"]),
];

const TEAMS: &[CoreGrant] = &[
    table(
        "one_workspaces",
        &["INSERT"],
        &["id", "slug", "name", "personal", "owner_account_id"],
    ),
    table(
        "one_workspaces",
        &["UPDATE"],
        &[
            "name",
            "sso_provider",
            "require_second_factor",
            "deleted_at",
            "owner_account_id",
        ],
    ),
    table("one_memberships", &["INSERT", "DELETE"], &[]),
    table("one_memberships", &["UPDATE"], &["role"]),
    table("one_roles", DML, &[]),
    table("one_invitations", &["SELECT", "INSERT", "UPDATE"], &[]),
    // Removing a member revokes their sessions bound to the team (spec 011 I7).
    table(
        "one_sessions",
        &["UPDATE"],
        &["active_workspace_id", "revoked_at"],
    ),
    table("one_rate_limits", &["SELECT", "INSERT", "UPDATE"], &[]),
    table("one_api_keys", SELECT, &["id", "scopes", "restrict"]),
    // Service accounts (spec 044 / H23 decision 13): the team's `access:manage` holders create
    // and delete them; their tokens go through `CoreAccess::ApiKeys`.
    table("one_accounts", SELECT, &["kind", "service_workspace_id"]),
    table(
        "one_accounts",
        &["INSERT"],
        &["id", "name", "kind", "service_workspace_id"],
    ),
    table("one_accounts", &["UPDATE"], &["deleted_at"]),
    // Role bindings and groups (decision 27): a deleted service account's go with it. Groups
    // are made, changed and filled through the team's access routes (decision 8).
    table("one_role_bindings", DML, &[]),
    table("one_groups", DML, &[]),
    table("one_group_members", DML, &[]),
    // A service account's trust rules (decision 16).
    table("one_federation_rules", DML, &[]),
    // Support grants: staff ask, owners decide (decision 25).
    table("one_support_grants", DML, &[]),
];

const API_KEYS: &[CoreGrant] = &[table("one_api_keys", &["SELECT", "INSERT", "UPDATE"], &[])];

const OAUTH_STATES: &[CoreGrant] = &[table(
    "one_oauth_states",
    &["SELECT", "INSERT", "DELETE"],
    &[],
)];

const AUDIT_READ: &[CoreGrant] = &[table("one_audit", SELECT, &[])];

/// Programs (spec 023): a plugin starts and signals them in its own transaction and commits the
/// steps of its own programs, so it reads and writes the program rows, never deletes them (the
/// engine's retention does that as the core).
const PROGRAMS: &[CoreGrant] = &[
    table("one_program", &["SELECT", "INSERT", "UPDATE"], &[]),
    table(
        "one_program_semaphore",
        &["SELECT", "INSERT", "UPDATE"],
        &[],
    ),
    table("one_program_event", &["SELECT", "INSERT"], &[]),
    sequence("one_program_event_id_seq", &["USAGE"]),
];

/// Append-only, so insert and read: never update or delete, and the triggers that refuse those
/// belong to a role no runtime login can act as.
const LEDGER: &[CoreGrant] = &[
    table("ledger_account", &["SELECT", "INSERT"], &[]),
    table("ledger_entry", &["SELECT", "INSERT"], &[]),
    table("ledger_posting", &["SELECT", "INSERT"], &[]),
    table("ledger_idempotency", &["SELECT", "INSERT"], &[]),
    sequence("ledger_account_id_seq", &["USAGE"]),
    sequence("ledger_entry_id_seq", &["USAGE"]),
    sequence("ledger_posting_id_seq", &["USAGE"]),
];

const RATE_LIMITS: &[CoreGrant] = &[table(
    "one_rate_limits",
    &["SELECT", "INSERT", "UPDATE"],
    &[],
)];

/// Who a credential stands for, read-only (spec 009's adapter): no hash, no token, no write.
const CREDENTIAL_READ: &[CoreGrant] = &[
    table(
        "one_api_keys",
        SELECT,
        &[
            "id",
            "account_id",
            "name",
            "scopes",
            "expires_at",
            "revoked_at",
        ],
    ),
    table(
        "one_identities",
        SELECT,
        &["account_id", "provider", "username", "last_used_at"],
    ),
    table(
        "one_workspaces",
        SELECT,
        &[
            "id",
            "slug",
            "name",
            "personal",
            "sso_provider",
            "require_second_factor",
            "created_at",
            "deleted_at",
        ],
    ),
    table(
        "one_memberships",
        SELECT,
        &["workspace_id", "account_id", "role"],
    ),
];

/// The grants of one core-access group.
#[must_use]
pub const fn bundle(access: CoreAccess) -> &'static [CoreGrant] {
    match access {
        CoreAccess::Directory => DIRECTORY,
        CoreAccess::Identity => IDENTITY,
        CoreAccess::AccountSelf => ACCOUNT_SELF,
        CoreAccess::Teams => TEAMS,
        CoreAccess::ApiKeys => API_KEYS,
        CoreAccess::OAuthStates => OAUTH_STATES,
        CoreAccess::AuditRead => AUDIT_READ,
        CoreAccess::Ledger => LEDGER,
        CoreAccess::RateLimits => RATE_LIMITS,
        CoreAccess::CredentialRead => CREDENTIAL_READ,
        CoreAccess::Programs => PROGRAMS,
    }
}

/// The core runtime (`one_app_core`): the session resolver, the authorizer, fan-out, the
/// worker, `/v1/actions`, the SSE re-check, `/readyz` and the program engine. Nothing on
/// `one_audit` or the ledger (no core path touches them: a person's signal to a program is
/// audited as the program's plugin, spec 023), nothing in any plugin schema, no `TRUNCATE`
/// anywhere.
pub const APP_CORE: &[CoreGrant] = &[
    table("one_outbox", DML, &[]),
    table("one_topic_seq", DML, &[]),
    table("one_job", DML, &[]),
    table("one_consumer_offsets", DML, &[]),
    table("one_consumer_failures", DML, &[]),
    table("one_replica", DML, &[]),
    table("one_consumer_passed", DML, &[]),
    table("one_accounts", DML, &[]),
    table("one_emails", DML, &[]),
    table("one_identities", DML, &[]),
    table("one_login_tokens", DML, &[]),
    table("one_oauth_states", DML, &[]),
    table("one_sessions", DML, &[]),
    table("one_session_proofs", DML, &[]),
    table("one_api_keys", DML, &[]),
    table("one_rate_limits", DML, &[]),
    table("one_workspaces", DML, &[]),
    table("one_memberships", DML, &[]),
    table("one_roles", DML, &[]),
    table("one_invitations", DML, &[]),
    // Spec 044 / H23: the authorizer reads bindings and groups; their surfaces come later.
    table("one_groups", DML, &[]),
    table("one_group_members", DML, &[]),
    table("one_role_bindings", DML, &[]),
    table("one_invitation_bindings", DML, &[]),
    table("one_support_grants", DML, &[]),
    table("one_federation_rules", DML, &[]),
    // The runtime checks that migrations are current, and changes nothing there.
    table("one_migrations", SELECT, &[]),
    sequence("one_job_id_seq", &["USAGE"]),
    // The program engine (spec 023): claims, the core's own programs, retention.
    table("one_program", DML, &[]),
    table("one_program_semaphore", DML, &[]),
    table("one_program_event", DML, &[]),
    sequence("one_program_event_id_seq", &["USAGE"]),
];

/// The migrator records what it applied (as itself, after `RESET ROLE`).
const MIGRATOR: &[CoreGrant] = &[table(
    "one_migrations",
    &["SELECT", "INSERT", "UPDATE"],
    &[],
)];

/// Every plugin owner: its migrations' foreign keys to accounts and workspaces. Postgres runs a
/// key's checks as the referenced table's owner, so app roles need nothing for them.
const OWNER_REFERENCES: &[CoreGrant] = &[
    table("one_accounts", &["REFERENCES"], &["id"]),
    table("one_workspaces", &["REFERENCES"], &["id"]),
];

// ── reading the database ───────────────────────────────────────────────────────────────────

/// What a reconcile did (or, in a dry run, would do).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// The statements, in order (`[as role] …` when issued as an object's owner), passwords
    /// left out. Empty when nothing needed to change.
    pub statements: Vec<String>,
    /// Roles under the prefix the plan does not name (a plugin compiled out, an old domain):
    /// reported, never dropped.
    pub orphans: Vec<String>,
}

impl ReconcileReport {
    fn extend(&mut self, other: Self) {
        self.statements.extend(other.statements);
        self.orphans = other.orphans;
    }
}

/// How to reconcile.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReconcileOptions<'a> {
    /// Report the statements and run none.
    pub dry_run: bool,
    /// Set every login's password again (after a new `ONE_DB_ROLE_KEY`).
    pub rotate_passwords: bool,
    /// The key login passwords derive from; needed to create a login or rotate.
    pub key: Option<&'a RoleKey>,
}

/// One object kind an ACL entry is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Database,
    Schema,
    Table,
    Sequence,
}

/// One privilege held by one role: `column` is empty for the whole object.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Acl {
    kind: Kind,
    schema: String,
    object: String,
    column: String,
    privilege: String,
    grantee: String,
}

/// One default privilege for objects an owner creates in a schema (`r` tables, `S` sequences).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DefaultAcl {
    owner: String,
    schema: String,
    objtype: String,
    privilege: String,
    grantee: String,
}

#[derive(Debug, Clone)]
struct Relation {
    schema: String,
    name: String,
    kind: String,
    owner: String,
    linked: bool,
}

#[derive(Debug, Clone)]
struct Function {
    schema: String,
    name: String,
    args: String,
    owner: String,
}

#[derive(Debug, Clone)]
struct MemberRow {
    role: String,
    member: String,
    grantor: String,
    admin: bool,
    inherit: bool,
    set: bool,
}

/// The catalog, as far as the plan manages it.
#[derive(Debug, Default)]
struct State {
    me: String,
    superuser: bool,
    database: String,
    /// Each managed role that exists: (`LOGIN`, `CREATEROLE`).
    roles: BTreeMap<String, (bool, bool)>,
    members: Vec<MemberRow>,
    schemas: BTreeMap<String, String>,
    relations: Vec<Relation>,
    functions: Vec<Function>,
    core_columns: BTreeMap<String, BTreeSet<String>>,
    acl: BTreeSet<Acl>,
    default_acl: BTreeSet<DefaultAcl>,
    public_create_for_all: bool,
    orphans: Vec<String>,
}

/// Objects the plan manages: the plugin schemas (`$1`), and `one_*` / `ledger_*` in `public`.
const MANAGED: &str = r"(n.nspname = ANY($1)
       OR (n.nspname = 'public' AND (c.relname LIKE 'one\_%' OR c.relname LIKE 'ledger\_%')))";

fn sql_err(context: &str) -> impl Fn(sqlx::Error) -> DbError + '_ {
    move |e| DbError::Roles(format!("{context}: {}", describe(&e)))
}

fn text(row: &sqlx::postgres::PgRow, column: &str) -> DbResult<String> {
    row.try_get::<String, _>(column).map_err(DbError::sql)
}

fn flag(row: &sqlx::postgres::PgRow, column: &str) -> DbResult<bool> {
    row.try_get::<Option<bool>, _>(column)
        .map(Option::unwrap_or_default)
        .map_err(DbError::sql)
}

#[allow(
    clippy::too_many_lines,
    reason = "one catalog query per kind of thing the plan manages, read in order"
)]
async fn read_state(conn: &mut PgConnection, plan: &RolePlan) -> DbResult<State> {
    let roles = plan.role_names();
    let schemas = plan.schemas();
    let mut state = State::default();

    let row = sqlx::query(
        "SELECT current_user::text AS me, current_database()::text AS db,
                (SELECT rolsuper FROM pg_roles WHERE rolname = current_user) AS superuser",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(sql_err("read the current role"))?;
    state.me = text(&row, "me")?;
    state.database = text(&row, "db")?;
    state.superuser = flag(&row, "superuser")?;

    for row in sqlx::query(
        "SELECT rolname::text AS name, rolcanlogin AS login, rolcreaterole AS createrole
         FROM pg_roles WHERE rolname::text = ANY($1)",
    )
    .bind(&roles)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_err("read roles"))?
    {
        state.roles.insert(
            text(&row, "name")?,
            (flag(&row, "login")?, flag(&row, "createrole")?),
        );
    }

    for row in sqlx::query(
        "SELECT r.rolname::text AS role, m.rolname::text AS member, g.rolname::text AS grantor,
                am.admin_option, am.inherit_option, am.set_option
         FROM pg_auth_members am
         JOIN pg_roles r ON r.oid = am.roleid
         JOIN pg_roles m ON m.oid = am.member
         JOIN pg_roles g ON g.oid = am.grantor
         WHERE r.rolname::text = ANY($1) AND m.rolname::text = ANY($1)",
    )
    .bind(&roles)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_err("read role memberships"))?
    {
        state.members.push(MemberRow {
            role: text(&row, "role")?,
            member: text(&row, "member")?,
            grantor: text(&row, "grantor")?,
            admin: flag(&row, "admin_option")?,
            inherit: flag(&row, "inherit_option")?,
            set: flag(&row, "set_option")?,
        });
    }

    for row in sqlx::query(
        "SELECT nspname::text AS name, pg_get_userbyid(nspowner)::text AS owner
         FROM pg_namespace WHERE nspname::text = ANY($1)",
    )
    .bind(&schemas)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_err("read schemas"))?
    {
        state
            .schemas
            .insert(text(&row, "name")?, text(&row, "owner")?);
    }

    let relations = format!(
        "SELECT n.nspname::text AS schema, c.relname::text AS name, c.relkind::text AS kind,
                pg_get_userbyid(c.relowner)::text AS owner,
                EXISTS (SELECT 1 FROM pg_depend d
                        WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                          AND d.refclassid = 'pg_class'::regclass
                          AND d.deptype IN ('a', 'i')) AS linked
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') AND {MANAGED}"
    );
    for row in sqlx::query(sqlx::AssertSqlSafe(relations))
        .bind(&schemas)
        .fetch_all(&mut *conn)
        .await
        .map_err(sql_err("read tables"))?
    {
        state.relations.push(Relation {
            schema: text(&row, "schema")?,
            name: text(&row, "name")?,
            kind: text(&row, "kind")?,
            owner: text(&row, "owner")?,
            linked: flag(&row, "linked")?,
        });
    }

    for row in sqlx::query(
        r"SELECT n.nspname::text AS schema, p.proname::text AS name,
                 pg_get_function_identity_arguments(p.oid) AS args,
                 pg_get_userbyid(p.proowner)::text AS owner
          FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
          WHERE p.prokind IN ('f', 'p')
            AND (n.nspname = ANY($1)
                 OR (n.nspname = 'public'
                     AND (p.proname LIKE 'one\_%' OR p.proname LIKE 'ledger\_%')))",
    )
    .bind(&schemas)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_err("read functions"))?
    {
        state.functions.push(Function {
            schema: text(&row, "schema")?,
            name: text(&row, "name")?,
            args: text(&row, "args")?,
            owner: text(&row, "owner")?,
        });
    }

    for row in sqlx::query(
        r"SELECT c.relname::text AS name, a.attname::text AS col
          FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
          JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p') AND a.attnum > 0
            AND NOT a.attisdropped
            AND (c.relname LIKE 'one\_%' OR c.relname LIKE 'ledger\_%')",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_err("read core columns"))?
    {
        state
            .core_columns
            .entry(text(&row, "name")?)
            .or_default()
            .insert(text(&row, "col")?);
    }

    let table_acl = format!(
        "SELECT n.nspname::text AS schema, c.relname::text AS name, c.relkind::text AS kind,
                a.privilege_type::text AS privilege, pg_get_userbyid(a.grantee)::text AS grantee
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         CROSS JOIN LATERAL aclexplode(c.relacl) a
         WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') AND {MANAGED}
           AND a.grantee <> c.relowner AND pg_get_userbyid(a.grantee)::text = ANY($2)"
    );
    for row in sqlx::query(sqlx::AssertSqlSafe(table_acl))
        .bind(&schemas)
        .bind(&roles)
        .fetch_all(&mut *conn)
        .await
        .map_err(sql_err("read table privileges"))?
    {
        let kind = if text(&row, "kind")? == "S" {
            Kind::Sequence
        } else {
            Kind::Table
        };
        state.acl.insert(Acl {
            kind,
            schema: text(&row, "schema")?,
            object: text(&row, "name")?,
            column: String::new(),
            privilege: text(&row, "privilege")?,
            grantee: text(&row, "grantee")?,
        });
    }

    let column_acl = format!(
        "SELECT n.nspname::text AS schema, c.relname::text AS name, att.attname::text AS col,
                a.privilege_type::text AS privilege, pg_get_userbyid(a.grantee)::text AS grantee
         FROM pg_attribute att JOIN pg_class c ON c.oid = att.attrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         CROSS JOIN LATERAL aclexplode(att.attacl) a
         WHERE att.attnum > 0 AND NOT att.attisdropped AND att.attacl IS NOT NULL
           AND c.relkind IN ('r', 'p', 'v', 'm', 'f') AND {MANAGED}
           AND a.grantee <> c.relowner AND pg_get_userbyid(a.grantee)::text = ANY($2)"
    );
    for row in sqlx::query(sqlx::AssertSqlSafe(column_acl))
        .bind(&schemas)
        .bind(&roles)
        .fetch_all(&mut *conn)
        .await
        .map_err(sql_err("read column privileges"))?
    {
        state.acl.insert(Acl {
            kind: Kind::Table,
            schema: text(&row, "schema")?,
            object: text(&row, "name")?,
            column: text(&row, "col")?,
            privilege: text(&row, "privilege")?,
            grantee: text(&row, "grantee")?,
        });
    }

    for row in sqlx::query(
        "SELECT n.nspname::text AS schema, a.privilege_type::text AS privilege,
                pg_get_userbyid(a.grantee)::text AS grantee
         FROM pg_namespace n CROSS JOIN LATERAL aclexplode(n.nspacl) a
         WHERE (n.nspname::text = ANY($1) OR n.nspname = 'public')
           AND a.grantee <> n.nspowner AND pg_get_userbyid(a.grantee)::text = ANY($2)",
    )
    .bind(&schemas)
    .bind(&roles)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_err("read schema privileges"))?
    {
        let schema = text(&row, "schema")?;
        state.acl.insert(Acl {
            kind: Kind::Schema,
            object: schema.clone(),
            schema,
            column: String::new(),
            privilege: text(&row, "privilege")?,
            grantee: text(&row, "grantee")?,
        });
    }

    for row in sqlx::query(
        "SELECT a.privilege_type::text AS privilege, pg_get_userbyid(a.grantee)::text AS grantee
         FROM pg_database d CROSS JOIN LATERAL aclexplode(d.datacl) a
         WHERE d.datname = current_database() AND a.grantee <> d.datdba
           AND pg_get_userbyid(a.grantee)::text = ANY($1)",
    )
    .bind(&roles)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_err("read database privileges"))?
    {
        state.acl.insert(Acl {
            kind: Kind::Database,
            schema: String::new(),
            object: state.database.clone(),
            column: String::new(),
            privilege: text(&row, "privilege")?,
            grantee: text(&row, "grantee")?,
        });
    }

    for row in sqlx::query(
        "SELECT pg_get_userbyid(d.defaclrole)::text AS owner, n.nspname::text AS schema,
                d.defaclobjtype::text AS kind, a.privilege_type::text AS privilege,
                pg_get_userbyid(a.grantee)::text AS grantee
         FROM pg_default_acl d JOIN pg_namespace n ON n.oid = d.defaclnamespace
         CROSS JOIN LATERAL aclexplode(d.defaclacl) a
         WHERE n.nspname::text = ANY($1)
           AND pg_get_userbyid(d.defaclrole)::text = ANY($2)
           AND pg_get_userbyid(a.grantee)::text = ANY($2)",
    )
    .bind(&schemas)
    .bind(&roles)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_err("read default privileges"))?
    {
        state.default_acl.insert(DefaultAcl {
            owner: text(&row, "owner")?,
            schema: text(&row, "schema")?,
            objtype: text(&row, "kind")?,
            privilege: text(&row, "privilege")?,
            grantee: text(&row, "grantee")?,
        });
    }

    let row = sqlx::query(
        "SELECT EXISTS (
             SELECT 1 FROM pg_namespace n
             CROSS JOIN LATERAL aclexplode(coalesce(n.nspacl, acldefault('n', n.nspowner))) a
             WHERE n.nspname = 'public' AND a.grantee = 0 AND a.privilege_type = 'CREATE'
         ) AS open",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(sql_err("read public's privileges"))?;
    state.public_create_for_all = flag(&row, "open")?;

    let pattern = format!("{}\\_%", plan.names.prefix().replace('_', "\\_"));
    let families = ["owner_", "app_", "login_", "bundle_"];
    for row in sqlx::query("SELECT rolname::text AS name FROM pg_roles WHERE rolname LIKE $1")
        .bind(&pattern)
        .fetch_all(&mut *conn)
        .await
        .map_err(sql_err("read roles under the prefix"))?
    {
        let name = text(&row, "name")?;
        let rest = name
            .strip_prefix(plan.names.prefix())
            .and_then(|r| r.strip_prefix('_'))
            .unwrap_or_default();
        if families.iter().any(|f| rest.starts_with(f)) && !roles.contains(&name) {
            state.orphans.push(name);
        }
    }
    Ok(state)
}

// ── what to change ─────────────────────────────────────────────────────────────────────────

/// One statement: `sql` runs, `shown` is reported (passwords left out), `as_role` is the owner
/// it runs as (`SET LOCAL ROLE`), or `None` for the connecting role.
#[derive(Debug, Clone)]
struct Step {
    sql: String,
    shown: String,
    as_role: Option<String>,
}

impl Step {
    fn plain(sql: String) -> Self {
        Self {
            shown: sql.clone(),
            sql,
            as_role: None,
        }
    }

    fn as_owner(sql: String, owner: Option<String>) -> Self {
        Self {
            shown: sql.clone(),
            sql,
            as_role: owner,
        }
    }

    fn report(&self) -> String {
        match &self.as_role {
            Some(role) => format!("[as {role}] {}", self.shown),
            None => self.shown.clone(),
        }
    }
}

/// `"name"`, with any `"` doubled.
fn q(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", q(schema), q(name))
}

fn yes(on: bool) -> &'static str {
    if on { "TRUE" } else { "FALSE" }
}

const TABLE_KINDS: &[&str] = &["r", "p", "v", "m", "f"];

/// Every privilege the plan wants on the objects that exist (or that this run creates).
fn desired_acl(plan: &RolePlan, state: &State, creating: &BTreeSet<String>) -> BTreeSet<Acl> {
    let names = &plan.names;
    let mut out = BTreeSet::new();
    let has = |schema: &str, name: &str, sequence: bool| {
        state
            .relations
            .iter()
            .any(|r| r.schema == schema && r.name == name && (r.kind == "S") == sequence)
    };
    for (grantee, grants) in plan.core_grants() {
        for grant in grants {
            if !has("public", grant.object, grant.sequence) {
                continue;
            }
            let kind = if grant.sequence {
                Kind::Sequence
            } else {
                Kind::Table
            };
            for privilege in grant.privileges {
                if grant.columns.is_empty() {
                    out.insert(Acl {
                        kind,
                        schema: "public".into(),
                        object: grant.object.into(),
                        column: String::new(),
                        privilege: (*privilege).into(),
                        grantee: grantee.clone(),
                    });
                    continue;
                }
                let present = state.core_columns.get(grant.object);
                for column in grant.columns {
                    if present.is_some_and(|c| c.contains(*column)) {
                        out.insert(Acl {
                            kind,
                            schema: "public".into(),
                            object: grant.object.into(),
                            column: (*column).into(),
                            privilege: (*privilege).into(),
                            grantee: grantee.clone(),
                        });
                    }
                }
            }
        }
    }
    // New core tables are created by their owner, in `public`.
    out.insert(Acl {
        kind: Kind::Schema,
        schema: "public".into(),
        object: "public".into(),
        column: String::new(),
        privilege: "CREATE".into(),
        grantee: names.owner_core(),
    });
    // The migrator creates plugin schemas, `AUTHORIZATION` their owners.
    out.insert(Acl {
        kind: Kind::Database,
        schema: String::new(),
        object: state.database.clone(),
        column: String::new(),
        privilege: "CREATE".into(),
        grantee: names.migrator(),
    });
    for p in &plan.plugins {
        let Some(schema) = &p.schema else { continue };
        if !state.schemas.contains_key(schema) && !creating.contains(schema) {
            continue;
        }
        out.insert(Acl {
            kind: Kind::Schema,
            schema: schema.clone(),
            object: schema.clone(),
            column: String::new(),
            privilege: "USAGE".into(),
            grantee: p.app.clone(),
        });
        for r in state.relations.iter().filter(|r| r.schema == *schema) {
            let (kind, privileges): (Kind, &[&str]) = if r.kind == "S" {
                (Kind::Sequence, &["USAGE", "SELECT"])
            } else if TABLE_KINDS.contains(&r.kind.as_str()) {
                (Kind::Table, DML)
            } else {
                continue;
            };
            for privilege in privileges {
                out.insert(Acl {
                    kind,
                    schema: schema.clone(),
                    object: r.name.clone(),
                    column: String::new(),
                    privilege: (*privilege).into(),
                    grantee: p.app.clone(),
                });
            }
        }
    }
    out
}

fn desired_default_acl(plan: &RolePlan) -> BTreeSet<DefaultAcl> {
    let mut out = BTreeSet::new();
    for p in &plan.plugins {
        let (Some(schema), Some(owner)) = (&p.schema, &p.owner) else {
            continue;
        };
        for (objtype, privileges) in [("r", DML), ("S", &["USAGE", "SELECT"][..])] {
            for privilege in privileges {
                out.insert(DefaultAcl {
                    owner: owner.clone(),
                    schema: schema.clone(),
                    objtype: objtype.into(),
                    privilege: (*privilege).into(),
                    grantee: p.app.clone(),
                });
            }
        }
    }
    out
}

/// The owner an object's grants are issued as (`None`: the connecting role, for `public` and
/// the database, which no managed role owns).
fn issuer(plan: &RolePlan, acl: &Acl) -> Option<String> {
    match acl.kind {
        Kind::Database => None,
        Kind::Schema if acl.schema == "public" => None,
        _ if acl.schema == "public" => Some(plan.names.owner_core()),
        _ => plan.owner_of_schema(&acl.schema),
    }
}

/// GRANT or REVOKE statements for a set of entries, one per object and grantee.
fn acl_steps(plan: &RolePlan, entries: &BTreeSet<Acl>, grant: bool) -> Vec<Step> {
    type Key = (Kind, String, String, String);
    let mut whole: BTreeMap<Key, Vec<String>> = BTreeMap::new();
    let mut columns: BTreeMap<Key, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    let mut sample: BTreeMap<Key, &Acl> = BTreeMap::new();
    for acl in entries {
        let key = (
            acl.kind,
            acl.schema.clone(),
            acl.object.clone(),
            acl.grantee.clone(),
        );
        sample.entry(key.clone()).or_insert(acl);
        if acl.column.is_empty() {
            whole.entry(key).or_default().push(acl.privilege.clone());
        } else {
            columns
                .entry(key)
                .or_default()
                .entry(acl.privilege.clone())
                .or_default()
                .push(q(&acl.column));
        }
    }
    let (verb, prep) = if grant {
        ("GRANT", "TO")
    } else {
        ("REVOKE", "FROM")
    };
    let target = |key: &Key| match key.0 {
        Kind::Database => format!("DATABASE {}", q(&key.2)),
        Kind::Schema => format!("SCHEMA {}", q(&key.2)),
        Kind::Table => format!("TABLE {}", qualified(&key.1, &key.2)),
        Kind::Sequence => format!("SEQUENCE {}", qualified(&key.1, &key.2)),
    };
    let mut steps = Vec::new();
    for (key, privileges) in &whole {
        let sql = format!(
            "{verb} {} ON {} {prep} {}",
            privileges.join(", "),
            target(key),
            q(&key.3)
        );
        steps.push(Step::as_owner(
            sql,
            sample.get(key).and_then(|a| issuer(plan, a)),
        ));
    }
    for (key, by_privilege) in &columns {
        let list: Vec<String> = by_privilege
            .iter()
            .map(|(p, cols)| format!("{p} ({})", cols.join(", ")))
            .collect();
        let sql = format!(
            "{verb} {} ON {} {prep} {}",
            list.join(", "),
            target(key),
            q(&key.3)
        );
        steps.push(Step::as_owner(
            sql,
            sample.get(key).and_then(|a| issuer(plan, a)),
        ));
    }
    steps
}

fn default_acl_steps(entries: &BTreeSet<DefaultAcl>, grant: bool) -> Vec<Step> {
    let mut grouped: BTreeMap<(String, String, String, String), Vec<String>> = BTreeMap::new();
    for d in entries {
        grouped
            .entry((
                d.owner.clone(),
                d.schema.clone(),
                d.objtype.clone(),
                d.grantee.clone(),
            ))
            .or_default()
            .push(d.privilege.clone());
    }
    grouped
        .into_iter()
        .map(|((owner, schema, objtype, grantee), privileges)| {
            let objects = if objtype == "S" {
                "SEQUENCES"
            } else {
                "TABLES"
            };
            let sql = if grant {
                format!(
                    "ALTER DEFAULT PRIVILEGES IN SCHEMA {} GRANT {} ON {objects} TO {}",
                    q(&schema),
                    privileges.join(", "),
                    q(&grantee)
                )
            } else {
                format!(
                    "ALTER DEFAULT PRIVILEGES IN SCHEMA {} REVOKE {} ON {objects} FROM {}",
                    q(&schema),
                    privileges.join(", "),
                    q(&grantee)
                )
            };
            Step::as_owner(sql, Some(owner))
        })
        .collect()
}

fn login_password(opts: &ReconcileOptions<'_>, role: &str) -> DbResult<(String, String)> {
    let key = opts.key.ok_or_else(|| {
        DbError::Roles(format!(
            "ONE_DB_ROLE_KEY is needed to set the password of `{role}`"
        ))
    })?;
    let verifier = scram_verifier(&derive_password(key, role))?;
    Ok((format!("PASSWORD '{verifier}'"), "PASSWORD '…'".to_owned()))
}

fn role_steps(plan: &RolePlan, state: &State, opts: &ReconcileOptions<'_>) -> DbResult<Vec<Step>> {
    let migrator = plan.names.migrator();
    let mut steps = Vec::new();
    for role in &plan.roles {
        let exists = state.roles.get(&role.name);
        if role.name == migrator {
            match exists {
                None if state.superuser => {
                    let (password, shown) = login_password(opts, &role.name)?;
                    steps.push(Step {
                        sql: format!("CREATE ROLE {} LOGIN CREATEROLE {password}", q(&role.name)),
                        shown: format!("CREATE ROLE {} LOGIN CREATEROLE {shown}", q(&role.name)),
                        as_role: None,
                    });
                }
                None => {
                    return Err(DbError::Roles(format!(
                        "`{migrator}` does not exist: run `ever-one db-roles bootstrap` as a \
                         superuser first"
                    )));
                }
                Some(&(login, createrole)) => {
                    // Adopting a migrator made elsewhere (a CNPG managed role): only a superuser
                    // can give it what it needs.
                    if state.superuser && !(login && createrole) {
                        steps.push(Step::plain(format!(
                            "ALTER ROLE {} LOGIN CREATEROLE",
                            q(&role.name)
                        )));
                    }
                    if opts.rotate_passwords {
                        let (password, shown) = login_password(opts, &role.name)?;
                        steps.push(Step {
                            sql: format!("ALTER ROLE {} {password}", q(&role.name)),
                            shown: format!("ALTER ROLE {} {shown}", q(&role.name)),
                            as_role: None,
                        });
                    }
                }
            }
            continue;
        }
        match exists {
            None if role.login => {
                let (password, shown) = login_password(opts, &role.name)?;
                steps.push(Step {
                    sql: format!("CREATE ROLE {} LOGIN {password}", q(&role.name)),
                    shown: format!("CREATE ROLE {} LOGIN {shown}", q(&role.name)),
                    as_role: None,
                });
            }
            None => steps.push(Step::plain(format!(
                "CREATE ROLE {} NOLOGIN",
                q(&role.name)
            ))),
            Some(&(login, _)) if login != role.login => {
                steps.push(Step::plain(format!(
                    "ALTER ROLE {} {}",
                    q(&role.name),
                    if role.login { "LOGIN" } else { "NOLOGIN" }
                )));
                if role.login {
                    let (password, shown) = login_password(opts, &role.name)?;
                    steps.push(Step {
                        sql: format!("ALTER ROLE {} {password}", q(&role.name)),
                        shown: format!("ALTER ROLE {} {shown}", q(&role.name)),
                        as_role: None,
                    });
                }
            }
            Some(_) if role.login && opts.rotate_passwords => {
                let (password, shown) = login_password(opts, &role.name)?;
                steps.push(Step {
                    sql: format!("ALTER ROLE {} {password}", q(&role.name)),
                    shown: format!("ALTER ROLE {} {shown}", q(&role.name)),
                    as_role: None,
                });
            }
            Some(_) => {}
        }
    }
    Ok(steps)
}

fn membership_steps(plan: &RolePlan, state: &State) -> Vec<Step> {
    let mut steps = Vec::new();
    // A role a non-superuser creates is granted to its creator `WITH ADMIN OPTION` by Postgres
    // itself (16+; `createrole_self_grant` adds nothing by default).
    let auto: Vec<MemberRow> = if state.superuser {
        Vec::new()
    } else {
        plan.roles
            .iter()
            .filter(|r| !state.roles.contains_key(&r.name) && r.name != state.me)
            .map(|r| MemberRow {
                role: r.name.clone(),
                member: state.me.clone(),
                grantor: String::new(),
                admin: true,
                inherit: false,
                set: false,
            })
            .collect()
    };
    let wanted: BTreeSet<(&str, &str)> = plan
        .memberships
        .iter()
        .map(|m| (m.role.as_str(), m.member.as_str()))
        .collect();
    for want in &plan.memberships {
        let rows: Vec<&MemberRow> = state
            .members
            .iter()
            .chain(&auto)
            .filter(|r| r.role == want.role && r.member == want.member)
            .collect();
        let has_admin = rows.iter().any(|r| r.admin);
        let has_inherit = rows.iter().any(|r| r.inherit);
        let has_set = rows.iter().any(|r| r.set);
        let missing = rows.is_empty()
            || (want.admin && !has_admin)
            || (want.inherit && !has_inherit)
            || (want.set && !has_set);
        if missing {
            let admin = if want.admin && !has_admin {
                "ADMIN TRUE, "
            } else {
                ""
            };
            steps.push(Step::plain(format!(
                "GRANT {} TO {} WITH {admin}INHERIT {}, SET {}",
                q(&want.role),
                q(&want.member),
                yes(want.inherit),
                yes(want.set)
            )));
        }
        for row in rows.iter().filter(|r| !r.grantor.is_empty()) {
            for (on, wanted_on, option) in [
                (row.admin, want.admin, "ADMIN"),
                (row.inherit, want.inherit, "INHERIT"),
                (row.set, want.set, "SET"),
            ] {
                if on && !wanted_on {
                    steps.push(Step::plain(format!(
                        "REVOKE {option} OPTION FOR {} FROM {} GRANTED BY {}",
                        q(&want.role),
                        q(&want.member),
                        q(&row.grantor)
                    )));
                }
            }
        }
    }
    for row in &state.members {
        if !wanted.contains(&(row.role.as_str(), row.member.as_str())) {
            steps.push(Step::plain(format!(
                "REVOKE {} FROM {} GRANTED BY {}",
                q(&row.role),
                q(&row.member),
                q(&row.grantor)
            )));
        }
    }
    steps
}

fn ownership_steps(plan: &RolePlan, state: &State) -> Vec<Step> {
    let mut steps = Vec::new();
    let owner_core = plan.names.owner_core();
    let owner_of = |schema: &str| {
        if schema == "public" {
            Some(owner_core.clone())
        } else {
            plan.owner_of_schema(schema)
        }
    };
    for (schema, owner) in &state.schemas {
        if let Some(want) = plan.owner_of_schema(schema)
            && *owner != want
        {
            steps.push(Step::plain(format!(
                "ALTER SCHEMA {} OWNER TO {}",
                q(schema),
                q(&want)
            )));
        }
    }
    for r in &state.relations {
        if r.kind == "S" && r.linked {
            continue; // moves with its table
        }
        let Some(want) = owner_of(&r.schema) else {
            continue;
        };
        if r.owner == want {
            continue;
        }
        let what = match r.kind.as_str() {
            "S" => "SEQUENCE",
            "v" => "VIEW",
            "m" => "MATERIALIZED VIEW",
            "f" => "FOREIGN TABLE",
            _ => "TABLE",
        };
        steps.push(Step::plain(format!(
            "ALTER {what} {} OWNER TO {}",
            qualified(&r.schema, &r.name),
            q(&want)
        )));
    }
    for f in &state.functions {
        let Some(want) = owner_of(&f.schema) else {
            continue;
        };
        if f.owner != want {
            steps.push(Step::plain(format!(
                "ALTER ROUTINE {}({}) OWNER TO {}",
                qualified(&f.schema, &f.name),
                f.args,
                q(&want)
            )));
        }
    }
    steps
}

fn steps(plan: &RolePlan, state: &State, opts: &ReconcileOptions<'_>) -> DbResult<Vec<Step>> {
    let mut out = role_steps(plan, state, opts)?;
    out.extend(membership_steps(plan, state));

    let mut creating = BTreeSet::new();
    for p in &plan.plugins {
        if let (Some(schema), Some(owner)) = (&p.schema, &p.owner)
            && !state.schemas.contains_key(schema)
        {
            out.push(Step::plain(format!(
                "CREATE SCHEMA {} AUTHORIZATION {}",
                q(schema),
                q(owner)
            )));
            creating.insert(schema.clone());
        }
    }
    out.extend(ownership_steps(plan, state));

    let desired = desired_acl(plan, state, &creating);
    let revoke: BTreeSet<Acl> = state.acl.difference(&desired).cloned().collect();
    let mut grant: BTreeSet<Acl> = desired.difference(&state.acl).cloned().collect();
    // Revoking a privilege on a whole table revokes it on each column too: grant again the
    // column privileges the plan keeps.
    for r in revoke.iter().filter(|r| r.column.is_empty()) {
        grant.extend(
            desired
                .iter()
                .filter(|d| {
                    !d.column.is_empty()
                        && d.kind == r.kind
                        && d.schema == r.schema
                        && d.object == r.object
                        && d.privilege == r.privilege
                        && d.grantee == r.grantee
                })
                .cloned(),
        );
    }
    out.extend(acl_steps(plan, &revoke, false));
    out.extend(acl_steps(plan, &grant, true));

    let desired = desired_default_acl(plan);
    let revoke: BTreeSet<DefaultAcl> = state.default_acl.difference(&desired).cloned().collect();
    let grant: BTreeSet<DefaultAcl> = desired
        .difference(&state.default_acl)
        .filter(|d| state.schemas.contains_key(&d.schema) || creating.contains(&d.schema))
        .cloned()
        .collect();
    out.extend(default_acl_steps(&revoke, false));
    out.extend(default_acl_steps(&grant, true));
    Ok(out)
}

async fn execute(conn: &mut PgConnection, steps: &[Step]) -> DbResult<()> {
    let mut tx = conn.begin().await.map_err(DbError::sql)?;
    let mut acting: Option<&str> = None;
    for step in steps {
        if step.as_role.as_deref() != acting {
            let switch = match &step.as_role {
                Some(role) => format!("SET LOCAL ROLE {}", q(role)),
                None => "RESET ROLE".to_owned(),
            };
            sqlx::raw_sql(sqlx::AssertSqlSafe(switch))
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    DbError::Roles(format!("act as {:?}: {}", step.as_role, describe(&e)))
                })?;
            acting = step.as_role.as_deref();
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(step.sql.clone()))
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                let hint = if e
                    .as_database_error()
                    .and_then(sqlx::error::DatabaseError::code)
                    .is_some_and(|c| c == "42501")
                {
                    " (objects created in `off` mode, or a missing bootstrap step, need \
                     `ever-one db-roles bootstrap` as a superuser)"
                } else {
                    ""
                };
                DbError::Roles(format!("`{}`: {}{hint}", step.report(), describe(&e)))
            })?;
    }
    if acting.is_some() {
        sqlx::raw_sql("RESET ROLE")
            .execute(&mut *tx)
            .await
            .map_err(DbError::sql)?;
    }
    tx.commit().await.map_err(DbError::sql)
}

fn fingerprint_schema(plan: &RolePlan) -> String {
    format!("roles:{}", plan.names.prefix())
}

async fn stored_fingerprint(conn: &mut PgConnection, plan: &RolePlan) -> DbResult<Option<String>> {
    if !table_exists(conn).await? {
        return Ok(None);
    }
    sqlx::query_scalar("SELECT checksum FROM one_migrations WHERE schema_name = $1 AND version = 0")
        .bind(fingerprint_schema(plan))
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| DbError::from_sqlx(&e))
}

/// Brings the database's roles, memberships, schema owners, grants and default privileges to
/// what `plan` wants, issuing only what differs. Runs in one transaction.
///
/// As the migrator it creates roles (`CREATEROLE`), grants memberships (it holds `ADMIN` on
/// every managed role) and issues grants as each object's owner. Handing over objects owned by
/// a role outside the plan (created in `off` mode) needs a superuser: [`bootstrap`].
///
/// # Errors
/// [`DbError::Roles`] naming the statement the database refused.
pub async fn reconcile(
    conn: &mut PgConnection,
    plan: &RolePlan,
    opts: &ReconcileOptions<'_>,
) -> DbResult<ReconcileReport> {
    let state = read_state(conn, plan).await?;
    let steps = steps(plan, &state, opts)?;
    let report = ReconcileReport {
        statements: steps.iter().map(Step::report).collect(),
        orphans: state.orphans.clone(),
    };
    if opts.dry_run {
        return Ok(report);
    }
    if !steps.is_empty() {
        execute(conn, &steps).await?;
    }
    let fingerprint = plan.fingerprint();
    if table_exists(conn).await?
        && stored_fingerprint(conn, plan).await?.as_deref() != Some(fingerprint.as_str())
    {
        sqlx::query(
            "INSERT INTO one_migrations (schema_name, version, name, checksum)
             VALUES ($1, 0, 'database roles', $2)
             ON CONFLICT (schema_name, version)
             DO UPDATE SET checksum = EXCLUDED.checksum, applied_at = now()",
        )
        .bind(fingerprint_schema(plan))
        .bind(&fingerprint)
        .execute(&mut *conn)
        .await
        .map_err(sql_err("record the role plan in one_migrations"))?;
    }
    Ok(report)
}

async fn table_exists(conn: &mut PgConnection) -> DbResult<bool> {
    sqlx::query_scalar("SELECT to_regclass('public.one_migrations') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::sql)
}

/// Whether the database was last reconciled for exactly this plan (the runtime refuses to start
/// otherwise: run `ever-one migrate`).
///
/// # Errors
/// [`DbError::Sql`] when `one_migrations` cannot be read.
pub async fn plan_is_current(pool: &PgPool, plan: &RolePlan) -> DbResult<bool> {
    let mut conn = pool.acquire().await.map_err(|e| DbError::from_sqlx(&e))?;
    Ok(stored_fingerprint(&mut conn, plan).await?.as_deref() == Some(plan.fingerprint().as_str()))
}

/// What [`migrate`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrateReport {
    /// The reconciles before, between and after the migrations.
    pub roles: ReconcileReport,
    /// Each set, as its owner applied it.
    pub applied: Vec<AppliedReport>,
}

/// `ever-one migrate` in a role mode, as the migrator, under the migration lock: reconcile, then
/// apply every set as its schema's owner, reconciling again once the core tables exist (plugin
/// keys reference them) and once at the end (grants on new core tables). A dry run reconciles
/// without changing anything and applies nothing.
///
/// # Errors
/// [`DbError::Roles`] for a set whose schema the plan does not know, and anything [`reconcile`]
/// or [`crate::migrate::apply_as`] returns.
pub async fn migrate(
    pool: &PgPool,
    plan: &RolePlan,
    sets: &[MigrationSet],
    opts: &ReconcileOptions<'_>,
) -> DbResult<MigrateReport> {
    let mut planned = Vec::with_capacity(sets.len());
    for set in sets {
        if !set.is_well_ordered() {
            return Err(DbError::MigrationOutOfOrder {
                schema: set.schema.to_owned(),
            });
        }
        let owner = plan
            .owner_of_schema(set.schema)
            .ok_or_else(|| DbError::Roles(format!("no owner role for schema `{}`", set.schema)))?;
        planned.push((set, owner));
    }
    let mut conn = pool.acquire().await.map_err(|e| DbError::from_sqlx(&e))?;
    lock(&mut conn).await?;
    let outcome = migrate_locked(&mut conn, plan, &planned, opts).await;
    unlock(&mut conn).await;
    outcome
}

async fn migrate_locked(
    conn: &mut PgConnection,
    plan: &RolePlan,
    sets: &[(&MigrationSet, String)],
    opts: &ReconcileOptions<'_>,
) -> DbResult<MigrateReport> {
    let mut report = MigrateReport {
        roles: reconcile(conn, plan, opts).await?,
        applied: Vec::new(),
    };
    if opts.dry_run {
        return Ok(report);
    }
    let again = ReconcileOptions {
        rotate_passwords: false,
        ..*opts
    };
    let (mut core_changed, mut changed) = (false, false);
    for (set, owner) in sets {
        if set.schema != "core" && core_changed {
            report.roles.extend(reconcile(conn, plan, &again).await?);
            core_changed = false;
        }
        let applied = apply_locked(conn, set, Some(owner.as_str())).await?;
        if !applied.applied.is_empty() {
            changed = true;
            core_changed |= set.schema == "core";
        }
        report.applied.push(applied);
    }
    if changed {
        report.roles.extend(reconcile(conn, plan, &again).await?);
    }
    Ok(report)
}

// ── superuser operations ───────────────────────────────────────────────────────────────────

/// What [`bootstrap`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootstrapReport {
    /// The role that owned the objects before (`DATABASE_URL`'s user in `off`), now bridged.
    pub legacy: Option<String>,
    /// Every statement, in order.
    pub statements: Vec<String>,
    /// As [`ReconcileReport::orphans`].
    pub orphans: Vec<String>,
}

async fn require_superuser(conn: &mut PgConnection, what: &str) -> DbResult<()> {
    let superuser: Option<bool> =
        sqlx::query_scalar("SELECT rolsuper FROM pg_roles WHERE rolname = current_user")
            .fetch_optional(&mut *conn)
            .await
            .map_err(DbError::sql)?;
    if superuser == Some(true) {
        Ok(())
    } else {
        Err(DbError::Roles(format!(
            "{what} needs a superuser (ONE_DB_ADMIN_URL)"
        )))
    }
}

async fn role_exists(conn: &mut PgConnection, role: &str) -> DbResult<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)")
        .bind(role)
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::sql)
}

/// `ever-one db-roles bootstrap`, once per database, as a superuser: creates the bookkeeping
/// table and the migrator (or adopts an existing one), reconciles everything (which also hands
/// every managed object to its owner role), then keeps a **legacy bridge**: the previous owner
/// `legacy` (by default whoever owned `one_migrations`) becomes a member of every owner role, so
/// `ONE_DB_ROLES=off` with the old `DATABASE_URL` keeps working unchanged — an instant
/// rollback. Re-running it is safe, and hands over again anything created in `off` meanwhile.
///
/// # Errors
/// [`DbError::Roles`] when not connected as a superuser, or naming a refused statement.
pub async fn bootstrap(
    admin: &mut PgConnection,
    plan: &RolePlan,
    key: &RoleKey,
    legacy: Option<&str>,
    dry_run: bool,
) -> DbResult<BootstrapReport> {
    require_superuser(admin, "bootstrap").await?;
    lock(admin).await?;
    let outcome = bootstrap_locked(admin, plan, key, legacy, dry_run).await;
    unlock(admin).await;
    outcome
}

async fn bootstrap_locked(
    admin: &mut PgConnection,
    plan: &RolePlan,
    key: &RoleKey,
    legacy: Option<&str>,
    dry_run: bool,
) -> DbResult<BootstrapReport> {
    let managed = plan.role_names();
    let legacy = match legacy {
        Some(role) => {
            if !role_exists(admin, role).await? {
                return Err(DbError::Roles(format!(
                    "legacy role `{role}` does not exist"
                )));
            }
            Some(role.to_owned())
        }
        None => sqlx::query_scalar::<_, String>(
            "SELECT pg_get_userbyid(relowner)::text FROM pg_class
             WHERE oid = to_regclass('public.one_migrations')",
        )
        .fetch_optional(&mut *admin)
        .await
        .map_err(DbError::sql)?
        .filter(|owner| !managed.contains(owner)),
    };
    let mut report = BootstrapReport {
        legacy: legacy.clone(),
        ..BootstrapReport::default()
    };

    let create = Step::plain(crate::migrate::BOOKKEEPING.to_owned());
    report.statements.push(create.report());
    if !dry_run {
        execute(admin, &[create]).await?;
    }

    let reconciled = reconcile(
        admin,
        plan,
        &ReconcileOptions {
            dry_run,
            rotate_passwords: false,
            key: Some(key),
        },
    )
    .await?;
    report.statements.extend(reconciled.statements);
    report.orphans = reconciled.orphans;

    let mut after = Vec::new();
    if let Some(legacy) = &legacy {
        let bridged: Vec<String> = sqlx::query_scalar(
            "SELECT r.rolname::text FROM pg_auth_members am
             JOIN pg_roles r ON r.oid = am.roleid JOIN pg_roles m ON m.oid = am.member
             WHERE m.rolname = $1 AND am.inherit_option",
        )
        .bind(legacy)
        .fetch_all(&mut *admin)
        .await
        .map_err(DbError::sql)?;
        let owners = plan
            .plugins
            .iter()
            .filter_map(|p| p.owner.clone())
            .chain([plan.names.owner_core()]);
        for owner in owners {
            if !bridged.contains(&owner) {
                after.push(Step::plain(format!(
                    "GRANT {} TO {} WITH INHERIT TRUE, SET FALSE",
                    q(&owner),
                    q(legacy)
                )));
            }
        }
    }
    let public_open: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM pg_namespace n
             CROSS JOIN LATERAL aclexplode(coalesce(n.nspacl, acldefault('n', n.nspowner))) a
             WHERE n.nspname = 'public' AND a.grantee = 0 AND a.privilege_type = 'CREATE')",
    )
    .fetch_one(&mut *admin)
    .await
    .map_err(DbError::sql)?;
    if public_open {
        after.push(Step::plain(
            "REVOKE CREATE ON SCHEMA public FROM PUBLIC".to_owned(),
        ));
    }
    report.statements.extend(after.iter().map(Step::report));
    if !dry_run && !after.is_empty() {
        execute(admin, &after).await?;
    }
    Ok(report)
}

/// The roles outside the plan that inherit an owner role: the legacy bridge.
async fn bridge_members(
    admin: &mut PgConnection,
    plan: &RolePlan,
) -> DbResult<Vec<(String, String, String)>> {
    let managed = plan.role_names();
    let rows = sqlx::query(
        "SELECT r.rolname::text AS role, m.rolname::text AS member, g.rolname::text AS grantor
         FROM pg_auth_members am
         JOIN pg_roles r ON r.oid = am.roleid
         JOIN pg_roles m ON m.oid = am.member
         JOIN pg_roles g ON g.oid = am.grantor
         WHERE r.rolname::text = ANY($1) AND NOT (m.rolname::text = ANY($2))",
    )
    .bind(
        plan.plugins
            .iter()
            .filter_map(|p| p.owner.clone())
            .chain([plan.names.owner_core()])
            .collect::<Vec<_>>(),
    )
    .bind(&managed)
    .fetch_all(&mut *admin)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|r| Ok((text(r, "role")?, text(r, "member")?, text(r, "grantor")?)))
        .collect()
}

/// `ever-one db-roles retire-legacy`: revokes the legacy bridge (from `legacy`, or from every
/// role outside the plan that has it) and, with `nologin`, stops that role logging in. After
/// this, rolling back to `off` needs [`revert`].
///
/// # Errors
/// [`DbError::Roles`] when not a superuser or nothing is bridged.
pub async fn retire_legacy(
    admin: &mut PgConnection,
    plan: &RolePlan,
    legacy: Option<&str>,
    nologin: bool,
    dry_run: bool,
) -> DbResult<Vec<String>> {
    require_superuser(admin, "retire-legacy").await?;
    let bridge: Vec<_> = bridge_members(admin, plan)
        .await?
        .into_iter()
        .filter(|(_, member, _)| legacy.is_none_or(|l| l == member))
        .collect();
    if bridge.is_empty() {
        return Err(DbError::Roles("no legacy bridge to retire".into()));
    }
    let mut steps: Vec<Step> = bridge
        .iter()
        .map(|(role, member, grantor)| {
            Step::plain(format!(
                "REVOKE {} FROM {} GRANTED BY {}",
                q(role),
                q(member),
                q(grantor)
            ))
        })
        .collect();
    if nologin {
        let members: BTreeSet<&String> = bridge.iter().map(|(_, m, _)| m).collect();
        for member in members {
            steps.push(Step::plain(format!("ALTER ROLE {} NOLOGIN", q(member))));
        }
    }
    if !dry_run {
        execute(admin, &steps).await?;
    }
    Ok(steps.iter().map(Step::report).collect())
}

/// `ever-one db-roles revert --to <role>`: gives every object the owner roles own in this
/// database back to `to` (`REASSIGN OWNED`), which is the state before [`bootstrap`]. Then run
/// with `ONE_DB_ROLES=off` and `DATABASE_URL` as `to`.
///
/// # Errors
/// [`DbError::Roles`] when not a superuser or `to` does not exist.
pub async fn revert(
    admin: &mut PgConnection,
    plan: &RolePlan,
    to: &str,
    dry_run: bool,
) -> DbResult<Vec<String>> {
    require_superuser(admin, "revert").await?;
    if !role_exists(admin, to).await? {
        return Err(DbError::Roles(format!("role `{to}` does not exist")));
    }
    let owners: Vec<String> = plan
        .plugins
        .iter()
        .filter_map(|p| p.owner.clone())
        .chain([plan.names.owner_core()])
        .collect();
    let existing: Vec<String> =
        sqlx::query_scalar("SELECT rolname::text FROM pg_roles WHERE rolname::text = ANY($1)")
            .bind(&owners)
            .fetch_all(&mut *admin)
            .await
            .map_err(DbError::sql)?;
    if existing.is_empty() {
        return Ok(Vec::new());
    }
    let step = Step::plain(format!(
        "REASSIGN OWNED BY {} TO {}",
        existing.iter().map(|o| q(o)).collect::<Vec<_>>().join(", "),
        q(to)
    ));
    if !dry_run {
        execute(admin, std::slice::from_ref(&step)).await?;
    }
    Ok(vec![step.report()])
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use ever_one_plugin_api::CoreAccess;

    use super::{
        APP_CORE, BASE, CORE_SEQUENCES, CORE_TABLES, DomainMap, MIGRATOR, OWNER_REFERENCES,
        PluginRoles, RoleKey, RoleNames, RolePlan, bundle, derive_password, scram_verifier_with,
    };

    fn plugins() -> Vec<PluginRoles<'static>> {
        vec![
            PluginRoles {
                id: "auth",
                schema: None,
                core_access: &[CoreAccess::Identity, CoreAccess::Directory],
            },
            PluginRoles {
                id: "secrets-ever",
                schema: Some("p_secrets_ever"),
                core_access: &[],
            },
            PluginRoles {
                id: "webhooks",
                schema: Some("p_webhooks"),
                core_access: &[],
            },
            PluginRoles {
                id: "contact",
                schema: Some("p_contact"),
                core_access: &[],
            },
        ]
    }

    fn plan(domains: &str) -> RolePlan {
        RolePlan::build(
            RoleNames::new("one").unwrap(),
            &plugins(),
            &DomainMap::parse(domains).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn role_names_fit_postgres_identifiers() {
        let longest_id = "a".repeat(32);
        let names = RoleNames::new(&"p".repeat(RoleNames::MAX_PREFIX)).unwrap();
        let plan = RolePlan::build(
            names,
            &[PluginRoles {
                id: &longest_id,
                schema: Some("p_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                core_access: CoreAccess::ALL,
            }],
            &DomainMap::default(),
        )
        .unwrap();
        for role in &plan.roles {
            assert!(role.name.len() <= 63, "{} is too long", role.name);
        }
        assert!(RoleNames::new(&"p".repeat(RoleNames::MAX_PREFIX + 1)).is_err());
        assert!(RoleNames::new("One").is_err());
        assert!(RoleNames::new("one_").is_err());
        assert!(RoleNames::new("one; DROP").is_err());
        assert_eq!(
            RoleNames::new("one").unwrap().owner("secrets-ever"),
            "one_owner_secrets_ever"
        );
    }

    #[test]
    fn every_app_role_gets_the_base() {
        let plan = plan("");
        for p in &plan.plugins {
            assert!(
                plan.memberships.iter().any(|m| m.role == "one_base"
                    && m.member == p.app
                    && m.inherit
                    && !m.set
                    && !m.admin),
                "{} lacks the base",
                p.app
            );
        }
        assert!(
            plan.memberships
                .iter()
                .any(|m| m.role == "one_bundle_identity" && m.member == "one_app_auth")
        );
        assert!(
            !plan
                .memberships
                .iter()
                .any(|m| m.role.starts_with("one_bundle") && m.member == "one_app_contact"),
            "contact declares nothing"
        );
        // Logins never let a session SET ROLE; only the migrator may act as an owner.
        for m in &plan.memberships {
            if m.member.starts_with("one_login") {
                assert!(m.inherit && !m.set && !m.admin, "{m:?}");
            }
            if m.set {
                assert!(
                    m.member == "one_migrator" && m.role.starts_with("one_owner_") && !m.inherit,
                    "{m:?}"
                );
            }
        }
    }

    #[test]
    fn bundles_name_only_core_tables_and_never_truncate() {
        let mut groups: Vec<&[super::CoreGrant]> = vec![BASE, APP_CORE, MIGRATOR, OWNER_REFERENCES];
        groups.extend(CoreAccess::ALL.iter().map(|a| bundle(*a)));
        for grants in groups {
            for g in grants {
                if g.sequence {
                    assert!(CORE_SEQUENCES.contains(&g.object), "{}", g.object);
                    assert_eq!(g.privileges, ["USAGE"], "{}", g.object);
                } else {
                    assert!(CORE_TABLES.contains(&g.object), "{}", g.object);
                }
                for p in g.privileges {
                    assert!(
                        !["TRUNCATE", "TRIGGER", "MAINTAIN"].contains(p),
                        "{p} on {}",
                        g.object
                    );
                }
            }
        }
        for g in BASE
            .iter()
            .chain(APP_CORE)
            .chain(CoreAccess::ALL.iter().flat_map(|a| bundle(*a)))
        {
            assert!(!g.privileges.contains(&"REFERENCES"), "{}", g.object);
        }
        // The ledger and the audit log are append-only: no group may change or remove a row.
        for g in CoreAccess::ALL
            .iter()
            .flat_map(|a| bundle(*a))
            .chain(BASE)
            .chain(APP_CORE)
        {
            if g.object.starts_with("ledger_") || g.object == "one_audit" {
                assert!(
                    g.privileges
                        .iter()
                        .all(|p| ["SELECT", "INSERT", "USAGE"].contains(p)),
                    "{g:?}"
                );
            }
        }
        // The columns a leak hurts most are readable only where a helper needs them.
        let reads = |g: &&super::CoreGrant, table: &str, column: &str| {
            g.object == table
                && g.privileges.contains(&"SELECT")
                && (g.columns.is_empty() || g.columns.contains(&column))
        };
        assert!(!BASE.iter().any(|g| reads(&g, "one_sessions", "token_hash")));
        assert!(!BASE.iter().any(|g| reads(&g, "one_job", "payload")));
        assert!(!BASE.iter().any(|g| reads(&g, "one_outbox", "data")));
        assert!(!BASE.iter().any(|g| reads(&g, "one_api_keys", "key_hash")));
        assert!(!BASE.iter().any(|g| reads(&g, "one_accounts", "name")));
        assert!(
            !APP_CORE
                .iter()
                .any(|g| g.object == "one_audit" || g.object.starts_with("ledger_")),
            "the core runtime never touches history"
        );
    }

    #[test]
    fn split_is_one_domain_with_the_core() {
        let plan = plan("");
        let all: Vec<&str> = plan
            .memberships
            .iter()
            .filter(|m| m.member == "one_login_all")
            .map(|m| m.role.as_str())
            .collect();
        let mut expected = vec!["one_app_core"];
        expected.extend(plan.plugins.iter().map(|p| p.app.as_str()));
        assert_eq!(all, expected);
        let core: Vec<&str> = plan
            .memberships
            .iter()
            .filter(|m| m.member == "one_login_core")
            .map(|m| m.role.as_str())
            .collect();
        assert_eq!(
            core,
            ["one_app_core"],
            "the core's login holds the core alone"
        );
    }

    #[test]
    fn a_domain_map_names_each_plugin_once_and_never_core() {
        let names = RoleNames::new("one").unwrap();
        let ids = ["auth", "secrets-ever", "webhooks", "contact"];
        let default = DomainMap::default().resolve(&names, &ids).unwrap();
        assert_eq!(default.len(), 4, "one domain per plugin");
        assert_eq!(default[1].login, "one_login_secrets_ever");

        let grouped = DomainMap::parse(r#"{"sealed":["secrets-ever","webhooks"],"rest":"*"}"#)
            .unwrap()
            .resolve(&names, &ids)
            .unwrap();
        let by_name = |n: &str| {
            grouped
                .iter()
                .find(|d| d.name == n)
                .unwrap()
                .plugins
                .clone()
        };
        assert_eq!(by_name("sealed"), ["secrets-ever", "webhooks"]);
        assert_eq!(by_name("rest"), ["auth", "contact"]);

        for bad in [
            r#"{"core":["auth"]}"#,
            r#"{"all":["auth"]}"#,
            r#"{"a":["core"]}"#,
            r#"{"a":["auth"],"b":["auth"]}"#,
            r#"{"a":["nope"]}"#,
            r#"{"a":"*","b":"*"}"#,
            r#"{"Bad":["auth"]}"#,
            r#"{"webhooks":["auth"]}"#,
            r#"["auth"]"#,
        ] {
            let resolved = DomainMap::parse(bad).and_then(|m| m.resolve(&names, &ids));
            assert!(resolved.is_err(), "{bad} was accepted");
        }
    }

    /// RFC 7677 §3: the client proof and the server signature of the example exchange, checked
    /// against a verifier computed here from the password and the example's salt.
    #[test]
    fn scram_verifier_matches_rfc_7677() {
        let salt = STANDARD.decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let verifier = scram_verifier_with("pencil", &salt, NonZeroU32::new(4096).unwrap());
        let (head, keys) = verifier.split_once('$').unwrap().1.split_once('$').unwrap();
        assert_eq!(head, "4096:W22ZaJ0SNY7soEsUEjb6gQ==");
        let (stored, server) = keys.split_once(':').unwrap();
        let stored = STANDARD.decode(stored).unwrap();
        let server = STANDARD.decode(server).unwrap();

        let auth_message = "n=user,r=rOprNGfwEbeRWgbNEkqO,\
            r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,\
            c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        // The server's check: ClientKey = proof XOR HMAC(StoredKey, AuthMessage), and
        // H(ClientKey) must be StoredKey.
        let proof = STANDARD
            .decode("dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=")
            .unwrap();
        let signature = ring::hmac::sign(
            &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &stored),
            auth_message.as_bytes(),
        );
        let client_key: Vec<u8> = proof
            .iter()
            .zip(signature.as_ref())
            .map(|(a, b)| a ^ b)
            .collect();
        assert_eq!(
            ring::digest::digest(&ring::digest::SHA256, &client_key).as_ref(),
            stored.as_slice()
        );
        let server_signature = ring::hmac::sign(
            &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &server),
            auth_message.as_bytes(),
        );
        assert_eq!(
            STANDARD.encode(server_signature.as_ref()),
            "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );
    }

    #[test]
    fn derived_passwords_differ_by_role_and_key() {
        let one = RoleKey::from_bytes([1; 32]);
        let two = RoleKey::from_bytes([2; 32]);
        let a = derive_password(&one, "one_login_core");
        assert_eq!(a, derive_password(&one, "one_login_core"), "stable");
        assert_ne!(a, derive_password(&one, "one_login_webhooks"));
        assert_ne!(a, derive_password(&two, "one_login_core"));
        assert_eq!(a.len(), 43, "256 bits, base64url without padding");
        assert!(
            a.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_eq!(RoleKey::parse(&one.encode()).unwrap(), one);
        assert!(RoleKey::parse("c2hvcnQ=").is_err());
        assert_eq!(format!("{one:?}"), "RoleKey(…)", "never printed");
    }

    #[test]
    fn the_fingerprint_follows_the_plan() {
        assert_eq!(plan("").fingerprint(), plan("").fingerprint());
        assert_ne!(
            plan("").fingerprint(),
            plan(r#"{"sealed":["secrets-ever","webhooks"]}"#).fingerprint()
        );
    }
}
