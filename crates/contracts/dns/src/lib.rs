//! `ever-one-dns-api` — DNS lookups for domain verification (rule R82), and writing the records One
//! manages in zones a workspace connected (spec 027 / H06 decision 14, [`zone`]).
//!
//! By default the platform **never writes anyone's DNS**; it only looks. Writing is opt-in per
//! zone, and touches only records One tagged as its own ([`zone::DnsWriter`]). A lookup that could not be made
//! ([`DnsError::Unavailable`]) is a different answer from "the record is not there" (an empty
//! list), so verification can say `verification-unavailable` instead of failing a domain.
//!
//! `dns-doh` (DNS over HTTPS, the default) and `dns-fake` (tests, offline development) install the
//! one resolver in [`Resolvers`]; the last installed wins, so a configured fake replaces the real
//! resolver. Only their copies install it: the server binds every other plugin's copy, since a
//! resolver that answers yes would verify any domain.

use std::sync::Arc;

use async_trait::async_trait;

pub mod companion;
pub mod zone;

pub use zone::{DnsWriter, DnsWriters, Record, Token, ZoneAccess, ZoneRecord};

/// Record types verification needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordType {
    /// TXT.
    Txt,
    /// CNAME.
    Cname,
    /// A.
    A,
    /// AAAA.
    Aaaa,
}

impl RecordType {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Txt => "TXT",
            Self::Cname => "CNAME",
            Self::A => "A",
            Self::Aaaa => "AAAA",
        }
    }

    /// The type a wire name (any case) names, if One knows it.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_uppercase().as_str() {
            "TXT" => Some(Self::Txt),
            "CNAME" => Some(Self::Cname),
            "A" => Some(Self::A),
            "AAAA" => Some(Self::Aaaa),
            _ => None,
        }
    }
}

/// Why a lookup has no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DnsError {
    /// The resolver could not be asked or did not answer (SERVFAIL, timeout, network).
    #[error("verification-unavailable: {0}")]
    Unavailable(String),
    /// The name is not one a lookup may be made for.
    #[error("invalid name: {0}")]
    Invalid(String),
    /// A DNS provider refused the token, or the token does not reach the zone (writing only).
    #[error("dns-denied: {0}")]
    Denied(String),
}

/// A DNS resolver.
#[async_trait]
pub trait Resolver: Send + Sync {
    /// Stable id (`doh`, `fake`).
    fn id(&self) -> &str;

    /// The records of `kind` at `name` (TXT strings joined, CNAME targets without the trailing
    /// dot, lowercased); empty when the name or the records do not exist (NXDOMAIN, NODATA).
    ///
    /// # Errors
    /// [`DnsError::Unavailable`] when the question could not be answered.
    async fn lookup(&self, name: &str, kind: RecordType) -> Result<Vec<String>, DnsError>;
}

/// The resolver slot (one resolver: `dns-doh`'s, or `dns-fake`'s when it is switched on).
#[derive(Clone, Default)]
pub struct Resolvers {
    inner: ever_one_core::BoundSlot<dyn Resolver>,
}

ever_one_core::single_provider_slot!(Resolvers, inner, dyn Resolver);

impl std::fmt::Debug for Resolvers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolvers").finish_non_exhaustive()
    }
}

impl Resolvers {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the resolver, replacing any other.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the resolver is unchanged.
    pub fn install(&self, resolver: Arc<dyn Resolver>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(resolver)
    }

    /// The resolver to use: the last installed.
    #[must_use]
    pub fn current(&self) -> Option<Arc<dyn Resolver>> {
        self.inner.get()
    }
}

/// A name a team may claim (R82, spec 011 D4): lowercased, no trailing dot, a real host name of two
/// or more labels — no IP address, no wildcard, not a public suffix itself, not a name under the
/// platform's own `reserved` zones. The reason is short enough to show.
///
/// # Errors
/// Why the name cannot be claimed.
pub fn check_claimable_name(raw: &str, reserved: &[String]) -> Result<String, &'static str> {
    let name = normalize(raw);
    if name.contains('*') {
        return Err("wildcards are not supported");
    }
    if name.parse::<std::net::IpAddr>().is_ok()
        || name
            .split('.')
            .all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("an IP address is not a domain");
    }
    if !valid_hostname(&name) || name.starts_with('_') {
        return Err("that is not a valid host name");
    }
    if psl::domain_str(&name).is_none() {
        return Err("a public suffix cannot be claimed");
    }
    if reserved
        .iter()
        .any(|zone| name == *zone || name.ends_with(&format!(".{zone}")))
    {
        return Err("that name belongs to the platform");
    }
    Ok(name)
}

