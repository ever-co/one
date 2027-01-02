//! Ownership by companion record (spec 027 / H06 decision 14): the DNS providers'
//! common shape. A provider lists a zone, adds one record and removes one ([`ZoneApi`]);
//! [`Companions`] makes that a [`DnsWriter`] by tagging each record One writes with a companion
//! `TXT` beside it: `_ever-<16 hex>.<name>` holding `ever-managed=<id>`, where the hex is a
//! hash of the record's type and value (so several records at one name each have their own).
//!
//! - **Companion first**, then the record: a crash between the two leaves a companion without a
//!   record, which [`DnsWriter::list_managed`] reports by itself (the sync's stray sweep removes
//!   it, or the next write of that record finds it and adds the record).
//! - **Never someone else's record.** A record without a companion is foreign; an identical
//!   foreign record is never adopted (the write is refused as `Invalid`: the sync then sees it
//!   answers what is wanted). Removing a managed record removes its companion tag, and the record
//!   itself only when no other tag names it.
//! - A managed record's reference names both the record and its companion
//!   (`&<len>:<record><companion>`); a foreign one is the provider's own.

use async_trait::async_trait;

use crate::zone::{DnsWriter, Record, ZoneAccess, ZoneRecord, managed_id, managed_tag};
use crate::{DnsError, RecordType, normalize};

/// The first label's prefix of a companion record.
pub const COMPANION_PREFIX: &str = "_ever-";

/// A record as a provider lists it, before its ownership is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// The provider's reference for it (what [`ZoneApi::remove`] takes).
    pub reference: String,
    /// The full name, lowercased, no trailing dot.
    pub name: String,
    /// The type as the provider names it.
    pub kind_name: String,
    /// The value (`TXT` unquoted, a `CNAME` target without the trailing dot).
    pub value: String,
}

/// What a DNS provider does for One: read a zone, add a record, remove one.
#[async_trait]
pub trait ZoneApi: Send + Sync {
    /// Stable id (`cloudflare`, …).
    fn id(&self) -> &str;

    /// Checks that `access` reaches its zone and may edit it.
    ///
    /// # Errors
    /// [`DnsError::Denied`] for a refused token or a zone it does not reach;
    /// [`DnsError::Unavailable`] when the provider did not answer.
    async fn check(&self, access: &ZoneAccess) -> Result<(), DnsError>;

    /// Every record of the zone.
    ///
    /// # Errors
    /// As [`ZoneApi::check`].
    async fn list(&self, access: &ZoneAccess) -> Result<Vec<Listed>, DnsError>;

    /// Adds one record (beside any other of its name and type); returns its reference.
    ///
    /// # Errors
    /// As [`ZoneApi::check`]; [`DnsError::Invalid`] for one the provider refuses.
    async fn add(&self, access: &ZoneAccess, record: &Record) -> Result<String, DnsError>;

    /// Removes the record `reference`; one already gone is not an error.
    ///
    /// # Errors
    /// As [`ZoneApi::check`].
    async fn remove(&self, access: &ZoneAccess, reference: &str) -> Result<(), DnsError>;
}

/// FNV-1a, 64 bits: stable across builds and platforms (a companion's name must never change).
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// A value as One compares it: an address in its canonical form (a provider may write an IPv6
/// address out in full), anything else as it is.
#[must_use]
pub fn canonical(kind: RecordType, value: &str) -> String {
    match kind {
        RecordType::A | RecordType::Aaaa => value
            .trim()
            .parse::<std::net::IpAddr>()
            .map_or_else(|_| value.trim().to_owned(), |ip| ip.to_string()),
        RecordType::Txt | RecordType::Cname => value.to_owned(),
    }
}

