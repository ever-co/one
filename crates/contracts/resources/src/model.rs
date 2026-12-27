//! The resource model's shared vocabulary (spec 022 / H01 §3.2–3.3): environment kinds and names,
//! resource names, placements, phases and conditions. The `resources` plugin stores them; other
//! plugins and later specs read them through this crate.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The three environments every project has (Zero's built-ins, decision 4).
pub const BUILT_IN_ENVIRONMENTS: [&str; 3] = ["production", "preview", "development"];

/// What an environment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentKind {
    /// `production` (protected by default).
    Production,
    /// `preview`: one environment, many refs (decision 6).
    Preview,
    /// `development`.
    Development,
    /// Any other name (`staging`, `qa`).
    Custom,
}

impl EnvironmentKind {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Preview => "preview",
            Self::Development => "development",
            Self::Custom => "custom",
        }
    }

    /// Parses the wire name.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "production" => Some(Self::Production),
            "preview" => Some(Self::Preview),
            "development" => Some(Self::Development),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    /// The kind of the environment called `name`: a built-in name is its own kind.
    #[must_use]
    pub fn of_name(name: &str) -> Self {
        match name {
            "production" => Self::Production,
            "preview" => Self::Preview,
            "development" => Self::Development,
            _ => Self::Custom,
        }
    }
}

/// Whether `name` is a custom environment name: `^[a-z][a-z0-9-]{0,30}$`, not a built-in name
/// and not `branches` (which `ever.yml` reserves).
#[must_use]
pub fn valid_custom_environment(name: &str) -> bool {
    let bytes = name.as_bytes();
    matches!(bytes.first(), Some(b) if b.is_ascii_lowercase())
        && bytes.len() <= 31
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && !BUILT_IN_ENVIRONMENTS.contains(&name)
        && name != "branches"
}

/// Whether `name` is a resource name: `^[a-z][a-z0-9-]{0,40}$` (decision 7).
#[must_use]
pub fn valid_resource_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    matches!(bytes.first(), Some(b) if b.is_ascii_lowercase())
        && bytes.len() <= 41
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Where a resource runs (decision 9; spec H03 defines targets and validates placements).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementSpec {
    /// The target's id.
    pub target: String,
    /// A pool of the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// Constraints the target's scheduler honours (spec H03, H26).
    #[serde(default, skip_serializing_if = "is_empty_object")]
    pub constraints: Value,
}

fn is_empty_object(value: &Value) -> bool {
    value.is_null() || value.as_object().is_some_and(serde_json::Map::is_empty)
}

impl PlacementSpec {
    /// Reads a placement document, checking its shape.
    ///
    /// # Errors
    /// What is wrong with it.
    pub fn parse(value: &Value) -> Result<Self, String> {
        let spec: Self = serde_json::from_value(value.clone())
            .map_err(|e| format!("a placement is {{ target, pool?, constraints? }}: {e}"))?;
        if spec.target.trim().is_empty() || spec.target.len() > 120 {
            return Err("a placement names a target".into());
        }
        if !(spec.constraints.is_null() || spec.constraints.is_object()) {
            return Err("placement constraints are an object".into());
        }
        Ok(spec)
    }
}

/// A resource's phase (decision 10). Only programs write it, from target reports; the platform
/// never invents one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// No target can run it yet.
    PendingTarget,
    /// Placed; waiting to be applied.
    Pending,
    /// Being applied.
    Deploying,
    /// Running as desired.
    Running,
    /// Running, not as desired.
    Degraded,
    /// Not running because something failed.
    Failed,
    /// Stopped on purpose.
    Stopped,
    /// Being removed.
    Deleting,
}

impl Phase {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PendingTarget => "pending-target",
            Self::Pending => "pending",
            Self::Deploying => "deploying",
            Self::Running => "running",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Deleting => "deleting",
        }
    }
}

/// One condition of a resource's status (`type`, `status`, `reason`, `message`, `since`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    /// What the condition is about (`Ready`, `Placed`).
    #[serde(rename = "type")]
    pub kind: String,
    /// `true`, `false` or `unknown`.
    pub status: String,
    /// A machine-readable reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// For a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// RFC 3339 time it last changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

/// A resource's observed status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// The phase.
    pub phase: Phase,
    /// Conditions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
}

impl Status {
    /// A new resource's status: no target has it yet.
    #[must_use]
    pub const fn pending_target() -> Self {
        Self {
            phase: Phase::PendingTarget,
            conditions: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        EnvironmentKind, Phase, PlacementSpec, Status, valid_custom_environment,
        valid_resource_name,
    };

    /// A-H01-2's name rule (decision 4).
    #[test]
    fn custom_environment_names() {
        for good in [
            "staging",
            "qa",
            "qa-2",
            "a",
            &format!("a{}", "b".repeat(30)),
        ] {
            assert!(valid_custom_environment(good), "{good}");
        }
        for bad in [
            "production",
            "preview",
            "development",
            "branches",
            "Staging",
            "1qa",
            "-qa",
            "",
            &format!("a{}", "b".repeat(31)),
            "qa_2",
        ] {
            assert!(!valid_custom_environment(bad), "{bad}");
        }
        assert_eq!(EnvironmentKind::of_name("staging"), EnvironmentKind::Custom);
        assert_eq!(
            EnvironmentKind::of_name("preview"),
            EnvironmentKind::Preview
        );
    }

    #[test]
    fn resource_names() {
        assert!(valid_resource_name("web") && valid_resource_name(&format!("a{}", "b".repeat(40))));
        assert!(!valid_resource_name(&format!("a{}", "b".repeat(41))));
        assert!(
            !valid_resource_name("Web") && !valid_resource_name("9") && !valid_resource_name("")
        );
    }

    #[test]
    fn placements_and_statuses() {
        let p = PlacementSpec::parse(&json!({ "target": "tgt_1", "pool": "eu" })).unwrap();
        assert_eq!(p.pool.as_deref(), Some("eu"));
        assert!(PlacementSpec::parse(&json!({ "pool": "eu" })).is_err());
        assert!(PlacementSpec::parse(&json!({ "target": "t", "zone": "x" })).is_err());
        assert_eq!(
            serde_json::to_value(Status::pending_target()).unwrap(),
            json!({ "phase": "pending-target" })
        );
        assert_eq!(Phase::PendingTarget.as_str(), "pending-target");
    }
}
