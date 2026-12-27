//! Roles and permissions.
//!
//! The role model, enforced on every action: a membership holds a **base role** (`owner | admin |
//! member | viewer | guest`) or the name of a **custom role** of the same workspace, which is a
//! flat list of permission tokens. Role bindings (spec 044 / H23, the [`crate::bindings`] module)
//! add rights inside a project, environment, resource or target.
//!
//! Permission tokens are `<plugin>:<verb>`, declared in each plugin's manifest. Base roles grant
//! by verb, so a new plugin's tokens land in the right roles without a table to edit:
//!
//! | role   | grants |
//! |--------|--------|
//! | guest  | `teams:read` only: everything else comes from bindings (H23 decision 3) |
//! | viewer | `*:read`, except the admin reads |
//! | member | `*:read`, `*:write`, `*:create`, `*:use`, `*:attach`, except the admin reads |
//! | admin  | everything except the owner-only tokens |
//! | owner  | everything |
//!
//! The admin reads ([`ADMIN_READS`]) are reads that show other people's details: the audit log
//! names invitees and the sessions behind each change (spec 007 S4). A custom role may still grant
//! them. The list of pending invitations names invitees too, so it needs `teams:invite`, which only
//! admins and owners hold by default (`invite` is not a member's verb).

use std::collections::{BTreeMap, BTreeSet};

use ever_one_core::access::verb_of;

use crate::levels::Level;

/// The base roles, least to most permissive. `guest` (spec 044 / H23 decision 3) is below
/// `viewer`: a member limited to what their role bindings name.
pub const BASE_ROLES: [&str; 5] = ["guest", "viewer", "member", "admin", "owner"];

/// Tokens only an owner holds. `billing:manage` is not one: owners and admins manage billing (rule
/// R25, binding).
pub const OWNER_ONLY: [&str; 2] = ["teams:delete", "teams:transfer"];

/// Read tokens that only admins and owners hold by default, though their verb is `read`.
/// `access:read` names other people and their rights (spec 044 / H23 decision 29).
pub const ADMIN_READS: [&str; 2] = ["audit:read", "access:read"];

/// The core's own tokens (the tenancy layer is core, not a plugin). `programs:read` is the program
/// engine's (spec 023): seeing a workspace's long operations; signalling one needs the permission
/// its definition names. `access:read` and `access:manage` are role bindings, groups, service
/// accounts and their tokens (spec 044 / H23 decision 29). `audit:export` takes the whole log out
/// (decision 24): a team role's, never a role binding's, so admins and owners hold it, and a custom
/// role may.
pub const CORE_PERMISSIONS: [&str; 11] = [
    "teams:read",
    "teams:manage",
    "teams:invite",
    "teams:delete",
    "teams:transfer",
    "audit:read",
    "audit:export",
    "keys:create",
    "programs:read",
    "access:read",
    "access:manage",
];

const MEMBER_VERBS: [&str; 5] = ["read", "write", "create", "use", "attach"];

/// Whether `role` is a base role.
#[must_use]
pub fn is_base(role: &str) -> bool {
    BASE_ROLES.contains(&role)
}

/// The core tokens a role binding may grant inside its scope, with their level: the audit log of
/// the scope (H23 decision 23).
const CORE_SCOPED: [(&str, Level); 1] = [("audit:read", Level::ViewSensitive)];

/// What a hosting plugin declares about its tokens (H23 decision 4).
#[derive(Debug, Clone, Copy)]
pub struct HostingRights<'a> {
    /// The plugin's permission tokens.
    pub tokens: &'a [&'a str],
    /// Its sensitive reads.
    pub sensitive_reads: &'a [&'a str],
    /// Its extra verbs and the level of each.
    pub extra_verbs: &'a [(&'a str, &'a str)],
}

/// Every known permission token: the core's plus every plugin manifest's, and for the tokens a
/// role binding may grant (the hosting plugins' and the audit log's), the level that grants each.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    tokens: BTreeSet<String>,
    levels: BTreeMap<String, Level>,
}

