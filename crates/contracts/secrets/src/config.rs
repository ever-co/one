//! Configuration of hosted resources (spec 030 / H09): the expression language variables are
//! written in, the configuration a release pins, and the [`ConfigResolver`] slot every consumer
//! (H01 releases, H10 deployments, H11 builds, H04 leases) resolves through.
//!
//! **Expressions** (decision 9): a value is text with `${{ … }}` references in it.
//!
//! | Reference | Means |
//! |---|---|
//! | `${{ workspace.NAME }}`, `${{ project.NAME }}` | a shared variable (decision 5) |
//! | `${{ environment.NAME }}`, `${{ self.NAME }}` | a variable of the resource's environment, or of the resource itself |
//! | `${{ db.url }}` | an output of resource `db` in the same environment (decision 8) |
//! | `${{ project:acme-shop/api.internal_url }}` | an output of a resource of another project, in the environment of the same name (decision 11) |
//! | `${{ ext:acme-bao/kv/shop/prod#stripe_key }}` | a key in an external secret manager bound to the workspace (decision 19) |
//!
//! [`parse`] is hand-written and linear in the input (no backtracking regex): every byte is looked
//! at a bounded number of times, so a 1 MiB value parses in milliseconds (A-H09-4). Unknown names
//! are never expanded to empty: the resolver refuses them.
//!
//! **What a release pins** (decision 12): plain values as text, secrets as [`SecretPiece`]s
//! (`(backend, address, version)` and the plain text around them), never a secret value. The
//! value is fetched just in time by [`ConfigResolver::materialize`] (the node agent's lease).

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, SlotBinding, WorkspaceId};
use ever_one_deploy_api::workload::{EnvVar, SecretPiece, SecretRef, canonical_json, sha256};
use serde::{Deserialize, Serialize};

use crate::{SecretValue, valid_variable_name};

/// How many references deep a value may go (`A = ${{ self.B }}`, `B = ${{ self.C }}`, …).
pub const MAX_DEPTH: usize = 8;
/// The most variables one scope holds (decision 6).
pub const MAX_VARIABLES_PER_SCOPE: usize = 500;
/// The most variables one process receives (decision 6).
pub const MAX_RESOLVED_VARIABLES: usize = 1_000;
/// The largest environment one process receives, names and values (decision 6).
pub const MAX_RESOLVED_BYTES: usize = 1024 * 1024;

// ── expressions ─────────────────────────────────────────────────────────────

/// The scope a variable reference names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VarScope {
    /// `workspace.NAME`.
    Workspace,
    /// `project.NAME`.
    Project,
    /// `environment.NAME`.
    Environment,
    /// `self.NAME`: the resource's own variables.
    #[serde(rename = "self")]
    Own,
}

impl VarScope {
    /// The word written in an expression.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Project => "project",
            Self::Environment => "environment",
            Self::Own => "self",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        match word {
            "workspace" => Some(Self::Workspace),
            "project" => Some(Self::Project),
            "environment" => Some(Self::Environment),
            "self" => Some(Self::Own),
            _ => None,
        }
    }
}

/// One `${{ … }}` reference.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reference {
    /// A variable: `project.SENTRY_DSN`.
    Variable {
        /// The scope.
        scope: VarScope,
        /// The variable's name.
        name: String,
    },
    /// An output of a resource in the same environment: `db.url`.
    Output {
        /// The resource's name.
        resource: String,
        /// The output's name.
        output: String,
    },
    /// An output of a resource in another project, same environment name:
    /// `project:acme-shop/api.internal_url`.
    ProjectOutput {
        /// The other project's slug.
        project: String,
        /// The resource's name there.
        resource: String,
        /// The output's name.
        output: String,
    },
    /// A key in a bound external secret manager: `ext:acme-bao/kv/shop/prod#stripe_key`.
    External {
        /// The binding's label (or id).
        binding: String,
        /// The path inside the secret manager (may be empty).
        path: String,
        /// The key.
        key: String,
    },
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Variable { scope, name } => write!(f, "{}.{name}", scope.as_str()),
            Self::Output { resource, output } => write!(f, "{resource}.{output}"),
            Self::ProjectOutput {
                project,
                resource,
                output,
            } => write!(f, "project:{project}/{resource}.{output}"),
            Self::External { binding, path, key } => write!(f, "ext:{binding}/{path}#{key}"),
        }
    }
}

/// A piece of a parsed value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    /// Text, taken as written.
    Text(String),
    /// A reference.
    Ref(Reference),
}

/// A parsed value: text and references, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Template {
    segments: Vec<Segment>,
}

impl Template {
    /// A value taken as written (a `literal` variable: `${{ }}` stays text).
    #[must_use]
    pub fn literal(text: &str) -> Self {
        Self {
            segments: if text.is_empty() {
                Vec::new()
            } else {
                vec![Segment::Text(text.to_owned())]
            },
        }
    }

    /// The pieces, in order.
    #[must_use]
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    /// Every reference, in order of appearance.
    pub fn references(&self) -> impl Iterator<Item = &Reference> {
        self.segments.iter().filter_map(|s| match s {
            Segment::Ref(r) => Some(r),
            Segment::Text(_) => None,
        })
    }

