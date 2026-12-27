//! The framework's catalogue (rule R83): what a project can add with `0 add`.
//!
//! The list is `@ever-zero/catalog`'s own: `scripts/sync-catalog.mjs` reads the alias table and the
//! skills catalogue from a Zero checkout into `fixtures/catalog.json`, which is embedded here.
//! Ever One adds nothing to it and refuses any name that is not in it.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

/// What `0 add <plugin>` and `0 remove <plugin>` may change in the checkout: the `plugins:` entry,
/// the package manifest, and the lockfile. The lockfiles are one group of alternatives: the
/// runner commits the one the project tracks, and a new one only when it tracks none.
pub(crate) const PACKAGE_PATHS: &[&str] = &[
    "ever.yml",
    "package.json",
    "pnpm-lock.yaml|package-lock.json|yarn.lock|bun.lock|bun.lockb",
];
/// Where `0 add <skill>` writes the skill.
pub(crate) const SKILL_PATHS: &[&str] = &[".ever/skills"];

/// The vendored catalogue.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Catalog {
    pub(crate) source: String,
    pub(crate) commit: String,
    /// The framework package it comes from (`@ever-zero/catalog`).
    #[serde(rename = "catalog")]
    pub(crate) package: String,
    pub(crate) version: String,
    pub(crate) plugins: Vec<PluginEntry>,
    pub(crate) skills: Vec<SkillEntry>,
}

/// One package `0 add` resolves to.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PluginEntry {
    /// The published package (`@ever-zero/deploy-vercel`); the census names plugins by it.
    pub(crate) package: String,
    /// The short name people type (`vercel`).
    pub(crate) name: String,
    pub(crate) aliases: Vec<String>,
    /// The catalogue's own grouping (`Deploy targets`).
    pub(crate) group: String,
    /// `false` for the framework's own packages and the catalogue itself.
    pub(crate) addable: bool,
    pub(crate) description: String,
    /// The secret names it reads (values live in Secrets).
    pub(crate) secrets: Vec<String>,
}

/// One skill `0 add` pulls into `.ever/skills/`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SkillEntry {
    pub(crate) name: String,
    pub(crate) family: String,
    /// `default`, `recommended` or `optional`.
    pub(crate) rank: String,
    pub(crate) description: String,
    /// When to pick it.
    pub(crate) when: String,
}

static CATALOG: LazyLock<Option<Catalog>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../fixtures/catalog.json"))
        .inspect_err(|e| tracing::error!(error = %e, "integrations: the catalogue does not parse"))
        .ok()
});

/// The catalogue (`None` only if the embedded file is broken, which a test rules out).
pub(crate) fn get() -> Option<&'static Catalog> {
    CATALOG.as_ref()
}

/// What a name adds, resolved the way `0 add` resolves it: a catalogued skill first, then a
/// package by its name, an alias or the package itself.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Addition {
    Plugin(&'static PluginEntry),
    Skill(&'static SkillEntry),
}

impl Addition {
    /// The paths the change may touch, for the runner to push.
    pub(crate) fn paths(self) -> &'static [&'static str] {
        match self {
            Self::Plugin(_) => PACKAGE_PATHS,
            Self::Skill(_) => SKILL_PATHS,
        }
    }

    /// The name passed to `0 add`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Plugin(p) => &p.package,
            Self::Skill(s) => &s.name,
        }
    }
}

/// Finds `name` in the catalogue.
pub(crate) fn find(name: &str) -> Option<Addition> {
    let catalog = get()?;
    if let Some(skill) = catalog.skills.iter().find(|s| s.name == name) {
        return Some(Addition::Skill(skill));
    }
    catalog
        .plugins
        .iter()
        .find(|p| p.package == name || p.aliases.iter().any(|a| a == name))
        .map(Addition::Plugin)
}

#[cfg(test)]
mod tests {
    use super::{Addition, find, get};

    #[test]
    fn the_catalogue_is_the_frameworks() {
        let catalog = get().expect("fixtures/catalog.json parses");
        assert_eq!(catalog.package, "@ever-zero/catalog");
        assert!(!catalog.commit.is_empty());
        assert!(!catalog.plugins.is_empty() && !catalog.skills.is_empty());
        for p in &catalog.plugins {
            assert!(p.package.starts_with('@'), "{} is a package", p.package);
            assert!(
                p.aliases.contains(&p.name),
                "{} is one of its aliases",
                p.name
            );
            assert!(super::super::valid_name(&p.package), "{}", p.package);
        }
        for s in &catalog.skills {
            assert!(super::super::valid_name(&s.name), "{}", s.name);
        }
        // The framework's own packages are listed (so `0 add` resolves them) but not offered.
        assert!(
            catalog
                .plugins
                .iter()
                .any(|p| p.package == "@ever-zero/kernel" && !p.addable)
        );
    }

    #[test]
    fn names_resolve_like_0_add() {
        let Some(Addition::Plugin(p)) = find("vercel") else {
            panic!("an alias resolves to its package");
        };
        assert_eq!(p.package, "@ever-zero/deploy-vercel");
        assert!(matches!(
            find("@ever-zero/deploy-vercel"),
            Some(Addition::Plugin(_))
        ));
        assert!(matches!(find("query-postgres"), Some(Addition::Skill(_))));
        assert!(
            find("ever-plugin-anything").is_none(),
            "not in the catalogue"
        );
        assert_eq!(
            find("vercel").map(Addition::name),
            Some("@ever-zero/deploy-vercel")
        );
        assert_eq!(
            find("seo-audit").map(Addition::paths),
            Some(super::SKILL_PATHS)
        );
    }
}