/// Normalises a looked-up name: lowercase, no trailing dot.
#[must_use]
pub fn normalize(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Whether `name` is a syntactically valid host name (labels of `[a-z0-9-_]`, 1–63 bytes, at
/// least two labels, 253 bytes at most, no leading or trailing hyphen in a label).
#[must_use]
pub fn valid_hostname(name: &str) -> bool {
    let name = name.trim_end_matches('.');
    if name.is_empty() || name.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = name.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a failed unwrap is the test failing")]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::SingleProvider as _;

    use super::{DnsError, RecordType, Resolver, Resolvers};

    /// A resolver named by its one answer, which it gives to every question.
    struct Says(&'static str);

    #[async_trait]
    impl Resolver for Says {
        fn id(&self) -> &str {
            self.0
        }

        async fn lookup(&self, _name: &str, _kind: RecordType) -> Result<Vec<String>, DnsError> {
            Ok(vec![self.0.to_owned()])
        }
    }

    fn answers(slot: &Resolvers) -> Option<String> {
        slot.current().map(|r| r.id().to_owned())
    }

    /// Only the root's copy and a provider's install the resolver. Another plugin's copy is refused
    /// (`not-the-provider`, naming it), and every copy keeps the provider's, the root's included: a
    /// resolver that answers yes would verify any domain. Control: the provider's copy installs,
    /// every copy then reaches it, and the last installed wins (a configured fake replaces the real
    /// resolver).
    #[test]
    fn only_a_providers_copy_installs_the_resolver() {
        let root = Resolvers::new();
        let doh = root.bound_as_provider("dns-doh").unwrap();
        let fake = root.bound_as_provider("dns-fake").unwrap();
        let domains = root.bound_to("domains").unwrap();
        doh.install(Arc::new(Says("doh"))).unwrap();
        for copy in [&root, &doh, &fake, &domains] {
            assert_eq!(answers(copy).as_deref(), Some("doh"));
        }
        let refused = domains
            .install(Arc::new(Says("yes")))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains("`domains`"),
            "{refused}"
        );
        for copy in [&root, &doh, &fake, &domains] {
            assert_eq!(
                answers(copy).as_deref(),
                Some("doh"),
                "the provider's is kept"
            );
        }
        fake.install(Arc::new(Says("fake"))).unwrap();
        for copy in [&root, &doh, &fake, &domains] {
            assert_eq!(
                answers(copy).as_deref(),
                Some("fake"),
                "the last installed wins"
            );
        }
    }

    #[test]
    fn claimable_names_follow_the_domains_rules() {
        let reserved = vec!["ever.sh".to_owned()];
        let check = |n: &str| super::check_claimable_name(n, &reserved);
        assert_eq!(
            check("Careers.Acme.COM.").as_deref(),
            Ok("careers.acme.com")
        );
        for bad in [
            "*.acme.com",
            "1.2.3.4",
            "co.uk",
            "github.io",
            "acme",
            "site.ever.sh",
            "_x.acme.com",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
        assert!(check("acme.co.uk").is_ok());
    }

    use super::{normalize, valid_hostname};

    #[test]
    fn hostnames() {
        assert!(valid_hostname("careers.acme.com"));
        assert!(valid_hostname("_ever-challenge.acme.com"));
        assert!(!valid_hostname("acme"));
        assert!(!valid_hostname("-x.acme.com"));
        assert!(!valid_hostname("a..b"));
        assert!(!valid_hostname("Acme.com"));
        assert!(!valid_hostname("*.acme.com"));
        assert_eq!(normalize("Acme.COM."), "acme.com");
    }
}