    /// Whether the value holds no reference.
    #[must_use]
    pub fn is_text(&self) -> bool {
        self.references().next().is_none()
    }
}

/// Why a value did not parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("at byte {offset}: {message}")]
pub struct ParseError {
    /// Where the bad reference starts.
    pub offset: usize,
    /// What is wrong.
    pub message: String,
}

/// Parses a value written with `${{ … }}` references (see the module documentation).
///
/// # Errors
/// An unclosed `${{`, or a reference that names nothing this language knows.
pub fn parse(text: &str) -> Result<Template, ParseError> {
    let mut segments = Vec::new();
    let mut pending = String::new();
    let mut at = 0;
    while let Some(found) = text[at..].find("${{") {
        let open = at + found;
        pending.push_str(&text[at..open]);
        let inner_start = open + 3;
        let Some(len) = text[inner_start..].find("}}") else {
            return Err(ParseError {
                offset: open,
                message: "`${{` without a closing `}}`".into(),
            });
        };
        let inner = &text[inner_start..inner_start + len];
        let reference = parse_reference(inner.trim()).map_err(|message| ParseError {
            offset: open,
            message,
        })?;
        if !pending.is_empty() {
            segments.push(Segment::Text(std::mem::take(&mut pending)));
        }
        segments.push(Segment::Ref(reference));
        at = inner_start + len + 2;
    }
    pending.push_str(&text[at..]);
    if !pending.is_empty() {
        segments.push(Segment::Text(pending));
    }
    Ok(Template { segments })
}

fn resource_name(name: &str) -> bool {
    ever_one_deploy_api::workload::valid_name(name)
}

fn output_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    matches!(bytes.first(), Some(b) if b.is_ascii_lowercase())
        && bytes.len() <= 41
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// Whether `name` can label an external binding (`ext:<name>/…`): letters, digits, `-` and `_`,
/// at most 64.
#[must_use]
pub fn valid_binding_name(name: &str) -> bool {
    binding_name(name)
}

/// Whether `path` and `key` can address a key of an external secret manager
/// (`ext:binding/<path>#<key>`).
#[must_use]
pub fn valid_external_address(path: &str, key: &str) -> bool {
    external_path(path) && external_key(key)
}

fn binding_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn external_path(path: &str) -> bool {
    path.len() <= 512
        && !path.starts_with('/')
        && path.split('/').all(|seg| seg != ".." && seg != ".")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

fn external_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 256
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn parse_output(text: &str, whole: &str) -> Result<(String, String), String> {
    let Some((resource, output)) = text.split_once('.') else {
        return Err(format!(
            "`{whole}` is not a reference (scope.NAME, resource.output, project:slug/resource.output or ext:binding/path#key)"
        ));
    };
    if !resource_name(resource) {
        return Err(format!("`{resource}` is not a resource name in `{whole}`"));
    }
    if !output_name(output) {
        return Err(format!("`{output}` is not an output name in `{whole}`"));
    }
    Ok((resource.to_owned(), output.to_owned()))
}

fn parse_reference(inner: &str) -> Result<Reference, String> {
    if inner.is_empty() {
        return Err("an empty `${{ }}`".into());
    }
    if let Some(rest) = inner.strip_prefix("ext:") {
        let (location, key) = rest
            .rsplit_once('#')
            .ok_or_else(|| format!("`{inner}` needs `#key` after the path"))?;
        let (binding, path) = location.split_once('/').unwrap_or((location, ""));
        if !binding_name(binding) {
            return Err(format!("`{binding}` is not a binding name in `{inner}`"));
        }
        if !external_path(path) {
            return Err(format!("`{path}` is not a path in `{inner}`"));
        }
        if !external_key(key) {
            return Err(format!("`{key}` is not a key in `{inner}`"));
        }
        return Ok(Reference::External {
            binding: binding.to_owned(),
            path: path.to_owned(),
            key: key.to_owned(),
        });
    }
    if let Some(rest) = inner.strip_prefix("project:") {
        let (project, target) = rest
            .split_once('/')
            .ok_or_else(|| format!("`{inner}` needs `/resource.output` after the project"))?;
        if !ever_one_project_registry_api::valid_slug(project) {
            return Err(format!("`{project}` is not a project slug in `{inner}`"));
        }
        let (resource, output) = parse_output(target, inner)?;
        return Ok(Reference::ProjectOutput {
            project: project.to_owned(),
            resource,
            output,
        });
    }
    if let Some((head, tail)) = inner.split_once('.')
        && let Some(scope) = VarScope::parse(head)
    {
        if !valid_variable_name(tail) {
            return Err(format!("`{tail}` is not a variable name in `{inner}`"));
        }
        return Ok(Reference::Variable {
            scope,
            name: tail.to_owned(),
        });
    }
    let (resource, output) = parse_output(inner, inner)?;
    Ok(Reference::Output { resource, output })
}

// ── variables ───────────────────────────────────────────────────────────────

/// What a variable holds (decision 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VariableKind {
    /// A value anyone with `secrets:read` may read.
    Plain,
    /// A write-only value kept in a secrets backend.
    Secret,
    /// An expression of references (secret when any part is).
    Reference,
    /// A value made once by a generator, kept as a secret.
    Generated,
    /// A key in a bound external secret manager.
    External,
    /// A file mounted into the process (plain or secret content).
    File,
}

