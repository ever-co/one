//! Access levels and presets (spec 044 / H23 decisions 4, 5; H55 decision 54).
//!
//! A role binding grants a **level**, a built-in **preset**, or a workspace's custom role, inside
//! its scope. Levels are cumulative and grant a hosting plugin's tokens by verb:
//!
//! | Level | Grants |
//! |---|---|
//! | `view` | `read`, except the sensitive reads |
//! | `view-sensitive` | + the sensitive reads (logs, terminals, audit rows) |
//! | `deploy` | + `deploy`, `run`, `approve` |
//! | `write` | + `create`, `write`, `attach`, `use`, `exec` |
//! | `delete` | + `delete` |
//! | `admin` | + `manage`, `install` |
//!
//! A plugin's extra verbs carry the level that grants them ([`ever_one_plugin_api::Plugin::extra_verbs`]).

use std::fmt;

use ever_one_core::AccessScope;

/// An access level, least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Non-sensitive reads.
    View,
    /// Every read.
    ViewSensitive,
    /// Deploys, rollbacks, restarts, promotes, runs, approvals.
    Deploy,
    /// Creating and changing things, attaching, using, a terminal.
    Write,
    /// Deleting.
    Delete,
    /// Bindings, rules and tokens inside the scope.
    Admin,
}

impl Level {
    /// Every level, least to most.
    pub const ALL: [Self; 6] = [
        Self::View,
        Self::ViewSensitive,
        Self::Deploy,
        Self::Write,
        Self::Delete,
        Self::Admin,
    ];

