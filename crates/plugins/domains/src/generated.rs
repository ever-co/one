//! Generated host names (spec 027 / H06 decision 12): every resource route gets a name
//! in the installation's zones before any custom domain exists.
//!
//! - production: `<resource>-<project>.<prod zone>`;
//! - another environment: `<resource>-<env>-<project>.<nonprod zone>`;
//! - a preview (spec H12): `<resource>-<ref>-<project>.<nonprod zone>`.
//!
//! The installation's prefix leads every first label: `one-` in production, `one-dev-` and
//! `one-stage-` on One's own dev and stage. They share the zone `ever.app` with each other and with
//! Ever Works' managed Apps, which never take `one` or a label starting `one-`
//! ([`SHARED_ZONE_PREFIX`]).
//!
//! Each part is a DNS label's worth of `[a-z0-9-]`; a label over 63 characters is shortened
//! deterministically (a prefix and 8 hex digits of its SHA-256). Names are unique per
//! installation: the first label is the natural one, and when it is taken (two workspaces share a
//! project slug, or the dashes of two names line up) the workspace's 4-character suffix is added,
//! then a hash of the owner. [`Allocator`] picks the first free one.

use sha2::{Digest as _, Sha256};

/// A DNS label's longest length.
pub const LABEL_MAX: usize = 63;

/// The installation's zones (`ONE_EDGE_PROD_ZONE`, `ONE_EDGE_NONPROD_ZONE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zones {
    /// Production hosts.
    pub prod: String,
    /// Every other environment's and previews' hosts.
    pub nonprod: String,
    /// The label prefix of every generated host ([`valid_zones`]): `one-` in production,
    /// `one-dev-` / `one-stage-` on One's own dev and stage.
    pub prefix: String,
}

/// The hosted installation's zone (spec 001 D17), shared with Ever Works' managed Apps: the
/// `hosting` plugin's `ever_one_deploy_api::SHARED_ZONE`, kept here too so this crate stays free
/// of the deploy contract.
pub const SHARED_ZONE: &str = "ever.app";

/// What every generated label on [`SHARED_ZONE`] starts with (`one-`, `one-dev-`): Ever Works
/// never hands out `one` or a label starting `one-` there (`ever_one_deploy_api::SHARED_ZONE_PREFIX`).
pub const SHARED_ZONE_PREFIX: &str = "one-";

impl Zones {
    /// The hosted installation's zones (spec 001 D17).
    #[must_use]
    pub fn hosted() -> Self {
        Self {
            prod: SHARED_ZONE.into(),
            nonprod: SHARED_ZONE.into(),
            prefix: SHARED_ZONE_PREFIX.into(),
        }
    }

    /// Whether either zone is [`SHARED_ZONE`].
    #[must_use]
    pub fn shared(prod: &str, nonprod: &str) -> bool {
        prod.eq_ignore_ascii_case(SHARED_ZONE) || nonprod.eq_ignore_ascii_case(SHARED_ZONE)
    }

    /// The prefix when the operator sets none: [`SHARED_ZONE_PREFIX`] when either zone is
    /// [`SHARED_ZONE`], empty otherwise (a zone of one's own needs no prefix).
    #[must_use]
    pub fn default_prefix(prod: &str, nonprod: &str) -> &'static str {
        if Self::shared(prod, nonprod) {
            SHARED_ZONE_PREFIX
        } else {
            ""
        }
    }
}

/// Whether `zones.prefix` may lead every generated host: [`valid_prefix`], and when either zone
/// is [`SHARED_ZONE`] it starts with [`SHARED_ZONE_PREFIX`].
#[must_use]
pub fn valid_zones(zones: &Zones) -> bool {
    valid_prefix(&zones.prefix)
        && (!Zones::shared(&zones.prod, &zones.nonprod)
            || zones.prefix.starts_with(SHARED_ZONE_PREFIX))
}

/// The longest installation prefix.
pub const PREFIX_MAX: usize = 16;

