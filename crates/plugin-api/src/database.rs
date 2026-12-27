//! What a plugin's SQL may reach outside its own schema (spec 010, security walkthrough §6
//! item 21).
//!
//! Pure data, like [`crate::migration`]: the contract names the groups, and `ever-one-db` maps
//! each one to grants. With `ONE_DB_ROLES=isolated` a plugin's queries run as its own database
//! role, which holds its schema, the grants every plugin needs (resolving the active workspace,
//! appending to the outbox and the audit log, enqueueing jobs) and the groups it declares here,
//! and nothing else. In `off` (the default) the declaration changes nothing at run time; it is
//! still listed by `ever-one plugins`, like `outbound_hosts`.

/// A named group of grants on the core tables, beyond the base every plugin gets.
///
/// Each group is the smallest set that serves one family of core helpers. The columns a leak
/// would hurt most stay out of every group: session and key hashes are readable only where a
/// helper compares them, and job payloads (sign-in links) and outbox data are never readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CoreAccess {
    /// Read people's names, avatars and email addresses (`one_accounts`, `one_emails`): member
    /// lists, mentions, notification recipients, search.
    Directory,
    /// Sign-in: accounts, emails, identities, sessions, sign-in links, OAuth state, rate limits,
    /// and creating the personal workspace. The `auth` plugin only.
    Identity,
    /// A person managing their own account: profile, sessions, linked identities, deleting the
    /// account and its personal workspace.
    AccountSelf,
    /// Workspaces, memberships, custom roles and invitations: the `teams` plugin.
    Teams,
    /// Issue, list and revoke API keys, and read their hashes to check one.
    ApiKeys,
    /// The OAuth round-trip state of a provider connection (`one_oauth_states`).
    OAuthStates,
    /// Read the audit log.
    AuditRead,
    /// Post to and read the money ledger. Append-only: insert and read, never change.
    Ledger,
    /// Count requests in the shared fixed-window limiter (`one_rate_limits`): device codes,
    /// the ever-auth adapter, anything that rate-limits through `ever_one_auth::rate`.
    RateLimits,
    /// Read who a credential stands for, never write it: an API key's name, scopes and expiry
    /// (`one_api_keys`), a linked identity's username, and a workspace with the caller's
    /// membership. The `ever-auth` adapter (spec 009).
    CredentialRead,
    /// Durable programs (spec 023): start and signal programs in the plugin's own transaction,
    /// and commit the steps of the programs it defines (`one_program*`). Every plugin that
    /// defines programs declares it.
    Programs,
}

impl CoreAccess {
    /// Every group, in declaration order.
    pub const ALL: &'static [Self] = &[
        Self::Directory,
        Self::Identity,
        Self::AccountSelf,
        Self::Teams,
        Self::ApiKeys,
        Self::OAuthStates,
        Self::AuditRead,
        Self::Ledger,
        Self::RateLimits,
        Self::CredentialRead,
        Self::Programs,
    ];

    /// The group's name in role names and listings: lower-case ASCII, no separators.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::Identity => "identity",
            Self::AccountSelf => "accountself",
            Self::Teams => "teams",
            Self::ApiKeys => "apikeys",
            Self::OAuthStates => "oauthstates",
            Self::AuditRead => "auditread",
            Self::Ledger => "ledger",
            Self::RateLimits => "ratelimits",
            Self::CredentialRead => "credentialread",
            Self::Programs => "programs",
        }
    }
}

impl std::fmt::Display for CoreAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::CoreAccess;

    #[test]
    fn every_group_has_a_distinct_plain_name() {
        let mut names: Vec<&str> = CoreAccess::ALL.iter().map(|a| a.name()).collect();
        assert!(
            names
                .iter()
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_lowercase())),
            "names go into role names: {names:?}"
        );
        names.sort_unstable();
        names.dedup();
        assert_eq!(
            names.len(),
            CoreAccess::ALL.len(),
            "two groups share a name"
        );
    }
}