    /// The level's name (`view-sensitive`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::ViewSensitive => "view-sensitive",
            Self::Deploy => "deploy",
            Self::Write => "write",
            Self::Delete => "delete",
            Self::Admin => "admin",
        }
    }

    /// A level by name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.as_str() == name)
    }

    /// The level a hosting verb is granted from (`None` for a verb that is not a hosting verb).
    /// A `read` is [`Level::View`] here; the catalog raises a sensitive read.
    #[must_use]
    pub fn of_verb(verb: &str) -> Option<Self> {
        Some(match verb {
            "read" => Self::View,
            "deploy" | "run" | "approve" => Self::Deploy,
            "create" | "write" | "attach" | "use" | "exec" => Self::Write,
            "delete" => Self::Delete,
            "manage" | "install" => Self::Admin,
            _ => return None,
        })
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A built-in set of rights (decision 5), not editable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Preset {
    /// `view`.
    Viewer,
    /// `write` where the environment is not protected, `view-sensitive` where it is.
    Developer,
    /// `deploy` on every environment in scope (approvals still apply).
    Deployer,
    /// `write` everywhere in scope.
    Operator,
    /// `admin` in scope.
    Admin,
    /// H55 decision 54: one app's restarts, logs, updates, backups, restores and settings, without
    /// a terminal (`write` without `exec`).
    AppOperator,
    /// H55 decision 54: may open the app (`view` and `use`).
    AppUser,
}

impl Preset {
    /// Every preset.
    pub const ALL: [Self; 7] = [
        Self::Viewer,
        Self::Developer,
        Self::Deployer,
        Self::Operator,
        Self::Admin,
        Self::AppOperator,
        Self::AppUser,
    ];

    /// The preset's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Developer => "developer",
            Self::Deployer => "deployer",
            Self::Operator => "operator",
            Self::Admin => "admin",
            Self::AppOperator => "app-operator",
            Self::AppUser => "app-user",
        }
    }

    /// A preset by name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == name)
    }

    /// Whether the preset grants a token of `level` and `verb` on an object at `scope`. An object
    /// outside any environment (a project itself) counts as unprotected.
    #[must_use]
    pub fn allows(self, level: Level, verb: &str, scope: &AccessScope) -> bool {
        match self {
            Self::Viewer => level <= Level::View,
            Self::Developer => {
                if scope.env_protected == Some(true) {
                    level <= Level::ViewSensitive
                } else {
                    level <= Level::Write
                }
            }
            Self::Deployer => level <= Level::Deploy,
            Self::Operator => level <= Level::Write,
            Self::Admin => true,
            Self::AppOperator => level <= Level::Write && verb != "exec",
            Self::AppUser => level == Level::View || verb == "use",
        }
    }

    /// Whether the preset can grant `level`/`verb` anywhere: unconditionally (`Some(false)`), only
    /// outside protected environments (`Some(true)`), or not at all (`None`).
    #[must_use]
    pub fn reaches(self, level: Level, verb: &str) -> Option<bool> {
        let protected = AccessScope {
            env_protected: Some(true),
            ..AccessScope::default()
        };
        let open = AccessScope::default();
        match (
            self.allows(level, verb, &protected),
            self.allows(level, verb, &open),
        ) {
            (true, _) => Some(false),
            (false, true) => Some(true),
            (false, false) => None,
        }
    }

    /// Whether the preset grants anything beyond reads (spec 013 builders).
    #[must_use]
    pub const fn builds(self) -> bool {
        !matches!(self, Self::Viewer)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::AccessScope;

    use super::{Level, Preset};

    fn env(protected: Option<bool>) -> AccessScope {
        AccessScope {
            env_protected: protected,
            ..AccessScope::default()
        }
    }

    /// Scenario 1's table (A-H23-2, the fixed vector): each preset × protected × action.
    #[test]
    #[allow(clippy::too_many_lines, reason = "one row per preset and protection")]
    fn presets_grant_by_level_and_protection() {
        // (preset, protected, read logs, deploy, write, exec, delete, manage)
        let table = [
            (
                Preset::Viewer,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
            ),
            (
                Preset::Viewer,
                true,
                false,
                false,
                false,
                false,
                false,
                false,
            ),
            (
                Preset::Developer,
                false,
                true,
                true,
                true,
                true,
                false,
                false,
            ),
            (
                Preset::Developer,
                true,
                true,
                false,
                false,
                false,
                false,
                false,
            ),
            (
                Preset::Deployer,
                false,
                true,
                true,
                false,
                false,
                false,
                false,
            ),
            (
                Preset::Deployer,
                true,
                true,
                true,
                false,
                false,
                false,
                false,
            ),
            (Preset::Operator, true, true, true, true, true, false, false),
            (Preset::Admin, true, true, true, true, true, true, true),
            (
                Preset::AppOperator,
                true,
                true,
                true,
                true,
                false,
                false,
                false,
            ),
            (
                Preset::AppUser,
                true,
                false,
                false,
                false,
                false,
                false,
                false,
            ),
        ];
        for (preset, protected, logs, deploy, write, exec, delete, manage) in table {
            let scope = env(Some(protected));
            let can = |level, verb| preset.allows(level, verb, &scope);
            assert!(can(Level::View, "read"), "{preset:?}: everyone reads");
            assert_eq!(
                can(Level::ViewSensitive, "read"),
                logs,
                "{preset:?} {protected} logs"
            );
            assert_eq!(
                can(Level::Deploy, "deploy"),
                deploy,
                "{preset:?} {protected} deploy"
            );
            assert_eq!(
                can(Level::Write, "write"),
                write,
                "{preset:?} {protected} write"
            );
            assert_eq!(
                can(Level::Write, "exec"),
                exec,
                "{preset:?} {protected} exec"
            );
            assert_eq!(
                can(Level::Delete, "delete"),
                delete,
                "{preset:?} {protected} delete"
            );
            assert_eq!(
                can(Level::Admin, "manage"),
                manage,
                "{preset:?} {protected} manage"
            );
        }
        assert!(
            Preset::AppUser.allows(Level::Write, "use", &env(None)),
            "opens the app"
        );
        assert!(
            Preset::Developer.allows(Level::Write, "write", &env(None)),
            "a project itself is unprotected"
        );
    }

    #[test]
    fn names_and_reach() {
        for level in Level::ALL {
            assert_eq!(Level::parse(level.as_str()), Some(level));
        }
        for preset in Preset::ALL {
            assert_eq!(Preset::parse(preset.as_str()), Some(preset));
        }
        assert_eq!(Level::parse("root"), None);
        assert_eq!(Level::of_verb("restart"), None);
        assert_eq!(Preset::Developer.reaches(Level::Write, "write"), Some(true));
        assert_eq!(
            Preset::Developer.reaches(Level::ViewSensitive, "read"),
            Some(false)
        );
        assert_eq!(Preset::Developer.reaches(Level::Delete, "delete"), None);
        assert!(!Preset::Viewer.builds() && Preset::Developer.builds());
    }
}