/// Whether `prefix` may lead every generated host: empty, or 2 to [`PREFIX_MAX`] characters of
/// `[a-z0-9-]` starting with a letter or digit and ending with exactly one `-` (`dev-`, `stage-`).
/// The same rule as the `hosting` plugin's `host_prefix`.
#[must_use]
pub fn valid_prefix(prefix: &str) -> bool {
    let Some(stem) = prefix.strip_suffix('-') else {
        return prefix.is_empty();
    };
    (2..=PREFIX_MAX).contains(&prefix.len())
        && !stem.ends_with('-')
        && !stem.starts_with('-')
        && stem
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && stem.get(2..4) != Some("--")
}

/// What a generated host names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner<'a> {
    /// A resource in its project's production environment.
    Production {
        /// The resource's name.
        resource: &'a str,
        /// The project's slug.
        project: &'a str,
    },
    /// A resource in another environment.
    Environment {
        /// The resource's name.
        resource: &'a str,
        /// The environment's name.
        environment: &'a str,
        /// The project's slug.
        project: &'a str,
    },
    /// A preview of a resource at a ref (spec H12).
    Preview {
        /// The resource's name.
        resource: &'a str,
        /// The ref (a branch or a pull request number).
        reference: &'a str,
        /// The project's slug.
        project: &'a str,
    },
}

/// `text` as label characters: lower case, every run of other characters one dash, no dash at
/// either end; `x` when nothing is left.
#[must_use]
pub fn slug(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_owned();
    if out.is_empty() { "x".into() } else { out }
}

fn hex8(text: &str) -> String {
    hex::encode(&Sha256::digest(text.as_bytes())[..4])
}

/// `label` at most [`LABEL_MAX`] characters: unchanged when it fits, else a prefix, a dash and 8
/// hex digits of the whole label's SHA-256 (deterministic, so the same owner keeps its name).
#[must_use]
pub fn fit(label: &str) -> String {
    fit_within(label, LABEL_MAX)
}

/// `label` at most `max` characters, as [`fit`] does for [`LABEL_MAX`] (room left for a prefix).
fn fit_within(label: &str, max: usize) -> String {
    if label.len() <= max {
        return label.to_owned();
    }
    let keep = max - 9;
    let prefix = label[..keep].trim_end_matches('-');
    format!("{prefix}-{}", hex8(label))
}

impl Owner<'_> {
    /// The first label's parts, before fitting.
    fn parts(&self) -> Vec<String> {
        match self {
            Self::Production { resource, project } => vec![slug(resource), slug(project)],
            Self::Environment {
                resource,
                environment,
                project,
            } => vec![slug(resource), slug(environment), slug(project)],
            Self::Preview {
                resource,
                reference,
                project,
            } => vec![slug(resource), slug(reference), slug(project)],
        }
    }

    const fn zone<'z>(&self, zones: &'z Zones) -> &'z str {
        match self {
            Self::Production { .. } => zones.prod.as_str(),
            Self::Environment { .. } | Self::Preview { .. } => zones.nonprod.as_str(),
        }
    }

    /// The host names to try, in order: the natural one, with the workspace's suffix, then with
    /// a hash of `owner_key` (unique per owner, so the last one is never taken by another).
    #[must_use]
    pub fn candidates(&self, zones: &Zones, workspace: &str, owner_key: &str) -> Vec<String> {
        let parts = self.parts().join("-");
        let zone = self.zone(zones);
        let suffix = slug(workspace);
        let suffix = suffix[suffix.len().saturating_sub(4)..].trim_start_matches('-');
        let prefix = &zones.prefix;
        let max = LABEL_MAX - prefix.len().min(PREFIX_MAX);
        vec![
            format!("{prefix}{}.{zone}", fit_within(&parts, max)),
            format!(
                "{prefix}{}.{zone}",
                fit_within(&format!("{parts}-{suffix}"), max)
            ),
            format!(
                "{prefix}{}.{zone}",
                fit_within(&format!("{parts}-{}", hex8(owner_key)), max)
            ),
        ]
    }
}

/// Picks free generated hosts against what is already taken (the database in the plugin, a set in
/// tests).
pub trait Allocator {
    /// Whether `host` is taken by another owner.
    fn taken(&self, host: &str) -> bool;
}

