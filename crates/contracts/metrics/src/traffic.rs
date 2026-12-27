//! Traffic top lists (spec 037 decision 21): the most asked paths, the most frequent referrer
//! hosts and, when the node's agent has a `GeoIP` database, the most frequent countries of each
//! host's minute. A store sums a host's minutes per hour ([`crate::MetricsStore::write_top`]) and
//! answers a range's top ([`crate::MetricsStore::top`]).

use ever_one_core::{OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

/// The most asked paths a host's minute keeps.
pub const TOP_PATHS: usize = 50;

/// The most frequent referrer hosts a host's minute keeps.
pub const TOP_REFERRERS: usize = 20;

/// The most frequent countries a host's minute keeps.
pub const TOP_COUNTRIES: usize = 20;

/// The most keys one answer holds.
pub const MAX_TOP: usize = 50;

/// The longest key a store keeps (a longer path is cut at a character boundary).
pub const MAX_KEY_BYTES: usize = 512;

/// What a path segment that names one thing becomes.
pub const ID_SEGMENT: &str = ":id";

/// The key that counts a minute's keys past the most distinct ones a collector holds.
pub const OTHER_KEY: &str = ":other";

/// What a top list is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TopKind {
    /// Paths, normalised ([`normalise_path`]).
    Path,
    /// Referrer hosts.
    Referrer,
    /// Countries (ISO 3166-1 alpha-2; `??` when the database has no answer).
    Country,
}

impl TopKind {
    /// Every kind.
    pub const ALL: [Self; 3] = [Self::Path, Self::Referrer, Self::Country];

    /// Its name (`path`, `referrer`, `country`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Referrer => "referrer",
            Self::Country => "country",
        }
    }

    /// The kind named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }

    /// How many keys a host's minute keeps.
    #[must_use]
    pub const fn kept(self) -> usize {
        match self {
            Self::Path => TOP_PATHS,
            Self::Referrer => TOP_REFERRERS,
            Self::Country => TOP_COUNTRIES,
        }
    }
}

/// One key's count in a host's minute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopCount {
    /// Whose host it is.
    pub workspace: WorkspaceId,
    /// The host asked for.
    pub host: String,
    /// What the key is.
    pub kind: TopKind,
    /// The path, referrer host or country.
    pub key: String,
    /// How many requests.
    pub count: u64,
}

/// A range's top keys of one host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopQuery {
    /// Whose host: a store never answers with another workspace's counts.
    pub workspace: WorkspaceId,
    /// The host.
    pub host: String,
    /// What to rank.
    pub kind: TopKind,
    /// From (inclusive; the hour it falls in counts).
    #[serde(with = "time::serde::rfc3339")]
    pub from: OffsetDateTime,
    /// To (exclusive).
    #[serde(with = "time::serde::rfc3339")]
    pub to: OffsetDateTime,
    /// How many keys (at most [`MAX_TOP`]).
    pub limit: usize,
}

impl TopQuery {
    /// Whether a store can answer it.
    ///
    /// # Errors
    /// `invalid`, naming the first problem.
    pub fn validate(&self) -> Result<(), OneError> {
        if self.host.is_empty() || self.host.len() > 253 {
            return Err(OneError::invalid("invalid-host: a host name"));
        }
        if self.from >= self.to {
            return Err(OneError::invalid(
                "invalid-range: `from` is not before `to`",
            ));
        }
        if self.to - self.from > Duration::days(crate::query::MAX_RANGE_DAYS) {
            return Err(OneError::invalid(format!(
                "invalid-range: at most {} days",
                crate::query::MAX_RANGE_DAYS
            )));
        }
        if self.limit == 0 || self.limit > MAX_TOP {
            return Err(OneError::invalid(format!("invalid-limit: 1 to {MAX_TOP}")));
        }
        Ok(())
    }
}

/// One key of an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopRow {
    /// The path, referrer host or country.
    pub key: String,
    /// How many requests over the range.
    pub count: u64,
}

/// `rows` most counted first, ties by key, at most `limit`.
#[must_use]
pub fn ranked(mut rows: Vec<TopRow>, limit: usize) -> Vec<TopRow> {
    rows.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.key.cmp(&b.key)));
    rows.truncate(limit);
    rows
}

/// `key` cut to [`MAX_KEY_BYTES`] at a character boundary.
#[must_use]
pub fn cut_key(key: &str) -> &str {
    if key.len() <= MAX_KEY_BYTES {
        return key;
    }
    let mut end = MAX_KEY_BYTES;
    while !key.is_char_boundary(end) {
        end -= 1;
    }
    &key[..end]
}

