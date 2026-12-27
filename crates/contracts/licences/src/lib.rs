//! `ever-one-licences-api` — the operated-software licence policy (spec 035 / H14 decisions 8 and
//! 9; target architecture §9; shared with H22's service catalogue).
//!
//! One operates software for its users; some licences forbid offering the software as a service,
//! or ask for the source of a modified network service. This crate holds the policy, not the
//! catalogue:
//!
//! - [`classify`] reads an SPDX licence expression (`MIT`, `Apache-2.0 OR MIT`,
//!   `GPL-2.0-only WITH Classpath-exception-2.0`, `(BSD-3-Clause AND SSPL-1.0)`) and answers its
//!   [`Class`]. An `OR` offers a choice, so the most permissive choice counts; an `AND` binds
//!   every term, so the most restrictive counts. **Unknown licences are
//!   [`Class::ServiceRestricted`]**: the policy fails closed.
//! - [`allowed_on`] answers whether software of a class may run on a [`Scope`] (Ever-managed
//!   capacity, or the workspace's own targets) given its [`Provenance`], and why not.
//!
//! Callers (placement validation, the catalogue endpoint, H22's templates) name the refusal with
//! [`Refusal::code`] and show the licence and its class with every entry.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::fmt;

use serde::{Deserialize, Serialize};

/// What a licence lets One do when it operates the software for a user, least restrictive first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Class {
    /// `MIT`, `Apache-2.0`, `BSD`, `ISC`, `PostgreSQL`, `Zlib` and the like: anywhere.
    Permissive,
    /// `GPL`, `LGPL`, `MPL`: anywhere (One distributes no modified copy).
    Copyleft,
    /// `AGPL`: anywhere, but only as unmodified upstream.
    NetworkCopyleft,
    /// `SSPL`, `BUSL`, `ELv2`, `RSAL`, Commons Clause, `FSL`, `SUL` and the like, and anything unknown: never
    /// on Ever-managed capacity; on a workspace's own targets after an acknowledgement.
    ServiceRestricted,
}

impl Class {
    /// The class as its label (`permissive`, `copyleft`, `network-copyleft`,
    /// `service-restricted`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Permissive => "permissive",
            Self::Copyleft => "copyleft",
            Self::NetworkCopyleft => "network-copyleft",
            Self::ServiceRestricted => "service-restricted",
        }
    }
}

