//! Writing DNS records (spec 027 / H06 decisions 14, 14a): opt-in, per zone, and only the records
//! One manages.
//!
//! A workspace (or the installation, for its own zones) connects a DNS provider with a token whose
//! scope is one zone's DNS edit. One then writes and removes only the records it manages: every
//! record it writes carries an ownership tag, `ever-managed=<record id>`, which the provider keeps
//! the way it can (a record comment, or an ownership `TXT` beside it) and reads back in
//! [`DnsWriter::records`] and [`DnsWriter::list_managed`]. A record without the tag (or with
//! another installation's id) is **foreign**: One never changes or removes it unless a person
//! confirmed the replacement (decision 14a, recorded by `domains`).
//!
//! The token is handed to the provider for each call in a [`ZoneAccess`] and never leaves One: it
//! has no `Serialize`, and its `Debug` shows nothing.

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;

use crate::{DnsError, RecordType};

/// The ownership tag's prefix: `ever-managed=<record id>`.
pub const MANAGED_PREFIX: &str = "ever-managed=";

/// The ownership tag of the managed record `id`.
#[must_use]
pub fn managed_tag(id: &str) -> String {
    format!("{MANAGED_PREFIX}{id}")
}

/// The managed record id a tag (a comment or an ownership TXT value) names, if it is one.
#[must_use]
pub fn managed_id(tag: &str) -> Option<&str> {
    tag.trim()
        .trim_matches('"')
        .strip_prefix(MANAGED_PREFIX)
        .filter(|id| !id.is_empty() && !id.contains(char::is_whitespace))
}

/// A DNS provider token. Never serialized, never shown.
#[derive(Clone)]
pub struct Token(String);

impl Token {
    /// Wraps a token.
    #[must_use]
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    /// The token, for the provider's request only.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(…)")
    }
}

/// One connected zone: its apex and the token that may edit it.
#[derive(Debug, Clone)]
pub struct ZoneAccess {
    /// The zone's apex (`acme.com`), lowercased, no trailing dot.
    pub zone: String,
    /// The token.
    pub token: Token,
}

impl ZoneAccess {
    /// Whether `name` is the zone's apex or under it.
    #[must_use]
    pub fn holds(&self, name: &str) -> bool {
        let name = crate::normalize(name);
        name == self.zone || name.ends_with(&format!(".{}", self.zone))
    }
}

/// A record One wants in a zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The full name (`shop.acme.com`), lowercased, no trailing dot.
    pub name: String,
    /// The type.
    pub kind: RecordType,
    /// The value (`TXT` text unquoted; `CNAME` targets without the trailing dot).
    pub value: String,
    /// Seconds.
    pub ttl: u32,
}

/// A record a zone holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneRecord {
    /// The provider's reference for it (what [`DnsWriter::delete_record`] takes).
    pub reference: String,
    /// The full name.
    pub name: String,
    /// The type, when it is one One knows.
    pub kind: Option<RecordType>,
    /// The type as the provider names it (`MX` for one One does not know).
    pub kind_name: String,
    /// The value.
    pub value: String,
    /// The managed record id its ownership tag names; `None` for a foreign record.
    pub managed: Option<String>,
}

impl ZoneRecord {
    /// Whether this record stands in the way of `wanted` at the same name: an `A` or `AAAA` of
    /// the same type (another address would take part of the traffic), or a `CNAME` on either
    /// side (a `CNAME` shares its name with nothing). `TXT` records sit side by side.
    #[must_use]
    pub fn blocks(&self, wanted: RecordType) -> bool {
        wanted == RecordType::Cname
            || self.kind == Some(RecordType::Cname)
            || (self.kind == Some(wanted) && wanted != RecordType::Txt)
    }
}

/// A provider that writes records into zones it is given access to.
#[async_trait]
pub trait DnsWriter: Send + Sync {
    /// Stable id (`fake`, …): what a connection names.
    fn id(&self) -> &str;