impl VariableKind {
    /// The stored word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Secret => "secret",
            Self::Reference => "reference",
            Self::Generated => "generated",
            Self::External => "external",
            Self::File => "file",
        }
    }

    /// Parses the stored word.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "plain" => Self::Plain,
            "secret" => Self::Secret,
            "reference" => Self::Reference,
            "generated" => Self::Generated,
            "external" => Self::External,
            "file" => Self::File,
            _ => return None,
        })
    }
}

/// When a variable is delivered (decision 7, 15).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VariablePhase {
    /// To running processes (the default).
    #[default]
    Runtime,
    /// To builds only (plain values as build arguments, secrets as build secrets).
    Build,
    /// To both.
    Both,
}

impl VariablePhase {
    /// The stored word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Runtime => "runtime",
            Self::Build => "build",
            Self::Both => "both",
        }
    }

    /// Parses the stored word.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "runtime" => Self::Runtime,
            "build" => Self::Build,
            "both" => Self::Both,
            _ => return None,
        })
    }

    /// Whether a variable of this phase is delivered in `phase`.
    #[must_use]
    pub const fn reaches(self, phase: Phase) -> bool {
        matches!(
            (self, phase),
            (Self::Both, _) | (Self::Runtime, Phase::Runtime) | (Self::Build, Phase::Build)
        )
    }
}

/// What a resolution is for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// A running process (a release).
    #[default]
    Runtime,
    /// A build (spec H11).
    Build,
}

/// The scope a variable belongs to (decision 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Every project of the workspace (optionally one environment name).
    Workspace,
    /// One project (optionally one environment name).
    Project,
    /// One environment of one project.
    Environment,
    /// One resource.
    Resource,
}

impl Scope {
    /// The stored word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Project => "project",
            Self::Environment => "environment",
            Self::Resource => "resource",
        }
    }

    /// Parses the stored word.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "workspace" => Self::Workspace,
            "project" => Self::Project,
            "environment" => Self::Environment,
            "resource" => Self::Resource,
            _ => return None,
        })
    }
}

// ── what a resolution produces ──────────────────────────────────────────────

/// Where a resolved value came from (the console's source chip, decision 28).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// `resource`, `environment`, `project`, `workspace`, `predefined` or `zero` (a project or
    /// team secret of an Ever Zero project, decision 2).
    pub scope: String,
    /// The environment name the variable is narrowed to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_name: Option<String>,
    /// The variable's id (`var_…`), absent for predefined values and Zero secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variable_id: Option<String>,
    /// The variable's kind (`plain`, `secret`, `reference`, …), absent for predefined values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<VariableKind>,
    /// The references the value went through, in order (`project.SENTRY_DSN`, `db.url`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<String>,
}

/// One resolved variable: a plain value, or a secret as pinned pieces (never its value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedVar {
    /// The environment variable's name.
    pub name: String,
    /// The value, when it is not secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The pieces of a secret value, when it is secret.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret: Vec<SecretPiece>,
    /// Where it came from.
    pub source: Source,
}

impl ResolvedVar {
    /// Whether the value is secret.
    #[must_use]
    pub fn is_secret(&self) -> bool {
        !self.secret.is_empty()
    }

    /// The workload's form of the variable (H01 decision 14): a value, or a pinned secret
    /// reference.
    #[must_use]
    pub fn to_env_var(&self) -> EnvVar {
        if self.secret.is_empty() {
            EnvVar {
                name: self.name.clone(),
                value: Some(self.value.clone().unwrap_or_default()),
                secret_ref: None,
                resource_ref: None,
            }
        } else {
            EnvVar {
                name: self.name.clone(),
                value: None,
                secret_ref: Some(SecretRef {
                    name: self.name.clone(),
                    pinned: self.secret.clone(),
                }),
                resource_ref: None,
            }
        }
    }
}

/// A file a process receives (decision 17).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedFile {
    /// The variable's name.
    pub name: String,
    /// Where the file is mounted (absolute).
    pub mount_path: String,
    /// The file's mode (`0o444` by default).
    pub mode: u32,
    /// Owner, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// Group, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// The content, when it is not secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// The pieces of secret content (mounted from tmpfs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret: Vec<SecretPiece>,
    /// Where it came from.
    pub source: Source,
}

impl ResolvedFile {
    /// Whether the content is secret.
    #[must_use]
    pub fn is_secret(&self) -> bool {
        !self.secret.is_empty()
    }

