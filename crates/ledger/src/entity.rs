//! The platform entity and the payment rail — the two dimensions every money event records.
//!
//! Both are **stored values, never lookups of current configuration**. The entity that was merchant
//! of record when a charge happened, and the rail that moved the money, are historical facts: after
//! a change of entity or a second rail, the current config no longer describes the past, and tax
//! filings are made from the past.

use core::fmt;

use serde::{Deserialize, Serialize};

use ever_one_core::{OneError, Result};

/// The legal entity that is merchant of record for a money event.
///
/// A stable machine key — `ever-technologies-ltd`, `ever-inc` — that configuration maps to the
/// display name, registration details and gateway credentials. A key rather than an enum because
/// the set is open: the platform may be incorporated in more than one country.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PlatformEntity(String);

impl PlatformEntity {
    /// Parses an entity key: lowercase letters, digits and hyphens, non-empty, at most 64 bytes.
    ///
    /// # Errors
    /// [`OneError::Invalid`] if the key is empty, too long, or carries other characters — the
    /// key ends up in ledger rows and receipts, where an ambiguous or decorative value is a
    /// permanent liability.
    pub fn new(key: impl Into<String>) -> Result<Self> {
        let key = key.into();
        if key.is_empty() || key.len() > 64 {
            return Err(OneError::invalid(
                "a platform entity key must be 1–64 bytes",
            ));
        }
        if !key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(OneError::invalid(format!(
                "platform entity key `{key}` must be lowercase letters, digits and hyphens"
            )));
        }
        Ok(Self(key))
    }

    /// The key as stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PlatformEntity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The payment rail that moved the money for an entry (there may be more than one rail).
///
/// Recorded on the entry rather than in the account key, so the account tree stays rail-neutral
/// (`rail:funds` for every rail) and a balance query never has to know how many rails exist.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Rail(String);

impl Rail {
    /// Parses a rail key — `stripe`, or another rail's.
    ///
    /// # Errors
    /// [`OneError::Invalid`] under the same rules as [`PlatformEntity::new`].
    pub fn new(key: impl Into<String>) -> Result<Self> {
        let key = key.into();
        if key.is_empty() || key.len() > 64 {
            return Err(OneError::invalid("a rail key must be 1–64 bytes"));
        }
        if !key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(OneError::invalid(format!(
                "rail key `{key}` must be lowercase letters, digits and hyphens"
            )));
        }
        Ok(Self(key))
    }

    /// The key as stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Rail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{PlatformEntity, Rail};

    #[test]
    fn a_well_formed_entity_key_parses() {
        let entity = PlatformEntity::new("ever-technologies-ltd").unwrap();
        assert_eq!(entity.as_str(), "ever-technologies-ltd");
    }

    #[test]
    fn decorative_or_empty_keys_are_refused() {
        assert!(PlatformEntity::new("").is_err());
        assert!(PlatformEntity::new("Ever Technologies LTD").is_err());
        assert!(PlatformEntity::new("entity:with:colons").is_err());
        assert!(PlatformEntity::new("a".repeat(65)).is_err());
        assert!(Rail::new("Stripe, Inc.").is_err());
        assert!(Rail::new("").is_err());
    }

    #[test]
    fn a_rail_key_parses() {
        assert_eq!(Rail::new("stripe").unwrap().as_str(), "stripe");
    }
}