impl fmt::Display for Class {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// SPDX identifiers by class (the seed; a `LicenseRef-*` is service-restricted unless allowed).
const PERMISSIVE: &[&str] = &[
    "0BSD",
    "Apache-2.0",
    "BSD-1-Clause",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSL-1.0",
    "CC0-1.0",
    "ISC",
    "MIT",
    "MIT-0",
    "PostgreSQL",
    "PSF-2.0",
    "Python-2.0",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "Unlicense",
    "Zlib",
];
const COPYLEFT: &[&str] = &[
    "EPL-2.0",
    "GPL-2.0",
    "GPL-2.0-only",
    "GPL-2.0-or-later",
    "GPL-3.0",
    "GPL-3.0-only",
    "GPL-3.0-or-later",
    "LGPL-2.1",
    "LGPL-2.1-only",
    "LGPL-2.1-or-later",
    "LGPL-3.0",
    "LGPL-3.0-only",
    "LGPL-3.0-or-later",
    "MPL-2.0",
];
const NETWORK_COPYLEFT: &[&str] = &["AGPL-3.0", "AGPL-3.0-only", "AGPL-3.0-or-later"];
// Named for the reader: these are service-restricted, as is every identifier not listed above.
const SERVICE_RESTRICTED: &[&str] = &[
    "BUSL-1.1",
    "Elastic-2.0",
    "SSPL-1.0",
    "LicenseRef-BSL",
    "LicenseRef-CommonsClause",
    "LicenseRef-CSL",
    "LicenseRef-FSL",
    "LicenseRef-RSAL",
    "LicenseRef-SUL",
    "LicenseRef-Timescale",
];

/// One identifier's class. `BSL-1.0` is the Boost licence (permissive); the Business Source
/// Licence is `BUSL-1.1`.
fn class_of_id(id: &str, allowed_refs: &[&str]) -> Class {
    let id = id.trim_end_matches('+');
    if SERVICE_RESTRICTED
        .iter()
        .any(|known| known.eq_ignore_ascii_case(id))
    {
        return Class::ServiceRestricted;
    }
    if id.starts_with("LicenseRef-") {
        return if allowed_refs.iter().any(|a| a.eq_ignore_ascii_case(id)) {
            Class::Permissive
        } else {
            Class::ServiceRestricted
        };
    }
    for (list, class) in [
        (PERMISSIVE, Class::Permissive),
        (COPYLEFT, Class::Copyleft),
        (NETWORK_COPYLEFT, Class::NetworkCopyleft),
    ] {
        if list.iter().any(|known| known.eq_ignore_ascii_case(id)) {
            return class;
        }
    }
    Class::ServiceRestricted
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Id(String),
    And,
    Or,
    With,
    Open,
    Close,
}

fn tokens(expression: &str) -> Vec<Token> {
    let spaced = expression.replace('(', " ( ").replace(')', " ) ");
    spaced
        .split_whitespace()
        .map(|word| match word {
            "(" => Token::Open,
            ")" => Token::Close,
            w if w.eq_ignore_ascii_case("AND") => Token::And,
            w if w.eq_ignore_ascii_case("OR") => Token::Or,
            w if w.eq_ignore_ascii_case("WITH") => Token::With,
            w => Token::Id(w.to_owned()),
        })
        .collect()
}

/// A recursive-descent reader: `or := and (OR and)*`, `and := term (AND term)*`,
/// `term := '(' or ')' | id [WITH exception]`. Anything malformed is `None`.
struct Reader<'a> {
    tokens: &'a [Token],
    at: usize,
    allowed_refs: &'a [&'a str],
}

impl Reader<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn or(&mut self) -> Option<Class> {
        let mut class = self.and()?;
        while self.peek() == Some(&Token::Or) {
            self.at += 1;
            class = class.min(self.and()?);
        }
        Some(class)
    }

    fn and(&mut self) -> Option<Class> {
        let mut class = self.term()?;
        while self.peek() == Some(&Token::And) {
            self.at += 1;
            class = class.max(self.term()?);
        }
        Some(class)
    }

    fn term(&mut self) -> Option<Class> {
        match self.tokens.get(self.at)?.clone() {
            Token::Open => {
                self.at += 1;
                let class = self.or()?;
                (self.peek() == Some(&Token::Close)).then_some(())?;
                self.at += 1;
                Some(class)
            }
            Token::Id(id) => {
                self.at += 1;
                // An exception (`WITH Classpath-exception-2.0`) relaxes linking terms, not the
                // licence's class for operating the software.
                if self.peek() == Some(&Token::With) {
                    self.at += 1;
                    matches!(self.tokens.get(self.at), Some(Token::Id(_))).then_some(())?;
                    self.at += 1;
                }
                Some(class_of_id(&id, self.allowed_refs))
            }
            _ => None,
        }
    }
}

/// The class of an SPDX licence expression; anything unknown or malformed is
/// [`Class::ServiceRestricted`].
#[must_use]
pub fn classify(expression: &str) -> Class {
    classify_with(expression, &[])
}

/// [`classify`], with `LicenseRef-*` identifiers a reviewer allowed (`allowed_refs`) counted as
/// permissive.
#[must_use]
pub fn classify_with(expression: &str, allowed_refs: &[&str]) -> Class {
    let tokens = tokens(expression);
    if tokens.is_empty() {
        return Class::ServiceRestricted;
    }
    let mut reader = Reader {
        tokens: &tokens,
        at: 0,
        allowed_refs,
    };
    match reader.or() {
        Some(class) if reader.at == tokens.len() => class,
        _ => Class::ServiceRestricted,
    }
}

/// Where software runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scope {
    /// Ever-managed capacity: platform targets One operates.
    Platform,
    /// A workspace's own targets (its servers, its attached clusters).
    Workspace,
}