impl<S: std::hash::BuildHasher> Allocator for std::collections::HashSet<String, S> {
    fn taken(&self, host: &str) -> bool {
        self.contains(host)
    }
}

/// The first of `owner`'s candidates that `taken` does not hold.
#[must_use]
pub fn allocate(
    owner: &Owner<'_>,
    zones: &Zones,
    workspace: &str,
    owner_key: &str,
    taken: &dyn Allocator,
) -> String {
    let candidates = owner.candidates(zones, workspace, owner_key);
    candidates
        .iter()
        .find(|c| !taken.taken(c))
        .cloned()
        .unwrap_or_else(|| candidates[candidates.len() - 1].clone())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use rand::{Rng as _, SeedableRng as _};

    use super::{LABEL_MAX, Owner, Zones, allocate, fit, slug};

    #[test]
    fn names_follow_decision_12() {
        let zones = Zones::hosted();
        let none = HashSet::new();
        let prod = Owner::Production {
            resource: "Web",
            project: "Shop",
        };
        assert_eq!(
            allocate(&prod, &zones, "ws_01jabcd", "res_1/prod", &none),
            "one-web-shop.ever.app"
        );
        let staging = Owner::Environment {
            resource: "api",
            environment: "Staging",
            project: "shop",
        };
        assert_eq!(
            allocate(&staging, &zones, "ws_01jabcd", "res_2/stg", &none),
            "one-api-staging-shop.ever.app"
        );
        let preview = Owner::Preview {
            resource: "web",
            reference: "feat/new_login",
            project: "shop",
        };
        assert_eq!(
            allocate(&preview, &zones, "ws_01jabcd", "res_1/pr", &none),
            "one-web-feat-new-login-shop.ever.app"
        );
    }

    #[test]
    fn a_taken_name_gets_the_workspaces_suffix_then_a_hash() {
        let zones = Zones::hosted();
        let owner = Owner::Production {
            resource: "web",
            project: "shop",
        };
        let mut taken = HashSet::from(["one-web-shop.ever.app".to_owned()]);
        let second = allocate(&owner, &zones, "ws_01jzz9k", "res_9/prod", &taken);
        assert_eq!(second, "one-web-shop-zz9k.ever.app");
        taken.insert(second);
        let third = allocate(&owner, &zones, "ws_01jzz9k", "res_9/prod", &taken);
        assert!(third.starts_with("one-web-shop-"), "{third}");
        assert_eq!(third.len(), "one-web-shop-".len() + 8 + ".ever.app".len());
    }

    #[test]
    fn the_installation_prefix_leads_every_name() {
        // One's dev and stage share the zone with production (`ever.app`):
        // `one-dev-<resource>-<project>`.
        let zones = Zones {
            prefix: "one-dev-".into(),
            ..Zones::hosted()
        };
        let none = HashSet::new();
        let prod = Owner::Production {
            resource: "web",
            project: "shop",
        };
        assert_eq!(
            allocate(&prod, &zones, "ws_01jabcd", "res_1/prod", &none),
            "one-dev-web-shop.ever.app"
        );
        let long = "a".repeat(80);
        let owner = Owner::Production {
            resource: &long,
            project: "shop",
        };
        for host in owner.candidates(&zones, "ws_1", "o") {
            assert!(
                host.strip_suffix(".ever.app")
                    .is_some_and(|l| l.starts_with("one-dev-") && l.len() <= LABEL_MAX),
                "{host}"
            );
        }
        for good in ["", "dev-", "stage-", "eu1-"] {
            assert!(super::valid_prefix(good), "{good}");
        }
        for bad in [
            "dev",
            "-",
            "dev--",
            "-dev-",
            "Dev-",
            "a.b-",
            "abcdefghijklmnopq-",
        ] {
            assert!(!super::valid_prefix(bad), "{bad}");
        }
    }

    #[test]
    fn on_the_shared_zone_every_name_starts_with_one() {
        // Ever Works' managed Apps share `ever.app` and never take `one` or `one-*`.
        assert!(super::valid_zones(&Zones::hosted()));
        for good in ["one-", "one-dev-", "one-stage-"] {
            let zones = Zones {
                prefix: good.into(),
                ..Zones::hosted()
            };
            assert!(super::valid_zones(&zones), "{good}");
        }
        for bad in ["", "dev-", "stage-", "onedev-"] {
            let zones = Zones {
                prefix: bad.into(),
                ..Zones::hosted()
            };
            assert!(!super::valid_zones(&zones), "{bad}");
            // Either zone on `ever.app` is enough.
            let half = Zones {
                prod: "sites.example.com".into(),
                prefix: bad.into(),
                ..Zones::hosted()
            };
            assert!(!super::valid_zones(&half), "{bad}");
        }
        let own = Zones {
            prod: "sites.example.com".into(),
            nonprod: "preview.example.com".into(),
            prefix: String::new(),
        };
        assert!(super::valid_zones(&own));
        assert_eq!(Zones::default_prefix(&own.prod, &own.nonprod), "");
        assert_eq!(Zones::default_prefix("ever.app", &own.nonprod), "one-");
        let none = HashSet::new();
        let long = "a".repeat(80);
        for (resource, project) in [("www", "x"), ("api", "app"), (long.as_str(), "shop")] {
            let owner = Owner::Production { resource, project };
            for host in owner.candidates(&Zones::hosted(), "ws_1", "o") {
                assert!(
                    host.starts_with("one-") && host.ends_with(".ever.app"),
                    "{host}"
                );
            }
            let host = allocate(&owner, &Zones::hosted(), "ws_1", "o", &none);
            assert!(host.starts_with("one-"), "{host}");
        }
    }

    #[test]
    fn long_labels_are_shortened_deterministically() {
        let long = "a".repeat(80);
        let short = fit(&long);
        assert_eq!(short.len(), LABEL_MAX);
        assert_eq!(short, fit(&long), "the same name each time");
        assert_ne!(fit(&format!("{long}b")), short);
        assert_eq!(slug("--Hello  World!--"), "hello-world");
        assert_eq!(slug("___"), "x");
    }

    /// A-H06-8: 10,000 random project and resource names get unique hosts with every label at
    /// most 63 characters (a control: without the allocator, the dashes of two names collide).
    #[test]
    fn ten_thousand_random_names_are_unique_and_fit() {
        let zones = Zones::hosted();
        let mut rng = rand::rngs::StdRng::seed_from_u64(49_420);
        let alphabet: Vec<char> = "abcdefghijklmnopqrstuvwxyz0123456789-_ ".chars().collect();
        let word = |rng: &mut rand::rngs::StdRng| -> String {
            let n = rng.random_range(1..=40);
            (0..n)
                .map(|_| alphabet[rng.random_range(0..alphabet.len())])
                .collect()
        };
        let mut taken: HashSet<String> = HashSet::new();
        for i in 0..10_000 {
            let resource = word(&mut rng);
            let project = word(&mut rng);
            let workspace = format!("ws_{:04}", i % 37);
            let owner = Owner::Production {
                resource: &resource,
                project: &project,
            };
            let host = allocate(&owner, &zones, &workspace, &format!("res_{i}"), &taken);
            for label in host.split('.') {
                assert!(label.len() <= LABEL_MAX, "{host}");
                assert!(!label.starts_with('-') && !label.ends_with('-'), "{host}");
            }
            assert!(taken.insert(host.clone()), "{host} given twice");
        }
        // The control: two owners whose natural names line up get different hosts.
        let a = Owner::Production {
            resource: "web-api",
            project: "shop",
        };
        let b = Owner::Production {
            resource: "web",
            project: "api-shop",
        };
        assert_eq!(
            a.candidates(&zones, "ws_1", "a")[0],
            b.candidates(&zones, "ws_1", "b")[0]
        );
        let mut pair = HashSet::new();
        let first = allocate(&a, &zones, "ws_1", "a", &pair);
        pair.insert(first.clone());
        assert_ne!(allocate(&b, &zones, "ws_2", "b", &pair), first);
    }
}