impl Catalog {
    /// A catalog of the core's tokens plus `plugin_tokens`.
    #[must_use]
    pub fn new<'a>(plugin_tokens: impl IntoIterator<Item = &'a str>) -> Self {
        let mut tokens: BTreeSet<String> =
            CORE_PERMISSIONS.iter().map(|t| (*t).to_owned()).collect();
        tokens.extend(plugin_tokens.into_iter().map(str::to_owned));
        let levels = CORE_SCOPED
            .iter()
            .map(|(token, level)| ((*token).to_owned(), *level))
            .collect();
        Self { tokens, levels }
    }

    /// The catalog with the hosting plugins' tokens grantable by role bindings. A token whose
    /// verb has no level (a plugin the boot check did not see) stays out.
    #[must_use]
    pub fn with_hosting<'a>(
        mut self,
        plugins: impl IntoIterator<Item = HostingRights<'a>>,
    ) -> Self {
        for plugin in plugins {
            for token in plugin.tokens {
                let verb = verb_of(token);
                let level = match plugin.extra_verbs.iter().find(|(v, _)| *v == verb) {
                    Some((_, level)) => Level::parse(level),
                    None if plugin.sensitive_reads.contains(token) => Some(Level::ViewSensitive),
                    None => Level::of_verb(verb),
                };
                if let Some(level) = level {
                    self.tokens.insert((*token).to_owned());
                    self.levels.insert((*token).to_owned(), level);
                }
            }
        }
        self
    }

    /// The level that grants `token` inside a scope, if a role binding may grant it at all.
    #[must_use]
    pub fn level_of(&self, token: &str) -> Option<Level> {
        self.levels.get(token).copied()
    }

    /// Every token a role binding may grant, with its level.
    pub fn scoped(&self) -> impl Iterator<Item = (&str, Level)> {
        self.levels.iter().map(|(t, l)| (t.as_str(), *l))
    }

    /// Whether `token` exists.
    #[must_use]
    pub fn contains(&self, token: &str) -> bool {
        self.tokens.contains(token)
    }

    /// All tokens.
    pub fn all(&self) -> impl Iterator<Item = &str> {
        self.tokens.iter().map(String::as_str)
    }

    /// What a base role grants.
    #[must_use]
    pub fn grants_of(&self, role: &str) -> BTreeSet<String> {
        self.tokens
            .iter()
            .filter(|token| grants(role, token))
            .cloned()
            .collect()
    }
}

/// Whether a base role grants a token.
#[must_use]
pub fn grants(role: &str, token: &str) -> bool {
    let verb = token.rsplit_once(':').map_or("", |(_, v)| v);
    match role {
        "guest" => token == "teams:read",
        "owner" => true,
        "admin" => !OWNER_ONLY.contains(&token),
        "member" => MEMBER_VERBS.contains(&verb) && !ADMIN_READS.contains(&token),
        "viewer" => verb == "read" && !ADMIN_READS.contains(&token),
        _ => false,
    }
}

/// A builder holds anything beyond read (spec 001 D18, as spec 013 refines it): viewers and
/// read-only custom roles are free. A member whose role bindings grant more is a builder too
/// ([`crate::TenancyAuthorizer::builds_through_bindings`]).
#[must_use]
pub fn is_builder(granted: &BTreeSet<String>) -> bool {
    granted
        .iter()
        .any(|t| t.rsplit_once(':').is_some_and(|(_, verb)| verb != "read"))
}