/// Whether a path segment names one thing rather than a place: a number, a UUID, or a hash
/// (16 or more characters of hex, or of letters, digits and `_` with both letters and digits in
/// it; a slug's `-` keeps it a place).
fn names_one_thing(segment: &str) -> bool {
    if segment.is_empty() {
        return false;
    }
    let bytes = segment.as_bytes();
    if bytes.iter().all(u8::is_ascii_digit) {
        return true;
    }
    if is_uuid(segment) {
        return true;
    }
    if bytes.len() < 16 {
        return false;
    }
    if bytes.iter().all(u8::is_ascii_hexdigit) {
        return true;
    }
    let tokenish = bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_');
    tokenish && bytes.iter().any(u8::is_ascii_digit) && bytes.iter().any(u8::is_ascii_alphabetic)
}

fn is_uuid(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// A path as top lists count it: no query string, every segment that names one thing (a number,
/// a UUID, a hash) as [`ID_SEGMENT`], at most [`MAX_KEY_BYTES`].
#[must_use]
pub fn normalise_path(path: &str) -> String {
    let path = path.split(['?', '#']).next().unwrap_or("/");
    if path.is_empty() || path == "/" {
        return "/".to_owned();
    }
    let normalised: Vec<&str> = path
        .split('/')
        .map(|segment| {
            if names_one_thing(segment) {
                ID_SEGMENT
            } else {
                segment
            }
        })
        .collect();
    let mut out = normalised.join("/");
    if !out.starts_with('/') {
        out.insert(0, '/');
    }
    cut_key(&out).to_owned()
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::{TopKind, TopQuery, TopRow, cut_key, normalise_path, ranked};

    #[test]
    fn a_path_keeps_its_places_and_hides_its_ids() {
        assert_eq!(normalise_path("/"), "/");
        assert_eq!(normalise_path(""), "/");
        assert_eq!(normalise_path("/users/42/posts"), "/users/:id/posts");
        assert_eq!(
            normalise_path("/o/0b6a7e7c-2f0e-4c39-9a52-6f8c2d1e9b10/edit?x=1"),
            "/o/:id/edit"
        );
        assert_eq!(
            normalise_path("/assets/app.3f9a1c2b7d4e5f60.js"),
            "/assets/app.3f9a1c2b7d4e5f60.js",
            "a file name with a dot is a place"
        );
        assert_eq!(normalise_path("/blobs/3f9a1c2b7d4e5f60a1b2"), "/blobs/:id");
        assert_eq!(normalise_path("/t/AbC123xyz789QwErTy"), "/t/:id");
        assert_eq!(
            normalise_path("/docs/getting-started-guide"),
            "/docs/getting-started-guide",
            "words with no digit are a place"
        );
        assert_eq!(
            normalise_path("/blog/release-notes-2026-11-29"),
            "/blog/release-notes-2026-11-29",
            "a slug is a place"
        );
        assert_eq!(normalise_path("/v2/items/7/"), "/v2/items/:id/");
        assert_eq!(normalise_path("no-slash/1"), "/no-slash/:id");
    }

    #[test]
    fn a_long_path_is_cut_at_a_character() {
        let long = format!("/{}", "é".repeat(400));
        let cut = normalise_path(&long);
        assert!(cut.len() <= super::MAX_KEY_BYTES);
        assert!(long.starts_with(&cut));
        assert_eq!(cut_key("short"), "short");
    }

    #[test]
    fn kinds_have_names_and_sizes() {
        for kind in TopKind::ALL {
            assert_eq!(TopKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(TopKind::parse("ip"), None);
        assert_eq!(TopKind::Path.kept(), 50);
        assert_eq!(TopKind::Referrer.kept(), 20);
        assert_eq!(
            serde_json::to_value(TopKind::Country).unwrap(),
            serde_json::json!("country")
        );
    }

    #[test]
    fn a_query_is_checked() {
        let ok = TopQuery {
            workspace: ever_one_core::WorkspaceId::new(),
            host: "web.example.com".into(),
            kind: TopKind::Path,
            from: datetime!(2026-11-29 10:00 UTC),
            to: datetime!(2026-11-29 11:00 UTC),
            limit: 20,
        };
        assert!(ok.validate().is_ok());
        for bad in [
            TopQuery {
                host: String::new(),
                ..ok.clone()
            },
            TopQuery {
                to: ok.from,
                ..ok.clone()
            },
            TopQuery {
                from: ok.to - time::Duration::days(401),
                ..ok.clone()
            },
            TopQuery {
                limit: 0,
                ..ok.clone()
            },
            TopQuery {
                limit: 51,
                ..ok.clone()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn rows_rank_by_count_then_key() {
        let row = |key: &str, count| TopRow {
            key: key.into(),
            count,
        };
        assert_eq!(
            ranked(
                vec![row("/b", 3), row("/a", 3), row("/c", 9), row("/d", 1)],
                3
            ),
            vec![row("/c", 9), row("/a", 3), row("/b", 3)]
        );
    }
}