/// Where the image comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Provenance {
    /// The upstream project's own image, unmodified, by digest.
    UpstreamUnmodified,
    /// An image Ever builds from upstream (a flavour with curated extensions).
    CatalogBuilt,
    /// An image the workspace names (`image_override`).
    Custom,
}

/// Why software may not run where it was asked to.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// A service-restricted licence on Ever-managed capacity.
    #[error("{spdx} is {class}: it never runs on Ever-managed capacity")]
    RestrictedOnManagedCapacity {
        /// The licence expression.
        spdx: String,
        /// Its class.
        class: Class,
    },
    /// A service-restricted licence on the workspace's own target, not acknowledged yet.
    #[error(
        "{spdx} is {class}: a workspace admin must acknowledge it before it runs on the workspace's own targets"
    )]
    NeedsAcknowledgement {
        /// The licence expression.
        spdx: String,
        /// Its class.
        class: Class,
    },
    /// A network-copyleft licence on an image that is not unmodified upstream.
    #[error("{spdx} is network-copyleft: only the unmodified upstream image runs")]
    ModifiedNetworkCopyleft {
        /// The licence expression.
        spdx: String,
    },
    /// A custom image on Ever-managed capacity, which runs catalogue images only.
    #[error(
        "Ever-managed capacity runs catalogue images only; a custom image needs the workspace's own target"
    )]
    CustomImageOnManagedCapacity,
}

impl Refusal {
    /// The refusal's code, as a placement problem names it.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::RestrictedOnManagedCapacity { .. } => "licence_restricted_on_managed_capacity",
            Self::NeedsAcknowledgement { .. } => "licence_needs_acknowledgement",
            Self::ModifiedNetworkCopyleft { .. } => "licence_modified_network_copyleft",
            Self::CustomImageOnManagedCapacity => "custom_image_on_managed_capacity",
        }
    }
}

/// Whether software licensed `spdx` from an image of `provenance` may run on `scope`
/// (decisions 7 and 9). `acknowledged` says the workspace acknowledged this licence (its
/// `licence_acks` row); it only matters on the workspace's own targets.
///
/// # Errors
/// The [`Refusal`] that names why not.
pub fn allowed_on(
    scope: Scope,
    provenance: Provenance,
    spdx: &str,
    acknowledged: bool,
) -> Result<Class, Refusal> {
    let class = classify(spdx);
    if scope == Scope::Platform && provenance == Provenance::Custom {
        return Err(Refusal::CustomImageOnManagedCapacity);
    }
    match class {
        Class::ServiceRestricted if scope == Scope::Platform => {
            Err(Refusal::RestrictedOnManagedCapacity {
                spdx: spdx.to_owned(),
                class,
            })
        }
        Class::ServiceRestricted if !acknowledged => Err(Refusal::NeedsAcknowledgement {
            spdx: spdx.to_owned(),
            class,
        }),
        Class::NetworkCopyleft if provenance != Provenance::UpstreamUnmodified => {
            Err(Refusal::ModifiedNetworkCopyleft {
                spdx: spdx.to_owned(),
            })
        }
        _ => Ok(class),
    }
}

#[cfg(test)]
mod tests {
    use super::{Class, Provenance, Refusal, Scope, allowed_on, classify, classify_with};

    /// Decision 8: single identifiers by class; unknown and malformed fail closed.
    #[test]
    fn identifiers_fall_into_their_classes_and_unknowns_fail_closed() {
        for (spdx, class) in [
            ("MIT", Class::Permissive),
            ("Apache-2.0", Class::Permissive),
            ("PostgreSQL", Class::Permissive),
            ("BSD-3-Clause", Class::Permissive),
            ("BSL-1.0", Class::Permissive),
            ("GPL-2.0-only", Class::Copyleft),
            ("GPL-2.0+", Class::Copyleft),
            ("MPL-2.0", Class::Copyleft),
            ("AGPL-3.0-only", Class::NetworkCopyleft),
            ("SSPL-1.0", Class::ServiceRestricted),
            ("BUSL-1.1", Class::ServiceRestricted),
            ("Elastic-2.0", Class::ServiceRestricted),
            ("LicenseRef-unknown", Class::ServiceRestricted),
            ("Something-Unheard-Of", Class::ServiceRestricted),
            ("", Class::ServiceRestricted),
            ("MIT AND", Class::ServiceRestricted),
            ("(MIT", Class::ServiceRestricted),
        ] {
            assert_eq!(classify(spdx), class, "{spdx}");
        }
        assert_eq!(
            classify_with("LicenseRef-ever-reviewed", &["LicenseRef-ever-reviewed"]),
            Class::Permissive,
            "a reviewed reference is allowed"
        );
    }

