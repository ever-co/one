//! Plugin identity and declared capabilities.
//!
//! A manifest is `&'static` data compiled into the plugin. It is the plugin's identity, its
//! version, and — the part that matters — the exhaustive list of what it is *allowed* to do: the
//! capabilities it uses, the permission tokens it introduces, and the outbound hosts it may call
//! (constitution I, least privilege). The host denies anything not declared here, so a capability
//! is a promise the plugin makes in public rather than a permission it discovers at runtime.

use core::fmt;

use serde::{Deserialize, Serialize};

/// A plugin's stable identifier: the routing key, the schema name, the feature flag.
///
/// Lowercase ASCII letters, digits and hyphens. One id, many derivations — the crate
/// `ever-one-plugin-projects`, the schema `p_projects`, the feature `plugin-projects`, the route
/// prefix `/v1/projects`, the topic namespace `projects:` and the frontend package
/// `@ever-one/plugin-projects` all come from `projects`, so a partial rename cannot half-succeed
/// silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct PluginId(&'static str);

impl PluginId {
    /// Wraps a static string as an id.
    ///
    /// `const` so it can be used in a `static` manifest. Validity is asserted by
    /// [`PluginId::is_valid`], which the host checks at registration — a `const fn` cannot return
    /// a useful error, and panicking in a constant is a worse failure than a clear boot error.
    #[must_use]
    pub const fn new(id: &'static str) -> Self {
        Self(id)
    }

    /// The raw identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }

    /// Whether the id obeys the naming rule: non-empty, ≤ 32 bytes, `[a-z0-9-]`, starting with a
    /// letter and not ending with a hyphen.
    #[must_use]
    pub fn is_valid(self) -> bool {
        let bytes = self.0.as_bytes();
        let Some(&first) = bytes.first() else {
            return false;
        };
        bytes.len() <= 32
            && first.is_ascii_lowercase()
            && bytes.last() != Some(&b'-')
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    }

    /// The Postgres schema this plugin owns: `p_{id}` with hyphens as underscores.
    #[must_use]
    pub fn schema_name(self) -> String {
        format!("p_{}", self.0.replace('-', "_"))
    }

    /// The HTTP prefix this plugin's routes are mounted under: `/v1/{id}`.
    #[must_use]
    pub fn route_prefix(self) -> String {
        format!("/v1/{}", self.0)
    }
}

impl fmt::Display for PluginId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// A capability-shaped service one plugin provides and others consume.
///
/// Plugins depend on **services, never on each other**. `deployments` requires `project-registry`;
/// which plugin provides it is a composition decision made at the root. This indirection is what
/// makes providers swappable, and it is why the tier rule can forbid sibling dependencies outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct ServiceId(&'static str);

impl ServiceId {
    /// Names a service.
    #[must_use]
    pub const fn new(id: &'static str) -> Self {
        Self(id)
    }

    /// The raw name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for ServiceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// What a plugin is permitted to do.
///
/// Declaring a capability is necessary but not sufficient: the host still gates each use. The
/// privileged ones (money, secret values, writes to a user's repositories) are listed at boot so a
/// reviewer can answer "which plugins can touch X?" by reading a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Capability {
    /// Owns a Postgres schema: may ship migrations and write inside `p_{id}`.
    DbOwnSchema,
    /// May read core's published read views. Never another plugin's tables.
    DbReadCore,
    /// May make outbound HTTP calls — only to the hosts its manifest lists.
    HttpOutbound,
    /// May read and write object storage.
    Storage,
    /// May enqueue background jobs.
    JobsEnqueue,
    /// May send notifications.
    NotifySend,
    /// May mount routes under its own prefix `/v1/{id}`.
    PluginRoute,
    /// May serve routes on the internal platform listener (spec 014): mTLS, caller certificates,
    /// never the public listener. The server mounts a plugin's platform routes only with it.
    PlatformApi,
    /// May publish real-time topics under its own namespace.
    RealtimeTopic,
    /// May contribute a page (and its navigation) to the app shell.
    Page,
    /// May contribute admin surfaces.
    AdminUi,
    /// May expose its actions as MCP tools.
    McpTool,
    /// May expose its actions to the embedded assistant.
    AssistantTool,
    /// May register a gate that can veto an action.
    Gate,
    /// May register scheduled work.
    ScheduleCron,
    /// May *propose* a billing movement. The core applies it; the plugin never does.
    MoneyPropose,
    /// May resolve secret values (not just names).
    SecretsRead,
    /// May write to a user's repositories, as the user.
    VcsWrite,
    /// May define durable programs (spec 023): long operations the program engine runs.
    ProgramsRun,
}

impl Capability {
    /// Whether this capability is privileged and therefore demands review.
    #[must_use]
    pub const fn is_privileged(self) -> bool {
        matches!(
            self,
            Self::MoneyPropose | Self::SecretsRead | Self::VcsWrite
        )
    }
}

/// Compile-time plugin identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PluginManifest {
    /// Stable identifier.
    pub id: PluginId,
    /// Human-readable name for the admin surface.
    pub name: &'static str,
    /// Semantic version.
    pub version: &'static str,
    /// One line: what this plugin owns.
    pub description: &'static str,
    /// Everything the plugin is permitted to do. The host denies the rest.
    pub capabilities: &'static [Capability],
    /// The permission tokens this plugin introduces (e.g. `projects:manage`). The tenancy tier
    /// grants them to roles; the plugin checks them through `authorize()`.
    pub permissions: &'static [&'static str],
    /// The hosts this plugin may call (with [`Capability::HttpOutbound`]). Empty means none.
    pub outbound_hosts: &'static [&'static str],
    /// The environment variables this plugin reads, its secrets among them, by name (rule R14).
    /// [`crate::env::var`] hands out only these; a name the operator writes into the plugin's own
    /// config (`token_env` and the like) is read with [`crate::env::operator_named`].
    pub env: &'static [&'static str],
    /// The storage key prefixes this plugin uses (`public/avatars/`, `artifacts/`). The store it
    /// picks refuses any other key (rule R14).
    pub storage: &'static [&'static str],
}

