//! The agent policy (spec 025 / H04, with the discovery keys): what a node collects and sends, what
//! it masks, how it takes updates, whether it may write at all, and how often what runs on it is
//! scanned.
//!
//! A policy is set at four levels, most specific first: the **node**, its **groups** (every
//! server group whose selector matches its labels, in name order), **rules** (a workspace's label
//! selectors with a policy, in their order) and the workspace's **default**. Each level says, per
//! value, one of three things:
//!
//! - nothing (the key is absent): **leave** it to the next level;
//! - `null`: **clear** it: the value is One's built-in one, whatever a less specific level says;
//! - a value: **set** it.
//!
//! [`resolve`] walks the levels and answers the [`EffectivePolicy`] and where each value came
//! from. One pushes the effective policy to the node (`policy.apply`) when a level changes and
//! when the node's `hello` reports another [`EffectivePolicy::hash`] (its capability
//! [`POLICY_CAPABILITY`]), so a node that was offline catches up when it links.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

/// The `hello` capability under which a node reports the hash of the policy it holds.
pub const POLICY_CAPABILITY: &str = "policy";

/// The shortest and longest period between two scans of what runs on a node (seconds).
pub const DISCOVERY_PERIOD_S: std::ops::RangeInclusive<u32> = 60..=86_400;

/// The most masking patterns a level may name, and the longest one.
pub const MASKING_MAX: usize = 50;
const PATTERN_MAX: usize = 200;

/// How a node takes a new agent release.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateMode {
    /// With its channel's rollouts (the default).
    #[default]
    Automatic,
    /// Only when a person approves it for this node (a pin to the release).
    ApproveFirst,
}

/// One value of a level: `None` leaves it, `Some(None)` clears it, `Some(Some(v))` sets it.
pub type Setting<T> = Option<Option<T>>;

/// A present key (`null` included) is a setting; an absent one stays `None` (leave).
fn setting<'de, D, T>(d: D) -> Result<Setting<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// What one level says. A key left out leaves the value to the next level; `null` clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyLevel {
    /// Send the node's metrics.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "setting"
    )]
    pub metrics: Setting<bool>,
    /// Send its processes' and its own logs.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "setting"
    )]
    pub logs: Setting<bool>,
    /// Patterns (names of variables, labels or arguments, `*` as a wildcard) whose values are
    /// masked before anything leaves the node.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "setting"
    )]
    pub masking: Setting<Vec<String>>,
    /// How the node takes a new agent release.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "setting"
    )]
    pub update_mode: Setting<UpdateMode>,
    /// A version the agent stays on.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "setting"
    )]
    pub pinned_version: Setting<String>,
    /// The node changes nothing on its host (every write is refused and audited).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "setting"
    )]
    pub read_only: Setting<bool>,
    /// What runs on the node is scanned.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "setting"
    )]
    pub discovery_enabled: Setting<bool>,
    /// Seconds between two scans ([`DISCOVERY_PERIOD_S`]).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "setting"
    )]
    pub discovery_period_s: Setting<u32>,
}

impl PolicyLevel {
    /// What is wrong with this level, in words; empty when nothing is.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(Some(period)) = self.discovery_period_s
            && !DISCOVERY_PERIOD_S.contains(&period)
        {
            out.push(format!(
                "`discovery_period_s` is {} to {} seconds",
                DISCOVERY_PERIOD_S.start(),
                DISCOVERY_PERIOD_S.end()
            ));
        }
        if let Some(Some(patterns)) = &self.masking {
            if patterns.len() > MASKING_MAX {
                out.push(format!("`masking` names at most {MASKING_MAX} patterns"));
            }
            if patterns
                .iter()
                .any(|p| p.trim().is_empty() || p.len() > PATTERN_MAX)
            {
                out.push(format!(
                    "a `masking` pattern is 1 to {PATTERN_MAX} characters"
                ));
            }
        }
        if let Some(Some(version)) = &self.pinned_version
            && !valid_version(version)
        {
            out.push("`pinned_version` is a version such as `1.4.2`".into());
        }
        out
    }

    /// Whether the level says nothing at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

fn valid_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        && v.starts_with(|c: char| c.is_ascii_digit())
}

/// What a node runs by: every value resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is one switch of the policy, set on its own at each level"
)]
pub struct EffectivePolicy {
    /// Send the node's metrics.
    pub metrics: bool,
    /// Send logs.
    pub logs: bool,
    /// Patterns masked before anything leaves the node.
    pub masking: Vec<String>,
    /// How the node takes a new agent release.
    pub update_mode: UpdateMode,
    /// A version the agent stays on.
    pub pinned_version: Option<String>,
    /// The node changes nothing on its host.
    pub read_only: bool,
    /// What runs on the node is scanned.
    pub discovery_enabled: bool,
    /// Seconds between two scans.
    pub discovery_period_s: u32,
}

impl Default for EffectivePolicy {
    /// One's built-in policy: everything sent, nothing masked, automatic updates, writes allowed, a
    /// scan every 15 minutes.
    fn default() -> Self {
        Self {
            metrics: true,
            logs: true,
            masking: Vec::new(),
            update_mode: UpdateMode::Automatic,
            pinned_version: None,
            read_only: false,
            discovery_enabled: true,
            discovery_period_s: 900,
        }
    }
}