    /// Plan §2: an `OR` picks the most permissive choice, an `AND` the most restrictive term, a
    /// `WITH` exception keeps the licence's class, parentheses group.
    #[test]
    fn expressions_take_the_choice_or_the_whole() {
        assert_eq!(classify("Apache-2.0 OR MIT"), Class::Permissive);
        assert_eq!(
            classify("SSPL-1.0 OR AGPL-3.0-only"),
            Class::NetworkCopyleft
        );
        assert_eq!(classify("MIT AND GPL-2.0-only"), Class::Copyleft);
        assert_eq!(
            classify("BSD-3-Clause AND SSPL-1.0"),
            Class::ServiceRestricted
        );
        assert_eq!(
            classify("GPL-2.0-only WITH Classpath-exception-2.0"),
            Class::Copyleft
        );
        assert_eq!(
            classify("(MIT OR SSPL-1.0) AND Apache-2.0"),
            Class::Permissive
        );
        assert_eq!(
            classify("MIT OR (SSPL-1.0 AND BUSL-1.1)"),
            Class::Permissive
        );
        assert_eq!(classify("mit or apache-2.0"), Class::Permissive, "case");
    }

    /// A-H14-2's unit part: `mongodb` (SSPL), `dragonfly` (BUSL) and an unknown reference are
    /// refused on Ever-managed capacity and pass on the workspace's own target once acknowledged;
    /// a modified AGPL image is refused everywhere; controls: `valkey` (BSD-3-Clause) passes on
    /// the platform, unmodified `redis` (AGPL) passes, a custom image is refused on the platform
    /// only.
    #[test]
    fn the_matrix_of_scopes_provenances_and_acknowledgements() {
        use Provenance::{CatalogBuilt, Custom, UpstreamUnmodified};
        use Scope::{Platform, Workspace};
        for restricted in ["SSPL-1.0", "BUSL-1.1", "LicenseRef-unknown"] {
            let refused = allowed_on(Platform, UpstreamUnmodified, restricted, true).unwrap_err();
            assert_eq!(
                refused.code(),
                "licence_restricted_on_managed_capacity",
                "{restricted}"
            );
            let unacked = allowed_on(Workspace, UpstreamUnmodified, restricted, false).unwrap_err();
            assert_eq!(
                unacked.code(),
                "licence_needs_acknowledgement",
                "{restricted}"
            );
            assert_eq!(
                allowed_on(Workspace, UpstreamUnmodified, restricted, true),
                Ok(Class::ServiceRestricted)
            );
        }
        assert_eq!(
            allowed_on(Platform, UpstreamUnmodified, "BSD-3-Clause", false),
            Ok(Class::Permissive)
        );
        assert_eq!(
            allowed_on(Platform, UpstreamUnmodified, "AGPL-3.0-only", false),
            Ok(Class::NetworkCopyleft)
        );
        for scope in [Platform, Workspace] {
            assert!(matches!(
                allowed_on(scope, CatalogBuilt, "AGPL-3.0-only", true),
                Err(Refusal::ModifiedNetworkCopyleft { .. })
            ));
        }
        assert_eq!(
            allowed_on(Platform, Custom, "MIT", false),
            Err(Refusal::CustomImageOnManagedCapacity)
        );
        assert_eq!(
            allowed_on(Workspace, Custom, "MIT", false),
            Ok(Class::Permissive)
        );
        assert_eq!(
            allowed_on(Platform, CatalogBuilt, "GPL-2.0-only", false),
            Ok(Class::Copyleft)
        );
    }
}
