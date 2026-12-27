//! The build block of a resource spec (spec 032 / H11 decisions 7 and 23): how a resource that
//! builds from its source is built. Its schema, `schema/build.schema.json`, is merged into a kind's
//! schema like the `source` block ([`crate::KindRegistration::with_build`]); [`BuildSettings::of`]
//! reads it with every default the spec names.
//!
//! The strategies beyond `dockerfile` (detection, static sites, stacks, buildpacks) joined the
//! schema's `strategy` with the releases that build them.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::schema::{Problem, Schema};

/// The schema's text.
pub const BUILD_SCHEMA: &str = include_str!("../schema/build.schema.json");

/// The field a kind's spec holds the build block in.
pub const FIELD: &str = "build";

/// The Dockerfile a build uses when the block names none.
pub const DEFAULT_DOCKERFILE: &str = "Dockerfile";

/// How long a build may run when the block names nothing (decision 20).
pub const DEFAULT_TIMEOUT_MINUTES: u32 = 30;

/// The longest a build may run (decision 20).
pub const MAX_TIMEOUT_MINUTES: u32 = 120;

/// The platform a build makes when neither the block nor the placement names one.
pub const DEFAULT_PLATFORM: &str = "linux/amd64";

/// Adds the `build` field (and the schema's definitions) to a kind's schema.
///
/// # Errors
/// A kind schema that is not an object, already declares `build`, or defines one of the build
/// schema's `$defs` names itself.
pub fn compose(kind_schema: &mut Value) -> Result<(), String> {
    crate::source::compose_block(
        kind_schema,
        BUILD_SCHEMA,
        FIELD,
        "How the resource is built from its source (spec H11).",
        "#/$defs/build",
    )
}

fn compiled() -> Option<&'static Schema> {
    static SCHEMA: OnceLock<Option<Schema>> = OnceLock::new();
    SCHEMA
        .get_or_init(|| {
            serde_json::from_str(BUILD_SCHEMA)
                .ok()
                .and_then(|root| Schema::compile(root).ok())
        })
        .as_ref()
}

/// Every problem a build block has on its own (empty when it is valid). SSH agent forwarding
/// and extra hosts are refused in words of their own (decision 7, A-H11-16).
#[must_use]
pub fn validate(block: &Value) -> Vec<Problem> {
    let mut problems = Vec::new();
    if block.get("ssh").is_some_and(|v| v != &Value::Bool(false)) {
        problems.push(Problem::new(
            "/ssh",
            "SSH agent forwarding is never offered to a build: `ssh` can only be false; pass a private key as a build secret instead",
        ));
    }
    for field in ["extra_hosts", "add_hosts"] {
        if block.get(field).is_some() {
            problems.push(Problem::new(
                format!("/{field}"),
                "extra hosts are refused: a build reaches other hosts by their DNS names",
            ));
        }
    }
    let ours: Vec<String> = problems.iter().map(|p| p.pointer.clone()).collect();
    match compiled() {
        Some(schema) => problems.extend(schema.validate(block).into_iter().filter(|p| {
            !ours
                .iter()
                .any(|o| p.pointer == *o || p.message.contains(&o[1..]))
        })),
        None => problems.push(Problem::new("", "the build schema does not compile")),
    }
    problems
}

/// How build secrets reach the Dockerfile (decision 7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretsMode {
    /// Mounted where the Dockerfile asks for them (`RUN --mount=type=secret`).
    #[default]
    Mount,
    /// Every `RUN` gets them as environment variables.
    Rewrite,
}

/// A resource's build settings, with the spec's defaults filled in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSettings {
    /// The strategy (`dockerfile`).
    pub strategy: String,
    /// The Dockerfile, relative to the source's root directory.
    pub dockerfile_path: String,
    /// The context, relative to the source's root directory (`""` = the root directory).
    pub context: String,
    /// The stage to build, when one is named.
    pub target: Option<String>,
    /// Plain build arguments.
    pub build_args: BTreeMap<String, String>,
    /// How secrets reach the Dockerfile.
    pub secrets_mode: SecretsMode,
    /// The platforms the block names; empty: the placement's architectures decide.
    pub platforms: Vec<String>,
    /// How long the build may run, in minutes.
    pub timeout_minutes: u32,
    /// `detect`: commands in place of the detected ones.
    pub commands: Commands,
    /// `static`: the directory the build leaves its files in (the detected one when `None`).
    pub output_dir: Option<String>,
    /// `static`: a missing path answers `index.html` (the framework decides when `None`).
    pub spa: Option<bool>,
    /// `stack`: the Compose file, relative to the source's root directory (the first of
    /// `compose.yaml`, `compose.yml`, `docker-compose.yaml`, `docker-compose.yml` there when
    /// `None`).
    pub compose_file: Option<String>,
    /// `buildpacks`: the Cloud Native Buildpacks builder image, pinned by digest (One's default
    /// builder when `None`).
    pub builder: Option<String>,
}

