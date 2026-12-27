//! Who may do what in a registry, for how long: [`RepoScope`] (one repository, its actions) and
//! [`RegistryGrant`] (a short-lived credential for some scopes, decision 27). A grant's secret
//! never appears in a `Debug` or a log line.

use std::fmt;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// What a scope allows in a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScopeAction {
    /// Read manifests and blobs.
    Pull,
    /// Write manifests, blobs and tags.
    Push,
    /// Delete manifests (retention).
    Delete,
}

impl ScopeAction {
    /// `pull`, `push`, `delete` (the token protocol's words).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pull => "pull",
            Self::Push => "push",
            Self::Delete => "delete",
        }
    }
}

/// One repository and what may be done in it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoScope {
    /// The repository path within the registry (`acme/shop/web`).
    pub repository: String,
    /// The actions allowed, sorted and without repeats.
    pub actions: Vec<ScopeAction>,
}

impl RepoScope {
    /// A scope with `actions` (sorted, deduplicated).
    #[must_use]
    pub fn new(repository: impl Into<String>, actions: &[ScopeAction]) -> Self {
        let mut actions = actions.to_vec();
        actions.sort_unstable();
        actions.dedup();
        Self {
            repository: repository.into(),
            actions,
        }
    }

    /// Pull only.
    #[must_use]
    pub fn pull(repository: impl Into<String>) -> Self {
        Self::new(repository, &[ScopeAction::Pull])
    }

    /// Pull and push (a push needs to read what it builds on).
    #[must_use]
    pub fn push(repository: impl Into<String>) -> Self {
        Self::new(repository, &[ScopeAction::Pull, ScopeAction::Push])
    }

    /// Whether the scope allows `action`.
    #[must_use]
    pub fn allows(&self, action: ScopeAction) -> bool {
        self.actions.contains(&action)
    }

    /// The token protocol's form: `repository:acme/shop/web:pull,push`.
    #[must_use]
    pub fn token_scope(&self) -> String {
        let actions: Vec<&str> = self.actions.iter().map(|a| a.as_str()).collect();
        format!("repository:{}:{}", self.repository, actions.join(","))
    }
}

/// The secret half of a grant.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "lowercase")]
pub enum GrantSecret {
    /// A password (a registry account's, or a provider's short-lived token used as one).
    Password(String),
    /// A bearer token for the registry's API.
    Token(String),
}

impl GrantSecret {
    /// The secret's characters, for the one place that sends them (a login, a header).
    #[must_use]
    pub fn expose(&self) -> &str {
        match self {
            Self::Password(s) | Self::Token(s) => s,
        }
    }
}

impl fmt::Debug for GrantSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Password(_) => f.write_str("Password(<redacted>)"),
            Self::Token(_) => f.write_str("Token(<redacted>)"),
        }
    }
}

/// A short-lived credential for some repositories of one registry (decisions 27, 28): what a
/// builder pushes with and a node pulls with. Delivered just in time, never written to an
/// engine's configuration file.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryGrant {
    /// The registry host it is for.
    pub registry: String,
    /// The user name to present.
    pub username: String,
    /// The password or token.
    pub secret: GrantSecret,
    /// What it allows.
    pub scopes: Vec<RepoScope>,
    /// When it stops working.
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
}

impl RegistryGrant {
    /// A grant with no credential, for a registry One has none for (a public image's): no
    /// user name and no password, so nothing is sent but what the registry hands anyone.
    #[must_use]
    pub fn anonymous(
        registry: impl Into<String>,
        scopes: Vec<RepoScope>,
        expires_at: OffsetDateTime,
    ) -> Self {
        Self {
            registry: registry.into(),
            username: String::new(),
            secret: GrantSecret::Password(String::new()),
            scopes,
            expires_at,
        }
    }

    /// Whether it is [`RegistryGrant::anonymous`]: no credential to send.
    #[must_use]
    pub fn is_anonymous(&self) -> bool {
        self.username.is_empty() && self.secret.expose().is_empty()
    }

    /// Whether the grant allows `action` in `repository`.
    #[must_use]
    pub fn allows(&self, repository: &str, action: ScopeAction) -> bool {
        self.scopes
            .iter()
            .any(|s| s.repository == repository && s.allows(action))
    }

    /// Whether the grant has expired at `now`.
    #[must_use]
    pub fn expired(&self, now: OffsetDateTime) -> bool {
        now >= self.expires_at
    }
}

impl fmt::Debug for RegistryGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryGrant")
            .field("registry", &self.registry)
            .field("username", &self.username)
            .field("secret", &self.secret)
            .field("scopes", &self.scopes)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use time::{Duration, OffsetDateTime};

    use super::{GrantSecret, RegistryGrant, RepoScope, ScopeAction};

    #[test]
    fn a_grant_never_prints_its_secret() {
        let grant = RegistryGrant {
            registry: "registry.example.com".into(),
            username: "bld_1".into(),
            secret: GrantSecret::Token("s3cret-value".into()),
            scopes: vec![RepoScope::push("acme/shop/web")],
            expires_at: OffsetDateTime::UNIX_EPOCH + Duration::minutes(5),
        };
        let printed = format!("{grant:?}");
        assert!(!printed.contains("s3cret-value"), "{printed}");
        assert!(printed.contains("<redacted>"));
        // It still travels whole on the wire (to the builder that uses it).
        let json = serde_json::to_string(&grant).unwrap();
        assert!(json.contains("s3cret-value"));
        assert_eq!(serde_json::from_str::<RegistryGrant>(&json).unwrap(), grant);
    }

    #[test]
    fn a_scope_allows_what_it_names_in_its_repository_only() {
        let scope = RepoScope::new(
            "acme/shop/web",
            &[ScopeAction::Push, ScopeAction::Pull, ScopeAction::Pull],
        );
        assert_eq!(scope.token_scope(), "repository:acme/shop/web:pull,push");
        let grant = RegistryGrant {
            registry: "r".into(),
            username: "u".into(),
            secret: GrantSecret::Password("p".into()),
            scopes: vec![scope, RepoScope::pull("acme/shop/base")],
            expires_at: OffsetDateTime::UNIX_EPOCH + Duration::minutes(5),
        };
        assert!(grant.allows("acme/shop/web", ScopeAction::Push));
        assert!(grant.allows("acme/shop/base", ScopeAction::Pull));
        assert!(!grant.allows("acme/shop/base", ScopeAction::Push));
        assert!(!grant.allows("acme/shop/worker", ScopeAction::Pull));
        assert!(!grant.expired(OffsetDateTime::UNIX_EPOCH));
        assert!(grant.expired(OffsetDateTime::UNIX_EPOCH + Duration::minutes(5)));
        assert!(!grant.is_anonymous());
        let anonymous = RegistryGrant::anonymous(
            "docker.io",
            vec![RepoScope::pull("library/nginx")],
            OffsetDateTime::UNIX_EPOCH,
        );
        assert!(anonymous.is_anonymous());
        assert!(anonymous.allows("library/nginx", ScopeAction::Pull));
    }
}
