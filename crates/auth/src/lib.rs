//! `ever-one-auth` — accounts, sign-in links, external identities, sessions and API keys.
//!
//! The Ever Now identity pattern (shared per spec 001 D1): every credential is a 256-bit random
//! value from the OS RNG, stored **only as its SHA-256 hash**, single-purpose and TTL'd. A sign-in
//! link proves an email once; a session proves an account until it expires or is revoked; an API
//! key proves an account *in one workspace*. There are no passwords anywhere — nothing to leak,
//! nothing to reset.
//!
//! This crate is storage + logic; the HTTP routes live in the `identity` plugin.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod accounts;
pub mod api_keys;
pub mod cookies;
pub mod federation;
pub mod identities;
pub mod login;
pub mod oauth_state;
pub mod rate;
pub mod resolver;
pub mod service_accounts;
pub mod sessions;
pub mod tokens;

pub use accounts::{Account, find_or_create_by_email};
pub use resolver::SessionResolver;

/// The identity schema.
pub const MIGRATIONS: &[ever_one_plugin_api::Migration] = &[
    ever_one_plugin_api::Migration {
        version: 20_261_020_100_000,
        name: "identity",
        sql: include_str!("../migrations/20261020100000_identity.sql"),
    },
    // Before `unlink_implied_facebook`, though written after it: it needs the Facebook links that
    // migration removes (and copes without them where it already ran).
    ever_one_plugin_api::Migration {
        version: 20_261_021_225_000,
        name: "close_facebook_takeovers",
        sql: include_str!("../migrations/20261021225000_close_facebook_takeovers.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_021_230_000,
        name: "unlink_implied_facebook",
        sql: include_str!("../migrations/20261021230000_unlink_implied_facebook.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_029_000_000,
        name: "sso_sessions",
        sql: include_str!("../migrations/20261029000000_sso_sessions.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_030_000_000,
        name: "key_team_sso",
        sql: include_str!("../migrations/20261030000000_key_team_sso.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_114_130_000,
        name: "key_lifecycle",
        sql: include_str!("../migrations/20261114130000_key_lifecycle.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_114_150_000,
        name: "service_accounts",
        sql: include_str!("../migrations/20261114150000_service_accounts.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_114_170_000,
        name: "federation",
        sql: include_str!("../migrations/20261114170000_federation.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_123_200_000,
        name: "second_factor_flag",
        sql: include_str!("../migrations/20261123200000_second_factor_flag.sql"),
    },
];

/// The identity migration set (bookkept under `core`).
#[must_use]
pub const fn migration_set() -> ever_one_plugin_api::MigrationSet {
    ever_one_plugin_api::MigrationSet {
        schema: "core",
        migrations: MIGRATIONS,
    }
}

/// Lower-cases and trims an email, and checks it has the shape `local@domain.tld`.
#[must_use]
pub fn normalise_email(raw: &str) -> Option<String> {
    let email = raw.trim().to_lowercase();
    let (local, domain) = email.split_once('@')?;
    let valid = !local.is_empty()
        && local.len() <= 64
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && email.len() <= 254
        && !email.contains(char::is_whitespace)
        && email.matches('@').count() == 1;
    valid.then_some(email)
}

#[cfg(test)]
mod tests {
    use super::normalise_email;

    #[test]
    fn emails_are_normalised_and_validated() {
        assert_eq!(
            normalise_email("  Ana@Example.COM "),
            Some("ana@example.com".into())
        );
        assert_eq!(normalise_email("no-at-sign"), None);
        assert_eq!(normalise_email("a@b"), None, "domain needs a dot");
        assert_eq!(normalise_email("a@@b.c"), None);
        assert_eq!(normalise_email("a b@c.d"), None);
    }
}
