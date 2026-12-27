//! Server labels, roles and selectors (spec 025 / H04 decision 18).
//!
//! - **Labels** are `key=value` with the syntax of Kubernetes node labels, so a placement rule
//!   moves between a node and a cluster (H07): a key is an optional DNS-subdomain prefix and `/`,
//!   then a name of at most 63 characters (`[A-Za-z0-9._-]`, starting and ending with a letter or
//!   digit); a value is empty or a name. A server has at most [`MAX_LABELS`].
//! - **System labels** under the reserved prefix `ever.` are set by Ever One, never by a person:
//!   `ever.arch`, `ever.provider`, `ever.region`, and `ever.role=builder` for a server whose
//!   roles include `build` (H11's builder selector).
//! - **Roles** are `run` (the default) and `build`.
//! - **Selectors** are comma-separated requirements: `key=value` (or `==`), `key!=value`, `key`
//!   (the label exists) and `!key` (it does not). An empty selector matches everything.

use std::collections::BTreeMap;

use serde_json::Value;

/// The most labels a person may set on a server.
pub(crate) const MAX_LABELS: usize = 64;
/// The prefix of the labels Ever One sets.
pub(crate) const SYSTEM_PREFIX: &str = "ever.";
/// The roles a server may have.
pub(crate) const ROLES: [&str; 2] = ["run", "build"];