impl PluginManifest {
    /// Whether the plugin declared this capability.
    #[must_use]
    pub fn grants(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }

    /// The privileged capabilities this plugin declares, for the boot log and admin surface.
    pub fn privileged(&self) -> impl Iterator<Item = Capability> + '_ {
        self.capabilities
            .iter()
            .copied()
            .filter(|c| c.is_privileged())
    }

    /// Whether every permission token is namespaced by this plugin's id (`{id}:{verb}`).
    ///
    /// Checked at boot: a plugin minting tokens in another plugin's namespace could grant itself
    /// that plugin's powers through a role.
    #[must_use]
    pub fn permissions_are_namespaced(&self) -> bool {
        self.permissions_are_namespaced_with(&[])
    }

    /// Whether every permission token is `{id}:{verb}` or `{prefix}:{verb}` for one of the
    /// plugin's declared token prefixes ([`crate::Plugin::token_prefixes`]).
    #[must_use]
    pub fn permissions_are_namespaced_with(&self, prefixes: &[&str]) -> bool {
        self.permissions
            .iter()
            .all(|p| in_namespace(self.id.as_str(), prefixes, p, ':'))
    }
}

/// Whether `token` is `<id><sep><rest>` or `<prefix><sep><rest>` for one of `prefixes`, with a
/// non-empty rest: the namespace rule for permission tokens (`:`) and action ids (`.`).
#[must_use]
pub fn in_namespace(id: &str, prefixes: &[&str], token: &str, sep: char) -> bool {
    std::iter::once(id)
        .chain(prefixes.iter().copied())
        .any(|owner| {
            token
                .strip_prefix(owner)
                .and_then(|rest| rest.strip_prefix(sep))
                .is_some_and(|rest| !rest.is_empty())
        })
}

#[cfg(test)]
mod tests {
    use super::{Capability, PluginId, PluginManifest};

    #[test]
    fn ids_follow_the_naming_rule() {
        assert!(PluginId::new("projects").is_valid());
        assert!(PluginId::new("payments-stripe").is_valid());
        assert!(!PluginId::new("").is_valid(), "empty");
        assert!(!PluginId::new("Projects").is_valid(), "uppercase");
        assert!(
            !PluginId::new("1projects").is_valid(),
            "must start with a letter"
        );
        assert!(!PluginId::new("projects-").is_valid(), "trailing hyphen");
        assert!(!PluginId::new("vcs_github").is_valid(), "underscore");
    }

    #[test]
    fn names_are_derived_from_the_id() {
        assert_eq!(PluginId::new("projects").schema_name(), "p_projects");
        // Hyphens are legal in ids and illegal in unquoted Postgres identifiers.
        assert_eq!(
            PluginId::new("payments-stripe").schema_name(),
            "p_payments_stripe"
        );
        assert_eq!(PluginId::new("vcs-github").route_prefix(), "/v1/vcs-github");
    }

    #[test]
    fn privileged_capabilities_are_money_secrets_and_repo_writes() {
        assert!(Capability::MoneyPropose.is_privileged());
        assert!(Capability::SecretsRead.is_privileged());
        assert!(Capability::VcsWrite.is_privileged());
        assert!(!Capability::Page.is_privileged());
        assert!(!Capability::HttpOutbound.is_privileged());
    }

    static PROJECTS: PluginManifest = PluginManifest {
        id: PluginId::new("projects"),
        name: "Projects",
        version: "0.1.0",
        description: "The workspace registry.",
        capabilities: &[
            Capability::DbOwnSchema,
            Capability::VcsWrite,
            Capability::Page,
        ],
        permissions: &["projects:read", "projects:manage"],
        outbound_hosts: &[],
        env: &[],
        storage: &[],
    };

    #[test]
    fn a_manifest_reports_what_it_grants() {
        assert!(PROJECTS.grants(Capability::VcsWrite));
        assert!(!PROJECTS.grants(Capability::SecretsRead));
        assert_eq!(
            PROJECTS.privileged().collect::<Vec<_>>(),
            vec![Capability::VcsWrite]
        );
    }

    #[test]
    fn permission_tokens_must_carry_the_plugin_namespace() {
        assert!(PROJECTS.permissions_are_namespaced());

        // Known-bad control: a token in someone else's namespace must fail the check.
        let squatting = PluginManifest {
            permissions: &["billing:manage"],
            ..PROJECTS.clone()
        };
        assert!(!squatting.permissions_are_namespaced());

        let bare = PluginManifest {
            permissions: &["projects:"],
            ..PROJECTS.clone()
        };
        assert!(!bare.permissions_are_namespaced(), "a verb is required");
        assert!(super::in_namespace(
            "secrets",
            &["variables"],
            "variables.set",
            '.'
        ));
        assert!(super::in_namespace(
            "secrets",
            &["variables"],
            "secrets.list",
            '.'
        ));
        assert!(!super::in_namespace(
            "secrets",
            &["variables"],
            "variablesx.set",
            '.'
        ));
        assert!(!super::in_namespace(
            "secrets",
            &["variables"],
            "variables.",
            '.'
        ));
        assert!(!super::in_namespace("secrets", &[], "variables.set", '.'));
    }
}
