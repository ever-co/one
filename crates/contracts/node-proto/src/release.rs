//! Agent releases and self-update (spec 025 decision 15).
//!
//! A release is a version for an architecture, published on a channel (`stable`, `beta`,
//! `edge`), with the binary's address, its SHA-256 and an Ed25519 signature by the release key
//! over [`release_message`]. The agent verifies both before it runs the binary. `min_from` makes
//! an older agent step through that version first.

use serde::{Deserialize, Serialize};

/// The release channels, as H35's instance channels.
pub const CHANNELS: [&str; 3] = ["stable", "beta", "edge"];

/// What the release key signs.
#[must_use]
pub fn release_message(version: &str, arch: &str, sha256: &str) -> Vec<u8> {
    format!(
        "ever-node-release/v1\n{version}\n{arch}\n{}\n",
        sha256.to_ascii_lowercase()
    )
    .into_bytes()
}

/// The payload of `agent.update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateOrder {
    /// The version to run.
    pub version: String,
    /// The architecture the binary is for (`x86_64`, `aarch64`).
    pub arch: String,
    /// Where the binary is.
    pub url: String,
    /// Its SHA-256 (hex).
    pub sha256: String,
    /// The release key's signature over [`release_message`] (base64).
    pub signature: String,
    /// An agent older than this steps through it first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_from: Option<String>,
}

/// `a < b` for dotted versions (`0.3.10 > 0.3.9`); a pre-release suffix sorts before its
/// release (`0.4.0-rc.1 < 0.4.0`).
#[must_use]
pub fn older(a: &str, b: &str) -> bool {
    fn parts(v: &str) -> (Vec<u64>, Option<&str>) {
        let v = v.trim_start_matches('v');
        let (core, pre) = match v.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (v, None),
        };
        (
            core.split('.').map(|p| p.parse().unwrap_or(0)).collect(),
            pre,
        )
    }
    let ((mut core_a, pre_a), (mut core_b, pre_b)) = (parts(a), parts(b));
    let len = core_a.len().max(core_b.len());
    core_a.resize(len, 0);
    core_b.resize(len, 0);
    match core_a.cmp(&core_b) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Greater => false,
        std::cmp::Ordering::Equal => match (pre_a, pre_b) {
            (Some(left), Some(right)) => left < right,
            (Some(_), None) => true,
            _ => false,
        },
    }
}

/// The waves of a rollout over `n` nodes: one node, then 10 % (at least one), then the rest.
#[must_use]
pub fn waves(n: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut left = n;
    for size in [1, n.div_ceil(10).max(1)] {
        if left == 0 {
            break;
        }
        let take = size.min(left);
        out.push(take);
        left -= take;
    }
    if left > 0 {
        out.push(left);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{older, release_message, waves};

    #[test]
    fn versions_compare_by_number_and_pre_releases_come_first() {
        assert!(older("0.3.9", "0.3.10"));
        assert!(!older("0.3.10", "0.3.9"));
        assert!(older("0.4.0-rc.1", "0.4.0"));
        assert!(!older("0.4.0", "0.4.0"));
        assert!(older("v1.2", "1.2.1"));
    }

    #[test]
    fn waves_are_one_node_then_ten_percent_then_the_rest() {
        assert_eq!(waves(0), Vec::<usize>::new());
        assert_eq!(waves(1), [1]);
        assert_eq!(waves(2), [1, 1]);
        assert_eq!(waves(25), [1, 3, 21]);
        assert_eq!(waves(100), [1, 10, 89]);
    }

    #[test]
    fn the_signed_message_names_version_arch_and_digest() {
        assert_eq!(
            release_message("0.4.0", "x86_64", "AB12"),
            b"ever-node-release/v1\n0.4.0\nx86_64\nab12\n"
        );
    }
}