/// Commands a `detect` build uses in place of the detected ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commands {
    /// The install command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    /// The build command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// The start command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
}

impl Default for BuildSettings {
    fn default() -> Self {
        Self {
            strategy: "dockerfile".into(),
            dockerfile_path: DEFAULT_DOCKERFILE.into(),
            context: String::new(),
            target: None,
            build_args: BTreeMap::new(),
            secrets_mode: SecretsMode::Mount,
            platforms: Vec::new(),
            timeout_minutes: DEFAULT_TIMEOUT_MINUTES,
            commands: Commands::default(),
            output_dir: None,
            spa: None,
            compose_file: None,
            builder: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Block {
    #[serde(default)]
    strategy: Option<String>,
    #[serde(default)]
    dockerfile_path: Option<String>,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    build_args: BTreeMap<String, String>,
    #[serde(default)]
    secrets_mode: SecretsMode,
    #[serde(default)]
    platforms: Vec<String>,
    #[serde(default)]
    timeout_minutes: Option<u32>,
    #[serde(default)]
    install_command: Option<String>,
    #[serde(default)]
    build_command: Option<String>,
    #[serde(default)]
    start_command: Option<String>,
    #[serde(default)]
    output_dir: Option<String>,
    #[serde(default)]
    spa: Option<bool>,
    #[serde(default)]
    compose_file: Option<String>,
    #[serde(default)]
    builder: Option<String>,
    /// Only `false` (the schema refuses the rest).
    #[serde(default)]
    #[allow(
        dead_code,
        reason = "read to be refused when it is true; nothing uses false"
    )]
    ssh: Option<bool>,
}

impl BuildSettings {
    /// The settings of a resource's spec (its `build` field; the defaults without one).
    ///
    /// # Errors
    /// A block the schema refuses, in words for a person.
    pub fn of(spec: &Value) -> Result<Self, String> {
        let Some(block) = spec.get(FIELD).filter(|b| !b.is_null()) else {
            return Ok(Self::default());
        };
        if let Some(problem) = validate(block).into_iter().next() {
            return Err(format!("build: {problem}"));
        }
        let b: Block = serde_json::from_value(block.clone()).map_err(|e| format!("build: {e}"))?;
        let defaults = Self::default();
        Ok(Self {
            strategy: b.strategy.unwrap_or(defaults.strategy),
            dockerfile_path: b.dockerfile_path.unwrap_or(defaults.dockerfile_path),
            context: b.context.unwrap_or_default(),
            target: b.target,
            build_args: b.build_args,
            secrets_mode: b.secrets_mode,
            platforms: b.platforms,
            timeout_minutes: b
                .timeout_minutes
                .unwrap_or(DEFAULT_TIMEOUT_MINUTES)
                .clamp(1, MAX_TIMEOUT_MINUTES),
            commands: Commands {
                install: b.install_command,
                build: b.build_command,
                start: b.start_command,
            },
            output_dir: b.output_dir,
            spa: b.spa,
            compose_file: b.compose_file,
            builder: b.builder,
        })
    }