    /// Checks that `access` reaches its zone and may edit it (on connect).
    ///
    /// # Errors
    /// [`DnsError::Denied`] for a token that is refused or does not reach the zone;
    /// [`DnsError::Unavailable`] when the provider did not answer.
    async fn check(&self, access: &ZoneAccess) -> Result<(), DnsError>;

    /// Every record at `name` (all types), with the ownership of each.
    ///
    /// # Errors
    /// As [`DnsWriter::check`].
    async fn records(&self, access: &ZoneAccess, name: &str) -> Result<Vec<ZoneRecord>, DnsError>;

    /// Writes `record`, tagged as the managed record `managed` (a record of the same name, type
    /// and value with the same tag is updated, not doubled); returns the provider's reference.
    ///
    /// # Errors
    /// As [`DnsWriter::check`]; [`DnsError::Invalid`] for a name outside the zone.
    async fn upsert_record(
        &self,
        access: &ZoneAccess,
        record: &Record,
        managed: &str,
    ) -> Result<String, DnsError>;

    /// Removes the record `reference` (and its ownership TXT, where the provider keeps one); a
    /// record already gone is not an error.
    ///
    /// # Errors
    /// As [`DnsWriter::check`].
    async fn delete_record(&self, access: &ZoneAccess, reference: &str) -> Result<(), DnsError>;

    /// Every record in the zone that carries an ownership tag.
    ///
    /// # Errors
    /// As [`DnsWriter::check`].
    async fn list_managed(&self, access: &ZoneAccess) -> Result<Vec<ZoneRecord>, DnsError>;
}

/// The registry of DNS writers, by id.
#[derive(Clone, Default)]
pub struct DnsWriters {
    inner: Arc<RwLock<Vec<Arc<dyn DnsWriter>>>>,
}

impl std::fmt::Debug for DnsWriters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DnsWriters").finish_non_exhaustive()
    }
}

impl DnsWriters {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a writer (replacing one with the same id).
    pub fn register(&self, writer: Arc<dyn DnsWriter>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|w| w.id() != writer.id());
        list.push(writer);
    }

    /// The writer `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn DnsWriter>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|w| w.id() == id)
            .cloned()
    }

    /// The ids of the writers, in registration order.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|w| w.id().to_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{RecordType, Token, ZoneAccess, ZoneRecord, managed_id, managed_tag};

    #[test]
    fn a_tag_names_its_record_and_nothing_else_does() {
        assert_eq!(managed_id(&managed_tag("dnr_01")), Some("dnr_01"));
        assert_eq!(managed_id("\"ever-managed=dnr_02\""), Some("dnr_02"));
        assert_eq!(managed_id("ever-managed="), None);
        assert_eq!(managed_id("v=spf1 -all"), None);
        assert_eq!(managed_id("ever-managed=a b"), None);
    }

    #[test]
    fn a_token_is_never_shown_and_a_zone_holds_its_names_only() {
        let access = ZoneAccess {
            zone: "acme.com".into(),
            token: Token::new("very-secret"),
        };
        assert!(!format!("{access:?}").contains("very-secret"));
        assert!(access.holds("acme.com"));
        assert!(access.holds("Shop.Acme.com."));
        assert!(!access.holds("notacme.com"));
        assert!(!access.holds("acme.com.evil.test"));
    }

    #[test]
    fn a_cname_shares_its_name_with_nothing() {
        let record = |kind| ZoneRecord {
            reference: "r".into(),
            name: "shop.acme.com".into(),
            kind: Some(kind),
            kind_name: "X".into(),
            value: "v".into(),
            managed: None,
        };
        assert!(record(RecordType::A).blocks(RecordType::A));
        assert!(!record(RecordType::A).blocks(RecordType::Aaaa));
        assert!(!record(RecordType::Txt).blocks(RecordType::A));
        assert!(!record(RecordType::Txt).blocks(RecordType::Txt));
        assert!(record(RecordType::Txt).blocks(RecordType::Cname));
        assert!(record(RecordType::Cname).blocks(RecordType::Aaaa));
    }
}