    /// The workload's form of the file: its content, or a pinned secret reference.
    #[must_use]
    pub fn to_file_mount(&self) -> ever_one_deploy_api::workload::FileMount {
        let secret = self.is_secret();
        ever_one_deploy_api::workload::FileMount {
            mount_path: self.mount_path.clone(),
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
            content: (!secret).then(|| self.content.clone().unwrap_or_default()),
            secret_ref: secret.then(|| SecretRef {
                name: self.name.clone(),
                pinned: self.secret.clone(),
            }),
            certificate: None,
        }
    }
}

/// A resource's configuration for one phase (decision 12): names, plain values, secret
/// references; never a secret value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedConfig {
    /// The environment, sorted by name.
    pub env: Vec<ResolvedVar>,
    /// The files, sorted by mount path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<ResolvedFile>,
    /// [`config_hash`] of the user's configuration (predefined values excluded: they follow
    /// from the resource and the release, which the workload hash already covers).
    pub config_hash: String,
}

impl ResolvedConfig {
    /// The workload's environment for these variables.
    #[must_use]
    pub fn env_vars(&self) -> Vec<EnvVar> {
        self.env.iter().map(ResolvedVar::to_env_var).collect()
    }

    /// The workload's files for this configuration.
    #[must_use]
    pub fn file_mounts(&self) -> Vec<ever_one_deploy_api::workload::FileMount> {
        self.files.iter().map(ResolvedFile::to_file_mount).collect()
    }

    /// One variable by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&ResolvedVar> {
        self.env.iter().find(|v| v.name == name)
    }

    /// Every secret address the configuration pins (what a lease fetches, what drift checks).
    #[must_use]
    pub fn secret_addresses(&self) -> BTreeSet<&ever_one_deploy_api::workload::SecretAddress> {
        self.env
            .iter()
            .flat_map(|v| v.secret.iter())
            .chain(self.files.iter().flat_map(|f| f.secret.iter()))
            .filter_map(|p| match p {
                SecretPiece::Secret(a) => Some(a),
                SecretPiece::Text(_) => None,
            })
            .collect()
    }
}

/// The secrets a value made of several pieces holds, each on its own and once, in order (none for a
/// value that is one piece: that secret itself). Each is within its backend's limit, where the
/// value holding it may be far longer: a variable that references one, a plain file with `render:
/// true`, up to [`MAX_RESOLVED_BYTES`] (spec 082 / H61).
#[must_use]
pub fn held_secrets(pieces: &[SecretPiece]) -> Vec<&[SecretPiece]> {
    if pieces.len() < 2 {
        return Vec::new();
    }
    let mut seen = BTreeSet::new();
    pieces
        .iter()
        .filter(|piece| matches!(piece, SecretPiece::Secret(_)) && seen.insert(*piece))
        .map(std::slice::from_ref)
        .collect()
}

/// The hash of a configuration (decision 12): SHA-256 of the canonical list of
/// `(name, plain value | secret addresses and versions)` and files, written `sha256:<hex>`.
/// Predefined values are left out (see [`ResolvedConfig::config_hash`]).
#[must_use]
pub fn config_hash(env: &[ResolvedVar], files: &[ResolvedFile]) -> String {
    let env: Vec<serde_json::Value> = env
        .iter()
        .filter(|v| v.source.scope != "predefined")
        .map(|v| serde_json::json!([v.name, v.value, v.secret]))
        .collect();
    let files: Vec<serde_json::Value> = files
        .iter()
        .map(|f| serde_json::json!([f.mount_path, f.mode, f.uid, f.gid, f.content, f.secret]))
        .collect();
    sha256(&canonical_json(
        &serde_json::json!({ "env": env, "files": files }),
    ))
}

// ── the slot ────────────────────────────────────────────────────────────────

/// What only a release knows (decision 13's predefined values).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseContext {
    /// `EVER_ONE_RELEASE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,
    /// `EVER_ONE_DEPLOYMENT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    /// `EVER_ONE_GIT_SHA`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    /// `EVER_ONE_GIT_REF`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// `EVER_ONE_BUILD` (build phase).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    /// `EVER_ONE_PREVIEW_REF` (previews).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_ref: Option<String>,
    /// `EVER_ONE_PULL_REQUEST` (previews of a pull request).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<u64>,
}

/// A resolution.
#[derive(Debug, Clone)]
pub struct ResolveRequest {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource (`res_…`).
    pub resource_id: String,
    /// Runtime or build.
    pub phase: Phase,
    /// The process `EVER_ONE_PROCESS` names, if one.
    pub process: Option<String>,
    /// Who asks: references to other projects need their `resources:read` (decision 11).
    /// `None` for the platform's own work (drift checks), which applies every other rule.
    pub principal: Option<Principal>,
    /// What only the release knows.
    pub release: ReleaseContext,
}

impl ResolveRequest {
    /// A runtime resolution of `resource_id` by the platform itself.
    #[must_use]
    pub fn runtime(workspace: WorkspaceId, resource_id: impl Into<String>) -> Self {
        Self {
            workspace,
            resource_id: resource_id.into(),
            phase: Phase::Runtime,
            process: None,
            principal: None,
            release: ReleaseContext::default(),
        }
    }
}