fn name_ok(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn prefix_ok(prefix: &str) -> bool {
    prefix.len() <= 253
        && prefix.split('.').all(|part| {
            let b = part.as_bytes();
            !b.is_empty()
                && b.len() <= 63
                && b[0].is_ascii_alphanumeric()
                && b[b.len() - 1].is_ascii_alphanumeric()
                && b.iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        })
}

/// Whether `key` is a label key.
#[must_use]
pub(crate) fn key_ok(key: &str) -> bool {
    match key.split_once('/') {
        Some((prefix, name)) => prefix_ok(prefix) && name_ok(name),
        None => name_ok(key),
    }
}

/// Whether `value` is a label value.
#[must_use]
pub(crate) fn value_ok(value: &str) -> bool {
    value.is_empty() || name_ok(value)
}

/// Whether `key` is Ever One's to set.
#[must_use]
pub(crate) fn is_system(key: &str) -> bool {
    key.starts_with(SYSTEM_PREFIX)
}

/// Applies a person's change to `labels`: a string sets a label, `null` removes it, a key the
/// change does not name is left as it was.
///
/// # Errors
/// The first key or value that is not one, a system key, or too many labels.
pub(crate) fn apply(
    labels: &BTreeMap<String, String>,
    change: &serde_json::Map<String, Value>,
) -> Result<BTreeMap<String, String>, String> {
    let mut next = labels.clone();
    for (key, value) in change {
        if is_system(key) {
            return Err(format!("`{key}`: labels under `ever.` are set by Ever One"));
        }
        if !key_ok(key) {
            return Err(format!(
                "`{key}` is not a label key (an optional DNS prefix and `/`, then up to 63 of \
                 `A-Za-z0-9._-`, starting and ending with a letter or digit)"
            ));
        }
        match value {
            Value::Null => {
                next.remove(key);
            }
            Value::String(v) if value_ok(v) => {
                next.insert(key.clone(), v.clone());
            }
            Value::String(v) => {
                return Err(format!(
                    "`{key}={v}`: a label value is empty or up to 63 of `A-Za-z0-9._-`"
                ));
            }
            _ => {
                return Err(format!(
                    "`{key}`: a label value is a string, or null to remove it"
                ));
            }
        }
    }
    if next.len() > MAX_LABELS {
        return Err(format!("a server carries at most {MAX_LABELS} labels"));
    }
    Ok(next)
}

/// The labels in a JSON object (strings only).
#[must_use]
pub(crate) fn from_json(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// The labels Ever One sets on a server, from what it knows of it.
#[must_use]
pub(crate) fn system(
    arch: Option<&str>,
    provider: Option<&str>,
    region: Option<&str>,
    roles: &[String],
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut put = |key: &str, value: Option<&str>| {
        if let Some(value) = value.map(str::to_ascii_lowercase).filter(|v| value_ok(v)) {
            out.insert(format!("{SYSTEM_PREFIX}{key}"), value);
        }
    };
    put("arch", arch);
    put("provider", provider);
    put("region", region);
    if roles.iter().any(|r| r == "build") {
        out.insert(format!("{SYSTEM_PREFIX}role"), "builder".to_owned());
    }
    out
}

/// Ever One's labels from a node's cloud metadata (spec 025): `ever.zone` and
/// `ever.instance-type` (the provider and the region come through [`system`]).
#[must_use]
pub(crate) fn cloud(facts: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let cloud = facts.and_then(|f| f.get("cloud"));
    for (key, field) in [("zone", "zone"), ("instance-type", "instance_type")] {
        if let Some(value) = cloud
            .and_then(|c| c.get(field))
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
            .filter(|v| value_ok(v))
        {
            out.insert(format!("{SYSTEM_PREFIX}{key}"), value);
        }
    }
    out
}

/// Checks a list of roles.
///
/// # Errors
/// An unknown role, or none.
pub(crate) fn roles(value: &Value) -> Result<Vec<String>, String> {
    let list = value
        .as_array()
        .ok_or_else(|| "`roles` is a list: `run`, `build`".to_owned())?;
    let mut out = Vec::new();
    for role in list {
        let role = role.as_str().unwrap_or_default();
        if !ROLES.contains(&role) {
            return Err(format!("`{role}` is not a role: `run` or `build`"));
        }
        if !out.iter().any(|r| r == role) {
            out.push(role.to_owned());
        }
    }
    if out.is_empty() {
        return Err("a server has at least one role".into());
    }
    out.sort();
    Ok(out)
}

/// One requirement of a selector.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Requirement {
    Equals(String, String),
    NotEquals(String, String),
    Exists(String),
    Absent(String),
}

/// A parsed selector.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Selector(Vec<Requirement>);

impl Selector {
    /// Parses `tier=prod,zone!=a,gpu,!spot`.
    ///
    /// # Errors
    /// The first requirement that is not one.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let mut out = Vec::new();
        for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let requirement = if let Some((key, value)) = part.split_once("!=") {
                Requirement::NotEquals(key.trim().to_owned(), value.trim().to_owned())
            } else if let Some((key, value)) =
                part.split_once("==").or_else(|| part.split_once('='))
            {
                Requirement::Equals(key.trim().to_owned(), value.trim().to_owned())
            } else if let Some(key) = part.strip_prefix('!') {
                Requirement::Absent(key.trim().to_owned())
            } else {
                Requirement::Exists(part.to_owned())
            };
            let (key, value) = match &requirement {
                Requirement::Equals(k, v) | Requirement::NotEquals(k, v) => (k, Some(v)),
                Requirement::Exists(k) | Requirement::Absent(k) => (k, None),
            };
            if !key_ok(key) || value.is_some_and(|v| !value_ok(v)) {
                return Err(format!("`{part}` is not a selector requirement"));
            }
            out.push(requirement);
        }
        Ok(Self(out))
    }

    /// Whether `labels` meet every requirement.
    #[must_use]
    /// The labels a node needs to be selected by its `key=value` and `key` requirements (`key`
    /// as an empty value); the `!=` and `!key` ones hold by a label's absence.
    pub(crate) fn required(&self) -> Vec<(String, String)> {
        self.0
            .iter()
            .filter_map(|r| match r {
                Requirement::Equals(k, v) => Some((k.clone(), v.clone())),
                Requirement::Exists(k) => Some((k.clone(), String::new())),
                Requirement::NotEquals(..) | Requirement::Absent(_) => None,
            })
            .collect()
    }

    pub(crate) fn matches(&self, labels: &BTreeMap<String, String>) -> bool {
        self.0.iter().all(|r| match r {
            Requirement::Equals(k, v) => labels.get(k) == Some(v),
            Requirement::NotEquals(k, v) => labels.get(k) != Some(v),
            Requirement::Exists(k) => labels.contains_key(k),
            Requirement::Absent(k) => !labels.contains_key(k),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{Selector, apply, key_ok, roles, system, value_ok};

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn keys_and_values_follow_the_kubernetes_syntax() {
        for good in ["tier", "zone-a", "example.com/team", "a.b_c-d", "x"] {
            assert!(key_ok(good), "{good}");
        }
        for bad in [
            "",
            "-tier",
            "tier-",
            "Example.com/team",
            "a/b/c",
            "has space",
            &"x".repeat(64),
        ] {
            assert!(!key_ok(bad), "{bad}");
        }
        assert!(value_ok("") && value_ok("prod") && value_ok("v1.2"));
        assert!(!value_ok("pro d") && !value_ok("-prod") && !value_ok("$(id)"));
    }

    #[test]
    fn a_change_sets_removes_and_leaves_and_ever_keys_are_refused() {
        let before = map(&[("tier", "prod"), ("zone", "a")]);
        let change = json!({ "tier": "test", "zone": null, "team": "web" });
        let after = apply(&before, change.as_object().unwrap()).unwrap();
        assert_eq!(after, map(&[("team", "web"), ("tier", "test")]));
        // A key the change does not name is left as it was ("leave" ≠ "clear").
        let after = apply(&before, json!({ "team": "web" }).as_object().unwrap()).unwrap();
        assert_eq!(after.get("zone").map(String::as_str), Some("a"));
        assert!(apply(&before, json!({ "ever.region": "x" }).as_object().unwrap()).is_err());
        assert!(apply(&before, json!({ "tier": 3 }).as_object().unwrap()).is_err());
        let many: serde_json::Map<String, serde_json::Value> =
            (0..65).map(|i| (format!("k{i}"), json!("v"))).collect();
        assert!(apply(&BTreeMap::new(), &many).is_err());
    }

    #[test]
    fn selectors_match_like_kubernetes_equality_selectors() {
        let labels = map(&[("tier", "prod"), ("zone", "a"), ("ever.role", "builder")]);
        for (selector, matches) in [
            ("", true),
            ("tier=prod", true),
            ("tier==prod,zone=a", true),
            ("tier=test", false),
            ("zone!=b", true),
            ("zone!=a", false),
            ("gpu!=yes", true),
            ("ever.role", true),
            ("!spot", true),
            ("!zone", false),
            ("tier=prod, zone = a", true),
        ] {
            assert_eq!(
                Selector::parse(selector).unwrap().matches(&labels),
                matches,
                "{selector}"
            );
        }
        for bad in ["tier=pr od", "=prod", "!", "a/b/c=x"] {
            assert!(Selector::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn system_labels_and_roles() {
        let labels = system(
            Some("aarch64"),
            Some("Acme"),
            Some("eu-1"),
            &["build".into()],
        );
        assert_eq!(
            labels,
            map(&[
                ("ever.arch", "aarch64"),
                ("ever.provider", "acme"),
                ("ever.region", "eu-1"),
                ("ever.role", "builder"),
            ])
        );
        assert!(system(None, None, None, &["run".into()]).is_empty());
        assert_eq!(
            roles(&json!(["build", "run", "run"])).unwrap(),
            ["build", "run"]
        );
        assert!(roles(&json!([])).is_err());
        assert!(roles(&json!(["admin"])).is_err());
    }
}