/// Validates a custom role name: `[a-z][a-z0-9-]{0,31}`, not a base role.
#[must_use]
pub fn valid_custom_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !is_base(name)
        && !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{Catalog, grants, is_builder, valid_custom_name};

    #[test]
    fn only_roles_that_grant_more_than_read_are_builders() {
        let catalog = Catalog::new([
            "projects:read",
            "projects:write",
            "projects:manage",
            "billing:read",
            "billing:manage",
            "console:attach",
        ]);
        assert!(
            !is_builder(&catalog.grants_of("viewer")),
            "viewers are free"
        );
        for role in ["member", "admin", "owner"] {
            assert!(is_builder(&catalog.grants_of(role)), "{role}");
        }
        let set = |tokens: &[&str]| -> BTreeSet<String> {
            tokens.iter().map(|t| (*t).to_owned()).collect()
        };
        assert!(
            !is_builder(&set(&["projects:read", "billing:read"])),
            "a read-only custom role is free"
        );
        assert!(is_builder(&set(&["console:attach"])));
        assert!(!is_builder(&BTreeSet::new()));
    }

    #[test]
    fn base_roles_grant_by_verb() {
        assert!(grants("viewer", "projects:read"));
        assert!(!grants("viewer", "projects:write"));
        assert!(grants("member", "projects:write"));
        assert!(grants("member", "console:attach"));
        assert!(!grants("member", "projects:manage"));
        assert!(grants("admin", "projects:manage"));
        assert!(!grants("admin", "teams:delete"), "owner-only");
        assert!(grants("admin", "billing:manage"), "R25: owner and admin");
        assert!(!grants("member", "billing:manage"));
        assert!(grants("member", "billing:read"));
        assert!(grants("owner", "teams:delete"));
        assert!(
            !grants("viewer", "audit:read"),
            "S4: the audit log names people"
        );
        assert!(!grants("member", "audit:read"));
        assert!(grants("admin", "audit:read") && grants("owner", "audit:read"));
        assert!(grants("admin", "audit:export") && grants("owner", "audit:export"));
        assert!(!grants("member", "audit:export") && !grants("viewer", "audit:export"));
        assert!(
            !grants("mystery", "projects:read"),
            "unknown roles grant nothing"
        );
        assert!(grants("guest", "teams:read"), "H23 decision 3");
        assert!(!grants("guest", "projects:read") && !grants("guest", "audit:read"));
    }

    #[test]
    fn the_catalog_includes_core_and_plugin_tokens() {
        let catalog = Catalog::new(["projects:read", "projects:manage"]);
        assert!(catalog.contains("teams:invite"));
        assert!(catalog.contains("projects:manage"));
        let viewer = catalog.grants_of("viewer");
        assert!(viewer.contains("projects:read") && viewer.contains("teams:read"));
        assert!(!viewer.contains("projects:manage"));
    }

    /// H23 decision 4: a hosting plugin's tokens get the level of their verb, a sensitive read
    /// and an extra verb their declared one; a workspace-level plugin's tokens are not scoped.
    #[test]
    fn hosting_tokens_have_levels() {
        use super::HostingRights;
        use crate::levels::Level;
        let catalog =
            Catalog::new(["billing:read", "billing:manage"]).with_hosting([HostingRights {
                tokens: &[
                    "logs:read",
                    "logs:query",
                    "backups:read",
                    "backups:restore",
                    "backups:delete",
                ],
                sensitive_reads: &["logs:read"],
                extra_verbs: &[("restore", "deploy")],
            }]);
        assert_eq!(catalog.level_of("backups:read"), Some(Level::View));
        assert_eq!(catalog.level_of("logs:read"), Some(Level::ViewSensitive));
        assert_eq!(catalog.level_of("backups:restore"), Some(Level::Deploy));
        assert_eq!(catalog.level_of("backups:delete"), Some(Level::Delete));
        assert_eq!(
            catalog.level_of("logs:query"),
            None,
            "an unchecked verb is never granted"
        );
        assert_eq!(catalog.level_of("billing:manage"), None, "workspace-level");
        assert_eq!(catalog.level_of("teams:manage"), None);
        assert_eq!(catalog.level_of("audit:read"), Some(Level::ViewSensitive));
        assert_eq!(catalog.level_of("audit:export"), None, "a team role's");
        assert!(catalog.contains("backups:restore"));
    }

    #[test]
    fn custom_role_names() {
        assert!(valid_custom_name("deployer"));
        assert!(!valid_custom_name("admin"), "base names are reserved");
        assert!(!valid_custom_name("guest"), "guest too");
        assert!(!valid_custom_name("Deployer"));
        assert!(!valid_custom_name(""));
    }
}