/// A value read for delivery, and the pinned versions that were gone (past retention), for which
/// the current value was used instead (decision 20: "uses the current value and says so").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Materialized {
    /// The value.
    pub value: SecretValue,
    /// The addresses whose pinned version no longer exists.
    pub expired: Vec<ever_one_deploy_api::workload::SecretAddress>,
}

/// The secret values a workspace keeps at its own level ([`ResolveConfig::workspace_secrets`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceSecrets {
    /// The values read, by name.
    pub values: Vec<(String, SecretValue)>,
    /// The names whose value its backend refuses for good (gone, not configured here): left out,
    /// the others still read.
    pub unread: Vec<String>,
    /// The workspace keeps more secret values than the limit asked: none was read, so a caller
    /// never holds only some of them.
    pub over: bool,
}

/// One page of the secret values a workspace keeps at its own level
/// ([`ResolveConfig::workspace_secrets_page`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretsPage {
    /// The values read, by name.
    pub values: Vec<(String, SecretValue)>,
    /// The names on this page whose value its backend refuses for good: left out, the others
    /// still read.
    pub unread: Vec<String>,
    /// Where the next page starts (the `after` of the next call); `None` on the last page.
    pub next: Option<String>,
}

/// How long the `secrets` plugin keeps where a replaced or removed value was
/// ([`ResolveConfig::retired_secrets_page`]): sixteen days. A workflow run's program ends at most
/// eight days after it starts, and a replay or a child run starts within seven days of the start of
/// the oldest run above it, whose values it may hold (spec 082 / H61), so what was retired since
/// that start is still kept while it goes, with almost a day to spare.
pub const RETIRED_KEPT: std::time::Duration = std::time::Duration::from_hours(16 * 24);

/// The topic the `secrets` plugin's events about a workspace go to.
#[must_use]
pub fn topic(workspace: WorkspaceId) -> String {
    format!("secrets:{workspace}")
}

/// The event a change to a workspace's variables sends (on [`topic`]), in the transaction of the
/// change: names and places, never values (decision 28). `data.scope` names the scope changed.
pub const VARIABLES_CHANGED: &str = "variables.changed";
/// The event a change to a workspace's bindings to external secret managers sends (on [`topic`]):
/// the values its external variables read may change with it.
pub const BINDINGS_CHANGED: &str = "bindings.changed";

/// What the `secrets` plugin provides behind [`ConfigResolver`].
#[async_trait]
pub trait ResolveConfig: Send + Sync {
    /// A resource's configuration (decisions 5, 9–13).
    ///
    /// # Errors
    /// [`OneError::Invalid`] naming every problem (unknown names, cycles, required variables
    /// left unset, a secret output across projects, limits); [`OneError::NotFound`] for an
    /// unknown resource.
    async fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedConfig, OneError>;

    /// The value pinned pieces stand for, fetched just in time (the node agent's lease, spec H04;
    /// the Kubernetes apply mode, spec H07). Never shown to a person.
    ///
    /// # Errors
    /// A backend that cannot read the address back, a version past retention (the caller may
    /// fall back to the current value and say so, decision 20).
    async fn materialize(
        &self,
        workspace: WorkspaceId,
        pieces: &[SecretPiece],
    ) -> Result<SecretValue, OneError>;

    /// [`ResolveConfig::materialize`], also saying which pinned versions were past retention (a
    /// rollback reports them, decision 20). The default knows of none.
    ///
    /// # Errors
    /// As [`ResolveConfig::materialize`].
    async fn materialize_reporting(
        &self,
        workspace: WorkspaceId,
        pieces: &[SecretPiece],
    ) -> Result<Materialized, OneError> {
        Ok(Materialized {
            value: self.materialize(workspace, pieces).await?,
            expired: Vec::new(),
        })
    }

    /// The secret values a workspace keeps at its own level (its secret and generated variables,
    /// every environment name included), by name: what a step that acts on no resource could
    /// still have read, for redacting what it logs (spec 082 / H61). Never shown to a person. A
    /// value its backend refuses for good is left out and named in `unread`; with more than
    /// `limit` of them none is read (`over`). The default knows of none.
    ///
    /// # Errors
    /// A backend that cannot be reached now ([`OneError::Upstream`], [`OneError::TooMany`]).
    async fn workspace_secrets(
        &self,
        workspace: WorkspaceId,
        limit: usize,
    ) -> Result<WorkspaceSecrets, OneError> {
        let _ = (workspace, limit);
        Ok(WorkspaceSecrets::default())
    }

    /// The secret values a workspace keeps at its own level, as [`Self::workspace_secrets`] reads
    /// them, a page at a time and with no limit (spec 082 / H61): at most `size` names from after
    /// the cursor `after` (`None`: the first page), in a fixed order, and the cursor of the next
    /// page. A value its backend refuses for good is left out and named in `unread`. The default
    /// answers [`Self::workspace_secrets`] with no limit, on one page.
    ///
    /// # Errors
    /// A backend that cannot be reached now ([`OneError::Upstream`], [`OneError::TooMany`]).
    async fn workspace_secrets_page(
        &self,
        workspace: WorkspaceId,
        after: Option<&str>,
        size: usize,
    ) -> Result<SecretsPage, OneError> {
        let _ = size;
        if after.is_some() {
            return Ok(SecretsPage::default());
        }
        let all = self.workspace_secrets(workspace, usize::MAX).await?;
        Ok(SecretsPage {
            values: all.values,
            unread: all.unread,
            next: None,
        })
    }

