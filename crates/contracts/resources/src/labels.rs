//! `key=value` labels on projects, environments and resources (spec 022 / H01 decision 26, spec
//! H23 decision 7). The console calls them tags (Q-H01-7).
//!
//! - keys match `^[a-z][a-z0-9_.-]{0,62}$`; values are at most 63 characters with no control
//!   characters; at most [`MAX_LABELS`] per object;
//! - `ever.*` keys are system-set: a person's write that sets, changes or removes one is refused;
//! - one label set serves console grouping and filters, deploy-by-label fan-out and access
//!   conditions. Labels are part of the envelope, never of the workload, so relabelling never
//!   creates a release.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// A label set.
pub type Labels = BTreeMap<String, String>;

/// At most this many labels per object.
pub const MAX_LABELS: usize = 32;

/// The prefix of the system-set keys.
pub const SYSTEM_PREFIX: &str = "ever.";

/// The system label a resource of a kind managed elsewhere may carry: where what it stands for
/// runs, in words for a person (spec 080 / H59: the place an adopted thing was found at).
pub const RUNS_ON: &str = "ever.runs-on";

/// Whether `key` is a label key: `^[a-z][a-z0-9_.-]{0,62}$`.
#[must_use]
pub fn valid_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    matches!(bytes.first(), Some(b) if b.is_ascii_lowercase())
        && bytes.len() <= 63
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

/// Whether `value` is a label value: at most 63 characters, none of them a control character.
#[must_use]
pub fn valid_value(value: &str) -> bool {
    value.chars().count() <= 63 && !value.chars().any(char::is_control)
}

/// Whether `key` is system-set (`ever.*`).
#[must_use]
pub fn is_system(key: &str) -> bool {
    key.starts_with(SYSTEM_PREFIX)
}

/// Checks a complete label set.
///
/// # Errors
/// What is wrong, for a person.
pub fn check(labels: &Labels) -> Result<(), String> {
    if labels.len() > MAX_LABELS {
        return Err(format!("at most {MAX_LABELS} labels per object"));
    }
    for (key, value) in labels {
        if !valid_key(key) {
            return Err(format!(
                "label key `{key}` must match [a-z][a-z0-9_.-]{{0,62}}"
            ));
        }
        if !valid_value(value) {
            return Err(format!(
                "label `{key}`: a value is at most 63 characters, with no control characters"
            ));
        }
    }
    Ok(())
}

/// Applies a person's change to `current`: the result is `wanted` plus the system keys of
/// `current`, which a person can neither set, change nor remove.
///
/// # Errors
/// A `ever.*` key in `wanted` that differs from `current`, or a set [`check`] refuses.
pub fn apply_user_write(current: &Labels, wanted: &Labels) -> Result<Labels, String> {
    for (key, value) in wanted {
        if is_system(key) && current.get(key) != Some(value) {
            return Err(format!(
                "label `{key}` is set by the platform and cannot be written"
            ));
        }
    }
    let mut next: Labels = wanted.clone();
    for (key, value) in current.iter().filter(|(k, _)| is_system(k)) {
        next.insert(key.clone(), value.clone());
    }
    check(&next)?;
    Ok(next)
}

/// A label set as a JSON object.
#[must_use]
pub fn to_json(labels: &Labels) -> Value {
    Value::Object(
        labels
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(v.as_str())))
            .collect::<Map<String, Value>>(),
    )
}

/// A label set from a JSON object (non-string values are refused).
///
/// # Errors
/// The value is not an object of strings.
pub fn from_json(value: &Value) -> Result<Labels, String> {
    let Some(map) = value.as_object() else {
        return Err("labels are an object of strings".into());
    };
    map.iter()
        .map(|(k, v)| {
            v.as_str()
                .map(|s| (k.clone(), s.to_owned()))
                .ok_or_else(|| format!("label `{k}` is not a string"))
        })
        .collect()
}

/// A label selector: `key=value` terms (all must match) and bare `key` terms (the key exists),
/// comma-separated: `team=web,tier`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selector {
    /// `key=value` terms.
    pub equals: Labels,
    /// Keys that must exist.
    pub exists: Vec<String>,
}

