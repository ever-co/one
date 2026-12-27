//! Typed, time-ordered identifiers: `<prefix>_<ULID>` (spec 022 / H01 decision 7a).
//!
//! The prefix names the object's type in every id (`env_`, `res_`, `rel_` here; each hosting spec
//! uses the same form for its own objects), and the ULID makes ids sort by creation time. Ids are
//! made by one monotonic generator per process, so two ids made in the same millisecond still sort
//! in the order they were made. The ULID is the canonical upper-case Crockford base 32 text.

use ever_one_core::ordered_ulid;

/// Environments.
pub const ENVIRONMENT: &str = "env";
/// Resources.
pub const RESOURCE: &str = "res";
/// Releases.
pub const RELEASE: &str = "rel";

/// A fresh id with `prefix` (`env`, `res`, `rel`, or another spec's).
#[must_use]
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", ordered_ulid())
}

/// Whether `prefix` is an id prefix: 2–8 lower-case ASCII letters.
#[must_use]
pub fn valid_prefix(prefix: &str) -> bool {
    (2..=8).contains(&prefix.len()) && prefix.bytes().all(|b| b.is_ascii_lowercase())
}

/// The prefix of an id of the form `<prefix>_<ULID>`, or `None` when it is not one.
#[must_use]
pub fn prefix_of(id: &str) -> Option<&str> {
    let (prefix, ulid) = id.split_once('_')?;
    (valid_prefix(prefix) && valid_ulid(ulid)).then_some(prefix)
}

/// Whether `id` is `<prefix>_<ULID>` with exactly this prefix.
#[must_use]
pub fn is_id(id: &str, prefix: &str) -> bool {
    prefix_of(id) == Some(prefix)
}

/// Whether `text` is a canonical ULID: 26 upper-case Crockford base 32 characters, the first at
/// most `7` (128 bits).
#[must_use]
pub fn valid_ulid(text: &str) -> bool {
    text.len() == 26
        && text.as_bytes()[0] <= b'7'
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b.is_ascii_uppercase() && !b"ILOU".contains(&b)))
}

#[cfg(test)]
mod tests {
    use regex::Regex;

    use super::{ENVIRONMENT, RELEASE, RESOURCE, is_id, new_id, prefix_of, valid_ulid};

    /// A-H01-11: every id matches the spec's pattern and ids sort by creation time, also when
    /// many are made in one millisecond.
    #[test]
    fn ids_match_the_pattern_and_sort_by_creation() {
        let pattern = Regex::new("^(env|res|rel)_[0-9A-HJKMNP-TV-Z]{26}$").unwrap();
        let mut made = Vec::new();
        for i in 0..3_000 {
            let prefix = [ENVIRONMENT, RESOURCE, RELEASE][i % 3];
            let id = new_id(prefix);
            assert!(pattern.is_match(&id), "{id}");
            assert!(is_id(&id, prefix) && prefix_of(&id) == Some(prefix));
            made.push(id);
        }
        // The ULID part alone (the prefix differs between the three kinds).
        let ulids: Vec<&str> = made.iter().map(|id| &id[4..]).collect();
        let mut sorted = ulids.clone();
        sorted.sort_unstable();
        assert_eq!(ulids, sorted, "made in order, sorted in order");
        let mut unique = sorted.clone();
        unique.dedup();
        assert_eq!(unique.len(), sorted.len(), "no two ids are equal");
    }

    #[test]
    fn foreign_shapes_are_not_ids() {
        // Known-good control first: a real id passes.
        assert!(is_id(&new_id("res"), "res"));
        for bad in [
            "res_",
            "res_01J9W6ZZZZZZZZZZZZZZZZZZZ",  // 25
            "res_01j9w6zzzzzzzzzzzzzzzzzzzz", // lower case
            "res_01J9W6ZZZZZZZZZZZZZZZZZZZI", // I is not Crockford
            "res_81J9W6ZZZZZZZZZZZZZZZZZZZZ", // over 128 bits
            "01J9W6ZZZZZZZZZZZZZZZZZZZZ",     // bare ULID
            "RES_01J9W6ZZZZZZZZZZZZZZZZZZZZ", // upper-case prefix
        ] {
            assert!(!is_id(bad, "res"), "{bad}");
        }
        assert!(!is_id(&new_id("env"), "res"), "another type's id");
        assert!(valid_ulid("01J9W6ZZZZZZZZZZZZZZZZZZZZ"));
    }
}