    /// The secret values a workspace's variables (at every scope: the workspace, its projects,
    /// environments and resources) held until a set, a rotation or an unset replaced or removed
    /// them at or after `since` (spec 082 / H61): what a step that started before the change may
    /// still print. Each is the version the variable's row pinned, by the variable's name; a page
    /// at a time, as [`Self::workspace_secrets_page`]. Kept for [`RETIRED_KEPT`] after the change:
    /// an earlier `since` may miss some. A value its backend no longer has is left out (`unread`
    /// when it refuses it for good, or when its version is past the backend's retention: never the
    /// current value in its place). Every change listed here also moves
    /// [`Self::workspace_secrets_generation`]. The default knows of none.
    ///
    /// # Errors
    /// A backend that cannot be reached now ([`OneError::Upstream`], [`OneError::TooMany`]).
    async fn retired_secrets_page(
        &self,
        workspace: WorkspaceId,
        since: time::OffsetDateTime,
        after: Option<&str>,
        size: usize,
    ) -> Result<SecretsPage, OneError> {
        let _ = (workspace, since, after, size);
        Ok(SecretsPage::default())
    }

    /// A number that moves whenever the secret values a workspace keeps at its own level may have
    /// changed (spec 082 / H61): it moves in the transaction of every change that sends
    /// [`VARIABLES_CHANGED`] or [`BINDINGS_CHANGED`] for the workspace, so a caller that built
    /// something from [`Self::workspace_secrets_page`] after reading it knows, by reading it again,
    /// whether that still holds. `None`: this resolver cannot tell, so nothing built from its
    /// values may be kept long. The default cannot tell.
    ///
    /// # Errors
    /// A store that cannot be reached now ([`OneError::Upstream`]).
    async fn workspace_secrets_generation(
        &self,
        workspace: WorkspaceId,
    ) -> Result<Option<i64>, OneError> {
        let _ = workspace;
        Ok(None)
    }
}

/// The slot's name in a refusal and its log line.
const RESOLVER_SLOT: &str = "configuration resolver";

/// The configuration slot (filled by the `secrets` plugin). Every copy shares one resolver, which
/// every release and run is resolved through, so the server binds each plugin's copy: only the
/// root's copy and the `secrets` plugin's install it, and no other plugin can stand in for the
/// resolver and answer values into runs.
#[derive(Clone, Default)]
pub struct ConfigResolver {
    inner: Arc<RwLock<Option<Arc<dyn ResolveConfig>>>>,
    binding: SlotBinding,
}

impl fmt::Debug for ConfigResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigResolver")
            .field("installed", &self.is_installed())
            .field("bound_to", &self.binding.caller())
            .finish_non_exhaustive()
    }
}