impl Selector {
    /// Parses a selector (empty text: the selector that matches everything).
    ///
    /// # Errors
    /// A term whose key or value is not a label key or value.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut out = Self::default();
        for term in text.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if let Some((key, value)) = term.split_once('=') {
                let (key, value) = (key.trim(), value.trim());
                if !valid_key(key) || !valid_value(value) {
                    return Err(format!("`{term}` is not a label term"));
                }
                out.equals.insert(key.to_owned(), value.to_owned());
            } else {
                if !valid_key(term) {
                    return Err(format!("`{term}` is not a label key"));
                }
                out.exists.push(term.to_owned());
            }
        }
        if out.equals.len() + out.exists.len() > MAX_LABELS {
            return Err(format!("at most {MAX_LABELS} terms"));
        }
        Ok(out)
    }

    /// Whether it matches everything.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.equals.is_empty() && self.exists.is_empty()
    }

    /// Whether `labels` match.
    #[must_use]
    pub fn matches(&self, labels: &Labels) -> bool {
        self.equals.iter().all(|(k, v)| labels.get(k) == Some(v))
            && self.exists.iter().all(|k| labels.contains_key(k))
    }

    /// The containment object for SQL (`labels @> $1`).
    #[must_use]
    pub fn containment(&self) -> Value {
        to_json(&self.equals)
    }
}

#[cfg(test)]
mod tests {
    use super::{Labels, MAX_LABELS, Selector, apply_user_write, check, valid_key, valid_value};

    fn set(pairs: &[(&str, &str)]) -> Labels {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn keys_values_and_counts() {
        assert!(valid_key("team") && valid_key("app.kubernetes_io-x") && valid_key("a"));
        assert!(!valid_key("Team") && !valid_key("1a") && !valid_key("") && !valid_key("a b"));
        assert!(!valid_key(&"a".repeat(64)) && valid_key(&"a".repeat(63)));
        assert!(valid_value("") && valid_value("web frontend") && valid_value(&"é".repeat(63)));
        assert!(!valid_value(&"x".repeat(64)) && !valid_value("a\nb"));
        let full: Labels = (0..MAX_LABELS)
            .map(|i| (format!("k{i}"), "v".into()))
            .collect();
        assert!(check(&full).is_ok(), "the limit itself is allowed");
        let mut over = full;
        over.insert("one-more".into(), "v".into());
        assert!(check(&over).is_err());
    }

    /// A-H01-16: a person cannot set, change or remove a `ever.*` label; other keys are theirs.
    #[test]
    fn system_labels_are_read_only() {
        let current = set(&[("ever.managed-by", "catalog"), ("team", "web")]);
        // Known-good control: changing an ordinary label works and keeps the system one.
        let next = apply_user_write(&current, &set(&[("team", "api")])).unwrap();
        assert_eq!(
            next,
            set(&[("ever.managed-by", "catalog"), ("team", "api")])
        );
        // Repeating a system label unchanged is allowed (a read-modify-write client).
        assert!(apply_user_write(&current, &current).is_ok());
        assert!(apply_user_write(&current, &set(&[("ever.managed-by", "me")])).is_err());
        assert!(apply_user_write(&current, &set(&[("ever.new", "x")])).is_err());
        // Leaving it out does not remove it.
        assert!(
            apply_user_write(&current, &Labels::new())
                .unwrap()
                .contains_key("ever.managed-by")
        );
    }

    #[test]
    fn selectors() {
        let s = Selector::parse("team=web, tier").unwrap();
        assert!(s.matches(&set(&[("team", "web"), ("tier", "1")])));
        assert!(!s.matches(&set(&[("team", "web")])));
        assert!(!s.matches(&set(&[("team", "api"), ("tier", "1")])));
        assert_eq!(s.containment(), serde_json::json!({ "team": "web" }));
        assert!(Selector::parse("").unwrap().is_empty());
        assert!(Selector::parse("Team=web").is_err());
    }
}