    /// The platforms to build: the block's, else one per architecture of the placement
    /// (`amd64`, `arm64`), else [`DEFAULT_PLATFORM`].
    #[must_use]
    pub fn platforms_for(&self, placement_arch: &[String]) -> Vec<String> {
        if !self.platforms.is_empty() {
            return self.platforms.clone();
        }
        let mut out: Vec<String> = placement_arch
            .iter()
            .filter(|a| matches!(a.as_str(), "amd64" | "arm64"))
            .map(|a| format!("linux/{a}"))
            .collect();
        out.sort();
        out.dedup();
        if out.is_empty() {
            out.push(DEFAULT_PLATFORM.into());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{BuildSettings, SecretsMode, validate};

    #[test]
    fn no_block_means_the_defaults() {
        let s = BuildSettings::of(&json!({ "source": { "kind": "none" } })).unwrap();
        assert_eq!(s, BuildSettings::default());
        assert_eq!(s.dockerfile_path, "Dockerfile");
        assert_eq!(s.platforms_for(&[]), ["linux/amd64"]);
        assert_eq!(
            s.platforms_for(&["arm64".into(), "amd64".into(), "arm64".into()]),
            ["linux/amd64", "linux/arm64"]
        );
    }

    #[test]
    fn a_block_is_read_and_its_mistakes_are_named() {
        let s = BuildSettings::of(&json!({ "build": {
            "dockerfile_path": "docker/web.Dockerfile", "context": "web", "target": "runtime",
            "build_args": { "NODE_ENV": "production" }, "secrets_mode": "rewrite",
            "platforms": ["linux/arm64"], "timeout_minutes": 45
        } }))
        .unwrap();
        assert_eq!(s.timeout_minutes, 45);
        let d = BuildSettings::of(&json!({ "build": {
            "strategy": "detect", "start_command": "node server.js"
        } }))
        .unwrap();
        assert_eq!(d.strategy, "detect");
        assert_eq!(d.commands.start.as_deref(), Some("node server.js"));
        assert_eq!(s.target.as_deref(), Some("runtime"));
        assert_eq!(s.secrets_mode, SecretsMode::Rewrite);
        assert_eq!(s.platforms_for(&["amd64".into()]), ["linux/arm64"]);
        let b = BuildSettings::of(&json!({ "build": {
            "strategy": "buildpacks",
            "builder": format!("docker.io/paketobuildpacks/builder-jammy-full@sha256:{}", "a".repeat(64))
        } }))
        .unwrap();
        assert_eq!(b.strategy, "buildpacks");
        assert!(b.builder.is_some_and(|i| i.ends_with(&"a".repeat(64))));
        for bad in [
            json!({ "strategy": "buildpacks", "builder": "paketobuildpacks/builder-jammy-base:latest" }),
            json!({ "strategy": "cnb" }),
            json!({ "start_command": "npm start\nRUN x" }),
            json!({ "platforms": ["windows/amd64"] }),
            json!({ "build_args": { "1BAD": "x" } }),
            json!({ "cache": true }),
            json!({ "timeout_minutes": 121 }),
        ] {
            assert!(!validate(&bad).is_empty(), "{bad}");
            assert!(BuildSettings::of(&json!({ "build": bad })).is_err());
        }
    }

    #[test]
    fn ssh_forwarding_and_extra_hosts_are_refused_in_words() {
        assert!(BuildSettings::of(&json!({ "build": { "ssh": false } })).is_ok());
        let ssh = validate(&json!({ "ssh": true }));
        assert_eq!(ssh.len(), 1, "{ssh:?}");
        assert_eq!(ssh[0].pointer, "/ssh");
        assert!(
            ssh[0]
                .message
                .contains("SSH agent forwarding is never offered")
        );
        let hosts = validate(&json!({ "extra_hosts": ["db:10.0.0.5"] }));
        assert_eq!(hosts.len(), 1, "{hosts:?}");
        assert!(hosts[0].message.contains("extra hosts are refused"));
        let err = BuildSettings::of(&json!({ "build": { "ssh": true } })).unwrap_err();
        assert!(err.contains("SSH agent forwarding"), "{err}");
    }

    #[test]
    fn a_static_block_names_its_output_and_fallback() {
        let s = BuildSettings::of(&json!({ "build": {
            "strategy": "static", "output_dir": "dist", "spa": true, "build_command": "vite build"
        } }))
        .unwrap();
        assert_eq!(s.strategy, "static");
        assert_eq!(s.output_dir.as_deref(), Some("dist"));
        assert_eq!(s.spa, Some(true));
        assert!(
            BuildSettings::of(
                &json!({ "build": { "strategy": "static", "output_dir": "../up dir" } })
            )
            .is_err()
        );
    }
}