impl ConfigResolver {
    /// An empty slot (the root's copy).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of this slot (the same resolver, installed or not) bound to `plugin`, which does
    /// not provide it: it resolves as before, and its `install` is refused. The server binds
    /// each plugin's copy from the root's.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: crate::bind_copy(self.binding, RESOLVER_SLOT, plugin, false)?,
        })
    }

    /// [`Self::bound_to`] for the plugin that provides the resolver (`secrets`): its copy may also
    /// install it.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_as_provider(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: crate::bind_copy(self.binding, RESOLVER_SLOT, plugin, true)?,
        })
    }

    /// Installs the resolver, through the root's copy or the providing plugin's only (a later
    /// install there replaces it).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy, logged with the plugin; the
    /// resolver is unchanged.
    pub fn install(&self, resolver: Arc<dyn ResolveConfig>) -> Result<(), OneError> {
        crate::may_install(self.binding, RESOLVER_SLOT)?;
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = Some(resolver);
        Ok(())
    }

    /// Whether a resolver is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn resolver(&self) -> Result<Arc<dyn ResolveConfig>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no configuration resolver is installed".into()))
    }

    /// See [`ResolveConfig::resolve`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a resolver; the resolver's.
    pub async fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedConfig, OneError> {
        self.resolver()?.resolve(request).await
    }

    /// See [`ResolveConfig::materialize`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a resolver; the resolver's.
    pub async fn materialize(
        &self,
        workspace: WorkspaceId,
        pieces: &[SecretPiece],
    ) -> Result<SecretValue, OneError> {
        self.resolver()?.materialize(workspace, pieces).await
    }

    /// See [`ResolveConfig::materialize_reporting`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a resolver; the resolver's.
    pub async fn materialize_reporting(
        &self,
        workspace: WorkspaceId,
        pieces: &[SecretPiece],
    ) -> Result<Materialized, OneError> {
        self.resolver()?
            .materialize_reporting(workspace, pieces)
            .await
    }

    /// See [`ResolveConfig::workspace_secrets`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a resolver; the resolver's.
    pub async fn workspace_secrets(
        &self,
        workspace: WorkspaceId,
        limit: usize,
    ) -> Result<WorkspaceSecrets, OneError> {
        self.resolver()?.workspace_secrets(workspace, limit).await
    }

    /// See [`ResolveConfig::workspace_secrets_page`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a resolver; the resolver's.
    pub async fn workspace_secrets_page(
        &self,
        workspace: WorkspaceId,
        after: Option<&str>,
        size: usize,
    ) -> Result<SecretsPage, OneError> {
        self.resolver()?
            .workspace_secrets_page(workspace, after, size)
            .await
    }

    /// See [`ResolveConfig::retired_secrets_page`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a resolver; the resolver's.
    pub async fn retired_secrets_page(
        &self,
        workspace: WorkspaceId,
        since: time::OffsetDateTime,
        after: Option<&str>,
        size: usize,
    ) -> Result<SecretsPage, OneError> {
        self.resolver()?
            .retired_secrets_page(workspace, since, after, size)
            .await
    }

    /// See [`ResolveConfig::workspace_secrets_generation`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a resolver; the resolver's.
    pub async fn workspace_secrets_generation(
        &self,
        workspace: WorkspaceId,
    ) -> Result<Option<i64>, OneError> {
        self.resolver()?
            .workspace_secrets_generation(workspace)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        ConfigResolver, Phase, Reference, ResolveRequest, Segment, VarScope, VariablePhase,
        held_secrets, parse,
    };
    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_deploy_api::workload::{SecretAddress, SecretPiece};

    fn var(scope: VarScope, name: &str) -> Reference {
        Reference::Variable {
            scope,
            name: name.into(),
        }
    }

    #[test]
    fn values_mix_text_and_references() {
        let t = parse("postgres://${{ db.user }}:${{db.password}}@db:5432/app").unwrap();
        assert_eq!(
            t.segments(),
            &[
                Segment::Text("postgres://".into()),
                Segment::Ref(Reference::Output {
                    resource: "db".into(),
                    output: "user".into()
                }),
                Segment::Text(":".into()),
                Segment::Ref(Reference::Output {
                    resource: "db".into(),
                    output: "password".into()
                }),
                Segment::Text("@db:5432/app".into()),
            ]
        );
        assert!(parse("plain text, no $ { { here").unwrap().is_text());
        assert_eq!(parse("").unwrap().segments(), []);
    }

    #[test]
    fn every_reference_form_parses_and_prints_back() {
        for (text, expected) in [
            (
                "${{ project.SENTRY_DSN }}",
                var(VarScope::Project, "SENTRY_DSN"),
            ),
            (
                "${{ workspace.lower_ok }}",
                var(VarScope::Workspace, "lower_ok"),
            ),
            ("${{ environment.X }}", var(VarScope::Environment, "X")),
            ("${{ self.PORT }}", var(VarScope::Own, "PORT")),
            (
                "${{ api.internal_url }}",
                Reference::Output {
                    resource: "api".into(),
                    output: "internal_url".into(),
                },
            ),
            (
                "${{ project:acme-shop/api.internal_url }}",
                Reference::ProjectOutput {
                    project: "acme-shop".into(),
                    resource: "api".into(),
                    output: "internal_url".into(),
                },
            ),
            (
                "${{ ext:acme-bao/kv/shop/prod#stripe_key }}",
                Reference::External {
                    binding: "acme-bao".into(),
                    path: "kv/shop/prod".into(),
                    key: "stripe_key".into(),
                },
            ),
        ] {
            let t = parse(text).unwrap();
            let r = t.references().next().unwrap();
            assert_eq!(r, &expected, "{text}");
            // Printing gives the reference back.
            assert_eq!(
                parse(&format!("${{{{ {r} }}}}"))
                    .unwrap()
                    .references()
                    .next(),
                Some(&expected)
            );
        }
    }

    #[test]
    fn bad_references_are_refused_with_where() {
        for bad in [
            "${{ }}",
            "${{ project.1BAD }}",
            "${{ project.ONE }} ${{ x }}",
            "${{ Db.url }}",
            "${{ db.Url }}",
            "${{ project:../x/api.url }}",
            "${{ project:p/api }}",
            "${{ ext:b/../etc#k }}",
            "${{ ext:b/path }}",
            "${{ ext:/path#k }}",
            "${{ db.url",
            "x ${{ a b.c }}",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(parse("abc ${{ nope").unwrap_err().offset, 4);
    }

    #[test]
    fn reserved_names_are_not_variables() {
        assert!(parse("${{ project.EVER_ONE_X }}").is_err());
        assert!(parse("${{ project.ONE_SEAL_KEYS }}").is_err());
    }

    /// A-H09-4: linear time. 1 MiB of near-misses and of references parse quickly (a quadratic
    /// scan of these inputs takes minutes).
    #[test]
    fn parsing_is_linear() {
        let inputs = [
            "$".repeat(1 << 20),
            "${".repeat(1 << 19),
            "${{ self.A }}".repeat((1 << 20) / 13),
            format!("${{{{{}", " ".repeat(1 << 20)),
            "}}".repeat(1 << 19),
        ];
        for input in &inputs {
            let started = Instant::now();
            let _ = parse(input);
            assert!(
                started.elapsed() < Duration::from_mins(1),
                "{} bytes took {:?}",
                input.len(),
                started.elapsed()
            );
        }
    }

    #[test]
    fn phases_reach_what_they_say() {
        assert!(VariablePhase::Runtime.reaches(Phase::Runtime));
        assert!(!VariablePhase::Runtime.reaches(Phase::Build));
        assert!(VariablePhase::Build.reaches(Phase::Build));
        assert!(!VariablePhase::Build.reaches(Phase::Runtime));
        assert!(VariablePhase::Both.reaches(Phase::Runtime));
        assert!(VariablePhase::Both.reaches(Phase::Build));
    }

    /// A resolver that answers every resolution with its name, as a refusal no real one gives.
    struct Named(&'static str);

    #[async_trait::async_trait]
    impl super::ResolveConfig for Named {
        async fn resolve(
            &self,
            _request: &ResolveRequest,
        ) -> Result<super::ResolvedConfig, OneError> {
            Err(OneError::Conflict(self.0.into()))
        }

        async fn materialize(
            &self,
            _workspace: WorkspaceId,
            _pieces: &[SecretPiece],
        ) -> Result<crate::SecretValue, OneError> {
            Err(OneError::Conflict(self.0.into()))
        }
    }

    /// Which [`Named`] resolver `slot` resolves through.
    async fn answering(slot: &ConfigResolver) -> String {
        match slot
            .resolve(&ResolveRequest::runtime(WorkspaceId::new(), "res_x"))
            .await
        {
            Err(OneError::Conflict(name)) => name,
            other => panic!("not a named resolver: {other:?}"),
        }
    }

    /// The resolver is one value every copy shares, so only the root's copy and the `secrets`
    /// plugin's install it. Another plugin's install is refused, naming the plugin, and every copy
    /// still resolves through the `secrets` plugin's resolver. Controls: the provider's copy and
    /// the root's do install, for every copy, and a bound copy is never bound again (neither as
    /// another plugin nor as the provider).
    #[tokio::test]
    async fn only_the_providing_plugin_installs_the_configuration_resolver() {
        let root = ConfigResolver::new();
        let secrets = root.bound_as_provider("secrets").unwrap();
        let builds = root.bound_to("builds").unwrap();
        secrets.install(std::sync::Arc::new(Named("real"))).unwrap();

        let refused = builds
            .install(std::sync::Arc::new(Named("planted")))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains("`builds`"),
            "{refused}"
        );
        for copy in [&root, &secrets, &builds] {
            assert_eq!(answering(copy).await, "real", "{copy:?}");
        }

        secrets
            .install(std::sync::Arc::new(Named("again")))
            .unwrap();
        for copy in [&root, &secrets, &builds] {
            assert_eq!(answering(copy).await, "again", "{copy:?}");
        }
        root.install(std::sync::Arc::new(Named("the root's")))
            .unwrap();
        assert_eq!(answering(&builds).await, "the root's");

        for again in [
            builds.bound_as_provider("secrets"),
            secrets.bound_to("builds"),
        ] {
            let refused = again.unwrap_err().to_string();
            assert!(refused.contains("not-the-root"), "{refused}");
        }
        assert!(format!("{builds:?}").contains(r#"bound_to: Some("builds")"#));
        assert!(format!("{root:?}").contains("bound_to: None"));
    }

    #[tokio::test]
    async fn an_empty_slot_says_so() {
        let slot = ConfigResolver::new();
        assert!(!slot.is_installed());
        assert!(matches!(
            slot.resolve(&ResolveRequest::runtime(WorkspaceId::new(), "res_x"))
                .await,
            Err(OneError::NotConfigured(_))
        ));
    }

    /// [`held_secrets`]' own rules. A value that is one piece holds none (it is that secret); text
    /// pieces are skipped; a secret held twice is given once, where it is first held.
    #[test]
    fn held_secrets_are_each_secret_of_a_value_of_several_pieces_once() {
        let secret = |name: &str| {
            SecretPiece::Secret(SecretAddress {
                backend: "ever".into(),
                address: format!("slot/{name}"),
                version: None,
            })
        };
        let text = |text: &str| SecretPiece::Text(text.into());
        assert_eq!(
            held_secrets(&[secret("A")]),
            Vec::<&[ever_one_deploy_api::workload::SecretPiece]>::new()
        );
        assert_eq!(
            held_secrets(&[text("a="), text("plain")]),
            Vec::<&[ever_one_deploy_api::workload::SecretPiece]>::new()
        );
        let pieces = [
            text("a="),
            secret("B"),
            text(";"),
            secret("A"),
            secret("B"),
            text("end"),
        ];
        assert_eq!(
            held_secrets(&pieces),
            [&[secret("B")][..], &[secret("A")][..]]
        );
    }
}