/// The companion name of the record `name` `kind` `value`. A wildcard's (`*.<apex>`) sits at its
/// apex, since a `*` inside a name is no wildcard and some providers refuse it; its hash is told
/// apart from the apex's own records'.
#[must_use]
pub fn companion_name(name: &str, kind: RecordType, value: &str) -> String {
    let value = canonical(kind, value);
    let name = normalize(name);
    let (seed, at) = match name.strip_prefix("*.") {
        Some(apex) => (format!("* {} {value}", kind.as_str()), apex),
        None => (format!("{} {value}", kind.as_str()), name.as_str()),
    };
    format!("{COMPANION_PREFIX}{:016x}.{at}", fnv1a(seed.as_bytes()))
}

/// Whether `name` is a companion's: `_ever-` and 16 hex, then the record's name.
fn is_companion(name: &str) -> bool {
    name.split_once('.').is_some_and(|(first, _)| {
        first.strip_prefix(COMPANION_PREFIX).is_some_and(|h| {
            h.len() == 16
                && h.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    })
}

/// The reference of a managed record: both the record's and its companion's.
fn joined(record: &str, companion: &str) -> String {
    format!("&{}:{record}{companion}", record.len())
}

/// The two halves of a managed record's reference; `None` for a provider's own.
fn split(reference: &str) -> Option<(&str, &str)> {
    let rest = reference.strip_prefix('&')?;
    let (len, both) = rest.split_once(':')?;
    let len: usize = len.parse().ok()?;
    both.is_char_boundary(len)
        .then(|| both.split_at(len))
        .filter(|(r, c)| !r.is_empty() && !c.is_empty())
}

/// The zone as One sees it: every record that is not a companion, with the managed ids its
/// companions name (one entry per tag; none for a foreign record), and each companion whose
/// record is gone, by itself.
#[must_use]
pub fn tagged(listed: &[Listed]) -> Vec<ZoneRecord> {
    let companions: Vec<(&Listed, &str)> = listed
        .iter()
        .filter(|l| l.kind_name.eq_ignore_ascii_case("TXT") && is_companion(&l.name))
        .filter_map(|l| Some((l, managed_id(&l.value)?)))
        .collect();
    let mut out = Vec::new();
    let mut matched = vec![false; companions.len()];
    for l in listed {
        if is_companion(&l.name) {
            continue;
        }
        let kind = RecordType::parse(&l.kind_name);
        let value = kind.map_or_else(|| l.value.clone(), |k| canonical(k, &l.value));
        let mut tags = 0;
        if let Some(kind) = kind {
            let at = companion_name(&l.name, kind, &l.value);
            for (i, (c, id)) in companions.iter().enumerate() {
                if c.name == at {
                    matched[i] = true;
                    tags += 1;
                    out.push(ZoneRecord {
                        reference: joined(&l.reference, &c.reference),
                        name: l.name.clone(),
                        kind: Some(kind),
                        kind_name: l.kind_name.to_ascii_uppercase(),
                        value: value.clone(),
                        managed: Some((*id).to_owned()),
                    });
                }
            }
        }
        if tags == 0 {
            out.push(ZoneRecord {
                reference: l.reference.clone(),
                name: l.name.clone(),
                kind,
                kind_name: l.kind_name.to_ascii_uppercase(),
                value,
                managed: None,
            });
        }
    }
    for (i, (c, id)) in companions.iter().enumerate() {
        if !matched[i] {
            out.push(ZoneRecord {
                reference: c.reference.clone(),
                name: c.name.clone(),
                kind: Some(RecordType::Txt),
                kind_name: "TXT".into(),
                value: c.value.clone(),
                managed: Some((*id).to_owned()),
            });
        }
    }
    out
}

/// A [`ZoneApi`] as a [`DnsWriter`], its records tagged by companions.
pub struct Companions<A>(
    /// The provider.
    pub A,
);

#[async_trait]
impl<A: ZoneApi> DnsWriter for Companions<A> {
    fn id(&self) -> &str {
        self.0.id()
    }

    async fn check(&self, access: &ZoneAccess) -> Result<(), DnsError> {
        self.0.check(access).await
    }

    async fn records(&self, access: &ZoneAccess, name: &str) -> Result<Vec<ZoneRecord>, DnsError> {
        let name = normalize(name);
        let listed = self.0.list(access).await?;
        Ok(tagged(&listed)
            .into_iter()
            .filter(|r| r.name == name)
            .collect())
    }

    async fn upsert_record(
        &self,
        access: &ZoneAccess,
        record: &Record,
        managed: &str,
    ) -> Result<String, DnsError> {
        let name = normalize(&record.name);
        if !access.holds(&name) {
            return Err(DnsError::Invalid(format!(
                "{name} is not in {}",
                access.zone
            )));
        }
        let value = canonical(record.kind, &record.value);
        let listed = self.0.list(access).await?;
        let same =
            |r: &ZoneRecord| r.name == name && r.kind == Some(record.kind) && r.value == value;
        let zone = tagged(&listed);
        if let Some(done) = zone
            .iter()
            .find(|r| same(r) && r.managed.as_deref() == Some(managed))
        {
            return Ok(done.reference.clone());
        }
        if zone.iter().any(|r| same(r) && r.managed.is_none()) {
            return Err(DnsError::Invalid(format!(
                "an identical {} record someone else made is at {name}",
                record.kind.as_str()
            )));
        }
        let at = companion_name(&name, record.kind, &record.value);
        let tag = managed_tag(managed);
        let companion = match listed
            .iter()
            .find(|l| l.name == at && l.kind_name.eq_ignore_ascii_case("TXT") && l.value == tag)
        {
            Some(c) => c.reference.clone(),
            None => {
                self.0
                    .add(
                        access,
                        &Record {
                            name: at,
                            kind: RecordType::Txt,
                            value: tag,
                            ttl: record.ttl,
                        },
                    )
                    .await?
            }
        };
        // The record may stand already, tagged for another id (two rows of one value).
        let existing = listed.iter().find(|l| {
            l.name == name
                && RecordType::parse(&l.kind_name) == Some(record.kind)
                && canonical(record.kind, &l.value) == value
        });
        let reference = match existing {
            Some(l) => l.reference.clone(),
            None => {
                self.0
                    .add(
                        access,
                        &Record {
                            name,
                            ..record.clone()
                        },
                    )
                    .await?
            }
        };
        Ok(joined(&reference, &companion))
    }

    async fn delete_record(&self, access: &ZoneAccess, reference: &str) -> Result<(), DnsError> {
        let Some((record, companion)) = split(reference) else {
            return self.0.remove(access, reference).await;
        };
        self.0.remove(access, companion).await?;
        // Another tag may still name the record (another row of the same value).
        let listed = self.0.list(access).await?;
        let still = tagged(&listed).into_iter().any(|r| {
            r.managed.is_some() && split(&r.reference).is_some_and(|(other, _)| other == record)
        });
        if !still {
            self.0.remove(access, record).await?;
        }
        Ok(())
    }

    async fn list_managed(&self, access: &ZoneAccess) -> Result<Vec<ZoneRecord>, DnsError> {
        let listed = self.0.list(access).await?;
        Ok(tagged(&listed)
            .into_iter()
            .filter(|r| r.managed.is_some())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "assertions in tests are the point")]

    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::{Companions, Listed, ZoneApi, canonical, companion_name, joined, split, tagged};
    use crate::zone::{DnsWriter, Record, Token, ZoneAccess};
    use crate::{DnsError, RecordType};

    #[derive(Default)]
    struct Zone {
        records: Mutex<Vec<Listed>>,
        next: Mutex<u32>,
    }

    impl Zone {
        fn put(&self, name: &str, kind: &str, value: &str) {
            let mut next = self.next.lock().unwrap();
            *next += 1;
            self.records.lock().unwrap().push(Listed {
                reference: format!("r{next}"),
                name: name.into(),
                kind_name: kind.into(),
                value: value.into(),
            });
        }

        fn names(&self) -> Vec<(String, String, String)> {
            let mut all: Vec<_> = self
                .records
                .lock()
                .unwrap()
                .iter()
                .map(|l| (l.name.clone(), l.kind_name.clone(), l.value.clone()))
                .collect();
            all.sort();
            all
        }
    }

    #[async_trait]
    impl ZoneApi for Zone {
        fn id(&self) -> &'static str {
            "test"
        }
        async fn check(&self, _access: &ZoneAccess) -> Result<(), DnsError> {
            Ok(())
        }
        async fn list(&self, _access: &ZoneAccess) -> Result<Vec<Listed>, DnsError> {
            Ok(self.records.lock().unwrap().clone())
        }
        async fn add(&self, _access: &ZoneAccess, record: &Record) -> Result<String, DnsError> {
            self.put(&record.name, record.kind.as_str(), &record.value);
            Ok(format!("r{}", self.next.lock().unwrap()))
        }
        async fn remove(&self, _access: &ZoneAccess, reference: &str) -> Result<(), DnsError> {
            self.records
                .lock()
                .unwrap()
                .retain(|l| l.reference != reference);
            Ok(())
        }
    }

    fn access() -> ZoneAccess {
        ZoneAccess {
            zone: "acme.com".into(),
            token: Token::new("t"),
        }
    }

    fn a(name: &str, value: &str) -> Record {
        Record {
            name: name.into(),
            kind: RecordType::A,
            value: value.into(),
            ttl: 300,
        }
    }

    #[test]
    fn a_companion_name_is_fixed_per_type_and_value() {
        let one = companion_name("Shop.Acme.com", RecordType::A, "192.0.2.1");
        assert!(
            one.starts_with("_ever-") && one.ends_with(".shop.acme.com"),
            "{one}"
        );
        assert_eq!(one.len(), "_ever-".len() + 16 + ".shop.acme.com".len());
        assert_eq!(
            one,
            companion_name("shop.acme.com", RecordType::A, "192.0.2.1")
        );
        assert_ne!(
            one,
            companion_name("shop.acme.com", RecordType::A, "192.0.2.2")
        );
        assert_ne!(
            one,
            companion_name("shop.acme.com", RecordType::Aaaa, "192.0.2.1")
        );
        // Pinned: a companion's name must never change between builds.
        assert_eq!(
            companion_name("acme.com", RecordType::Txt, "x"),
            "_ever-7edc475597b4c01f.acme.com"
        );
    }

    /// A wildcard's companion sits at its apex, apart from the apex's own records'.
    #[test]
    fn a_wildcards_companion_sits_at_its_apex() {
        let wild = companion_name("*.M.acme.com", RecordType::A, "192.0.2.1");
        assert!(
            wild.starts_with("_ever-") && wild.ends_with(".m.acme.com") && !wild.contains('*'),
            "{wild}"
        );
        assert_ne!(
            wild,
            companion_name("m.acme.com", RecordType::A, "192.0.2.1")
        );
    }

    #[test]
    fn an_address_written_out_in_full_is_the_same_address() {
        assert_eq!(
            canonical(RecordType::Aaaa, "2001:0db8:0000:0000:0000:0000:0000:0010"),
            "2001:db8::10"
        );
        assert_eq!(
            companion_name("a.acme.com", RecordType::Aaaa, "2001:DB8::10"),
            companion_name("a.acme.com", RecordType::Aaaa, "2001:db8:0:0:0:0:0:10")
        );
        assert_eq!(canonical(RecordType::Txt, " x "), " x ");
    }

    #[test]
    fn references_join_and_split_and_a_providers_own_stays_whole() {
        let both = joined("r1", "r22");
        assert_eq!(split(&both), Some(("r1", "r22")));
        assert_eq!(split("r1"), None);
        assert_eq!(split("&9:r1"), None);
        assert_eq!(split("&0:r1"), None);
    }

    #[tokio::test]
    async fn records_are_tagged_by_their_companions_and_foreign_ones_are_left_alone() {
        let w = Companions(Zone::default());
        w.0.put("shop.acme.com", "A", "192.0.2.9");
        let r = w
            .upsert_record(&access(), &a("shop.acme.com", "192.0.2.1"), "c-1")
            .await
            .unwrap();
        // Written twice: the same reference, nothing doubled.
        let again = w
            .upsert_record(&access(), &a("shop.acme.com", "192.0.2.1"), "c-1")
            .await
            .unwrap();
        assert_eq!(r, again);
        let at = w.records(&access(), "shop.acme.com").await.unwrap();
        assert_eq!(at.len(), 2);
        let ours = at.iter().find(|z| z.value == "192.0.2.1").unwrap();
        assert_eq!(ours.managed.as_deref(), Some("c-1"));
        assert!(
            at.iter()
                .any(|z| z.value == "192.0.2.9" && z.managed.is_none())
        );
        assert_eq!(w.list_managed(&access()).await.unwrap().len(), 1);

        // Someone's identical record is never adopted.
        let refused = w
            .upsert_record(&access(), &a("shop.acme.com", "192.0.2.9"), "c-2")
            .await;
        assert!(matches!(refused, Err(DnsError::Invalid(_))), "{refused:?}");
        // Outside the zone: refused.
        assert!(
            w.upsert_record(&access(), &a("x.other.com", "192.0.2.1"), "c-3")
                .await
                .is_err()
        );

        w.delete_record(&access(), &r).await.unwrap();
        assert_eq!(
            w.0.names(),
            vec![("shop.acme.com".into(), "A".into(), "192.0.2.9".into())],
            "the record and its companion are gone; the foreign one stays"
        );
        // Gone already: fine.
        w.delete_record(&access(), &r).await.unwrap();
    }

    #[tokio::test]
    async fn a_record_two_tags_name_stays_until_the_last_goes_and_a_lone_companion_is_reported() {
        let w = Companions(Zone::default());
        let one = w
            .upsert_record(&access(), &a("shop.acme.com", "192.0.2.1"), "c-1")
            .await
            .unwrap();
        let two = w
            .upsert_record(&access(), &a("shop.acme.com", "192.0.2.1"), "c-2")
            .await
            .unwrap();
        assert_eq!(w.list_managed(&access()).await.unwrap().len(), 2);
        assert_eq!(
            w.0.names()
                .iter()
                .filter(|n| n.0 == "shop.acme.com")
                .count(),
            1,
            "one record, two tags"
        );
        w.delete_record(&access(), &one).await.unwrap();
        assert_eq!(
            w.0.names()
                .iter()
                .filter(|n| n.0 == "shop.acme.com")
                .count(),
            1
        );
        w.delete_record(&access(), &two).await.unwrap();
        assert!(w.0.names().is_empty(), "{:?}", w.0.names());

        // A crash after the companion: it is reported by itself, as managed.
        w.0.put(
            &companion_name("old.acme.com", RecordType::A, "192.0.2.5"),
            "TXT",
            "ever-managed=c-9",
        );
        let lone = w.list_managed(&access()).await.unwrap();
        assert_eq!(lone.len(), 1);
        assert_eq!(lone[0].managed.as_deref(), Some("c-9"));
        assert!(lone[0].name.starts_with("_ever-"));
        w.delete_record(&access(), &lone[0].reference)
            .await
            .unwrap();
        assert_eq!(w.0.names(), Vec::<(String, String, String)>::new());
        // A companion-looking name with a tag that is not One's is just a record.
        w.0.put("_ever-zz.acme.com", "TXT", "ever-managed=c-1");
        assert!(
            tagged(&w.0.records.lock().unwrap())
                .iter()
                .all(|z| z.managed.is_none())
        );
    }
}