impl EffectivePolicy {
    /// A short hash of the policy, which the node reports at `hello`.
    #[must_use]
    pub fn hash(&self) -> String {
        let text = serde_json::to_string(self).unwrap_or_default();
        format!("{:016x}", crate::runtime::name_hash(&text))
    }
}

/// Where an effective value came from: the level's kind and its name (`node`, `group:db`,
/// `rule:edge`, `default`), or `built-in`.
pub type Source = String;

/// `policy.apply`'s payload: the effective policy and its hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyApply {
    /// The policy.
    pub policy: EffectivePolicy,
    /// [`EffectivePolicy::hash`].
    pub hash: String,
}

/// The effective policy of `levels` (most specific first, each with its source) and where each
/// value came from (by key). A level that sets a value decides it; one that clears it gives
/// One's built-in value; one that leaves it passes to the next level.
#[must_use]
pub fn resolve(levels: &[(Source, &PolicyLevel)]) -> (EffectivePolicy, BTreeMap<String, Source>) {
    let mut out = EffectivePolicy::default();
    let built = EffectivePolicy::default();
    let mut sources = BTreeMap::new();
    macro_rules! pick {
        ($field:ident $(, $wrap:path)?) => {{
            let found = levels.iter().find_map(|(source, level)| {
                level.$field.as_ref().map(|v| (source.clone(), v.clone()))
            });
            let key = stringify!($field).to_owned();
            match found {
                Some((source, Some(value))) => {
                    out.$field = $($wrap)?(value);
                    sources.insert(key, source);
                }
                Some((source, None)) => {
                    out.$field = built.$field.clone();
                    sources.insert(key, format!("{source} (cleared)"));
                }
                None => {
                    sources.insert(key, "built-in".to_owned());
                }
            }
        }};
    }
    pick!(metrics);
    pick!(logs);
    pick!(masking);
    pick!(update_mode);
    pick!(pinned_version, Some);
    pick!(read_only);
    pick!(discovery_enabled);
    pick!(discovery_period_s);
    (out, sources)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{EffectivePolicy, PolicyLevel, UpdateMode, resolve};

    fn level(v: serde_json::Value) -> PolicyLevel {
        serde_json::from_value(v).unwrap()
    }

    /// A node value beats group, rule and default; `null` clears an inherited value and an absent
    /// key leaves it.
    #[test]
    fn the_most_specific_level_decides_and_clear_is_not_leave() {
        let default = level(json!({ "metrics": false, "discovery_period_s": 3600,
                                     "masking": ["*_TOKEN"] }));
        let rule = level(json!({ "update_mode": "approve-first", "metrics": true }));
        let group = level(json!({ "pinned_version": "1.4.2", "masking": null }));
        let node = level(json!({ "metrics": false }));
        let levels = [
            ("node".to_owned(), &node),
            ("group:db".to_owned(), &group),
            ("rule:edge".to_owned(), &rule),
            ("default".to_owned(), &default),
        ];
        let (policy, sources) = resolve(&levels);
        assert!(!policy.metrics, "the node beats the rule");
        assert_eq!(sources["metrics"], "node");
        assert_eq!(policy.update_mode, UpdateMode::ApproveFirst);
        assert_eq!(sources["update_mode"], "rule:edge");
        assert_eq!(policy.pinned_version.as_deref(), Some("1.4.2"));
        assert!(
            policy.masking.is_empty(),
            "the group cleared the default's masking"
        );
        assert_eq!(sources["masking"], "group:db (cleared)");
        assert_eq!(policy.discovery_period_s, 3600, "left to the default");
        assert_eq!(sources["read_only"], "built-in");

        // The control: without the group's `null`, the default's masking is inherited.
        let (inherited, _) =
            resolve(&[("node".to_owned(), &node), ("default".to_owned(), &default)]);
        assert_eq!(inherited.masking, ["*_TOKEN"]);
        assert_ne!(inherited.hash(), policy.hash());
        assert_eq!(resolve(&[]).0, EffectivePolicy::default());
    }

    #[test]
    fn a_level_round_trips_leave_clear_and_set() {
        let text = json!({ "read_only": null, "logs": false });
        let parsed = level(text.clone());
        assert_eq!(parsed.read_only, Some(None));
        assert_eq!(parsed.logs, Some(Some(false)));
        assert_eq!(parsed.metrics, None);
        assert_eq!(serde_json::to_value(&parsed).unwrap(), text);
        assert!(level(json!({})).is_empty());
        assert!(serde_json::from_value::<PolicyLevel>(json!({ "colour": 1 })).is_err());
    }

    #[test]
    fn a_level_with_bad_values_says_what() {
        let bad = level(json!({ "discovery_period_s": 5, "pinned_version": "latest",
                                 "masking": [""] }));
        assert_eq!(bad.problems().len(), 3, "{:?}", bad.problems());
        assert!(
            level(json!({ "discovery_period_s": 60, "pinned_version": "1.4.2-rc.1" }))
                .problems()
                .is_empty()
        );
    }
}
