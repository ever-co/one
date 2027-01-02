//! A project's preview settings (spec 033 / H12 §3): every key with the default the spec names.
//! A project without a row has [`Settings::default`]: no pull-request previews, nothing for forks
//! (explicit previews only).

use std::collections::BTreeMap;

use ever_one_core::{OneError, WorkspaceId};
use ever_one_db::PgConnection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Whether pull requests open previews (decision 6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequests {
    /// Only explicit previews (the default, Q-H12-1).
    #[default]
    Off,
    /// Every pull request the filters let through.
    On,
}

/// What an untrusted pull request (a fork, a read-only author) gets (decision 10).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Untrusted {
    /// Nothing is built; a comment explains (the default, Q-H12-2).
    #[default]
    Off,
    /// A member approves each head commit.
    Approve,
    /// Built automatically under decision 11: no secrets, a read-only cache.
    BuildWithoutSecrets,
}

/// Who may open a preview's URLs (decision 14).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewAccess {
    /// Members of the workspace, signed in (the default, Q-H12-7).
    #[default]
    Platform,
    /// A user name and password.
    Basic,
    /// Anyone.
    Public,
}

/// When the seed runs (decision 18).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedWhen {
    /// Once, when the preview is created.
    #[default]
    Created,
    /// After every deploy.
    EveryDeploy,
}

/// The data a seed loads (decision 18).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SeedData {
    /// None: the command makes its own.
    #[default]
    None,
    /// A file of the repository, by path.
    RepoFile {
        /// Relative to the repository's root.
        path: String,
    },
    /// An object of the project's storage, by key.
    Object {
        /// The storage key.
        key: String,
    },
}

/// The seed hook (decision 18): an H10 release command on the instance, after migrations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seed {
    /// The command and its arguments.
    pub command: Vec<String>,
    /// The process whose image and variables it runs with; the first one when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// When it runs.
    #[serde(default)]
    pub when: SeedWhen,
    /// Its time limit.
    #[serde(default = "seed_timeout")]
    pub timeout_seconds: u32,
    /// What it loads.
    #[serde(default)]
    pub data: SeedData,
}

const fn seed_timeout() -> u32 {
    900
}

/// What a preview makes of a template database (decision 15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseMode {
    /// A new database and role on the preview environment's instance of the same engine (H14).
    Database,
    /// A new small instance per preview (H14).
    Instance,
    /// A new instance restored from the source's latest backup (H15).
    Copy,
    /// A copy-on-write or point-in-time fork (H29), else `copy`.
    Fork,
    /// The template database itself: a non-production template's only, set explicitly, and
    /// never for an untrusted head.
    Shared,
}

impl DatabaseMode {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Database => "database",
            Self::Instance => "instance",
            Self::Copy => "copy",
            Self::Fork => "fork",
            Self::Shared => "shared",
        }
    }

    /// The default: a database on the preview environment's instance of the
    /// same engine when there is one, else an instance. Never real data.
    #[must_use]
    pub const fn default_for(base_of_same_engine: bool) -> Self {
        if base_of_same_engine {
            Self::Database
        } else {
            Self::Instance
        }
    }
}

/// The size an instance is clamped to (decision 21).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Size {
    /// Replicas per process.
    pub replicas: u32,
    /// CPU per replica, in thousandths of a core.
    pub cpu_millis: u32,
    /// Memory per replica.
    pub memory_mib: u32,
}

impl Default for Size {
    fn default() -> Self {
        Self {
            replicas: 1,
            cpu_millis: 500,
            memory_mib: 512,
        }
    }
}

/// A project's preview settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    /// The environment the previews copy (decision 4); `None`: `staging` when it exists, else
    /// `development`, else `production`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Pull-request previews (decision 6).
    pub pull_requests: PullRequests,
    /// Only pull requests carrying one of these labels (empty: every one).
    pub labels: Vec<String>,
    /// Draft pull requests wait until they are ready for review.
    pub skip_drafts: bool,
    /// Only pull requests into these branches (empty: the branch the template resources are
    /// bound to).
    pub base_branches: Vec<String>,
    /// Branch previews for these patterns (decision 7), `feature/*`.
    pub branches: Vec<String>,
    /// Untrusted pull requests (decision 10).
    pub untrusted: Untrusted,
    /// Bot accounts trusted like members with `write` (decision 9).
    pub trusted_bots: Vec<String>,
    /// A custom host template over a verified wildcard domain (decision 13),
    /// `{resource}-{ref}.preview.acme.com`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Who may open the URLs (decision 14).
    pub access: PreviewAccess,
    /// A `copy` or `fork` may read production or protected data (decision 16; an owner sets it).
    pub allow_production_data: bool,
    /// Larger sources fall back to `instance` (decision 16).
    pub copy_max_gib: u32,
    /// Each template database's mode, by the database's name (decision 15); one not named gets
    /// [`DatabaseMode::default_for`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub databases: BTreeMap<String, DatabaseMode>,
    /// The seed hook (decision 18).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<Seed>,
    /// Active previews per project (decision 21, Q-H12-4).
    pub max_active: u32,
    /// The size instances are clamped to (decision 21).
    pub size: Size,
    /// The period's budget for preview machine time on Ever-managed capacity (decision 21).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monthly_budget_usd: Option<u32>,
    /// Destroyed this many days after the last deploy (decision 22, Q-H12-3).
    pub idle_ttl_days: u32,
    /// Destroyed this many days after creation unless extended (decision 22).
    pub max_age_days: u32,
    /// Processes stop after this many hours without a deploy (decision 22).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sleep_after_hours: Option<u32>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            template: None,
            pull_requests: PullRequests::Off,
            labels: Vec::new(),
            skip_drafts: true,
            base_branches: Vec::new(),
            branches: Vec::new(),
            untrusted: Untrusted::Off,
            trusted_bots: Vec::new(),
            domain: None,
            access: PreviewAccess::Platform,
            allow_production_data: false,
            copy_max_gib: 20,
            databases: BTreeMap::new(),
            seed: None,
            max_active: 5,
            size: Size::default(),
            monthly_budget_usd: None,
            idle_ttl_days: 7,
            max_age_days: 30,
            sleep_after_hours: None,
        }
    }
}

/// The most of each list.
const MAX_ITEMS: usize = 20;

impl Settings {
    /// Reads settings from JSON, every key optional.
    ///
    /// # Errors
    /// An unknown key, a value of the wrong type, or any problem [`Settings::problems`] finds,
    /// as `invalid` with the first one.
    pub fn parse(value: &Value) -> Result<Self, OneError> {
        let settings: Self = serde_json::from_value(value.clone())
            .map_err(|e| OneError::invalid(format!("invalid-settings: {e}")))?;
        match settings.problems().into_iter().next() {
            Some(problem) => Err(OneError::invalid(format!("invalid-settings: {problem}"))),
            None => Ok(settings),
        }
    }

    /// Every value out of its range, in words; empty when the settings are valid.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut range = |name: &str, value: u32, min: u32, max: u32| {
            if !(min..=max).contains(&value) {
                out.push(format!("{name} is between {min} and {max}"));
            }
        };
        range("max_active", self.max_active, 1, 50);
        range("copy_max_gib", self.copy_max_gib, 1, 1000);
        range("idle_ttl_days", self.idle_ttl_days, 1, 90);
        range("max_age_days", self.max_age_days, 1, 365);
        range("size.replicas", self.size.replicas, 1, 10);
        range("size.cpu_millis", self.size.cpu_millis, 50, 8000);
        range("size.memory_mib", self.size.memory_mib, 64, 16384);
        if let Some(hours) = self.sleep_after_hours {
            range("sleep_after_hours", hours, 1, 720);
        }
        if let Some(budget) = self.monthly_budget_usd {
            range("monthly_budget_usd", budget, 1, 100_000);
        }
        if let Some(seed) = &self.seed {
            range("seed.timeout_seconds", seed.timeout_seconds, 10, 3600);
            if seed.command.is_empty() || seed.command.len() > 32 {
                out.push("seed.command has 1 to 32 words".to_owned());
            }
            if seed.command.iter().any(|w| w.is_empty() || w.len() > 1024) {
                out.push("seed.command's words are 1 to 1024 characters".to_owned());
            }
            if seed.process.as_deref().is_some_and(|p| !process_name(p)) {
                out.push("seed.process is a process's name".to_owned());
            }
            // The seed's data reaches it as a plain variable of its release command, which H10
            // refuses to read as an expression.
            match &seed.data {
                SeedData::RepoFile { path } if !relative_path(path) || path.contains("${{") => {
                    out.push("seed.data.path is a relative path inside the repository".to_owned());
                }
                SeedData::Object { key }
                    if key.is_empty()
                        || key.len() > 1024
                        || key.chars().any(char::is_control)
                        || key.contains("${{") =>
                {
                    out.push("seed.data.key is a storage key of 1 to 1024 characters".to_owned());
                }
                _ => {}
            }
        }
        if self.databases.len() > MAX_ITEMS {
            out.push(format!("databases holds at most {MAX_ITEMS}"));
        }
        for (name, mode) in &self.databases {
            if !ever_one_resources_api::model::valid_resource_name(name) {
                out.push(format!("databases: `{name}` is not a resource's name"));
            }
            // Plan §2: a mode without a provider is not offered.
            match mode {
                DatabaseMode::Copy => out.push(format!(
                    "databases.{name}: `copy` waits for restores to a new resource (H15)"
                )),
                DatabaseMode::Fork => out.push(format!(
                    "databases.{name}: `fork` waits for database forks (H29)"
                )),
                DatabaseMode::Database | DatabaseMode::Instance | DatabaseMode::Shared => {}
            }
        }
        if let Some(template) = &self.template
            && !environment_name(template)
        {
            out.push("template is an environment's name".to_owned());
        }
        for (name, items, item) in [
            ("labels", &self.labels, label as fn(&str) -> bool),
            ("base_branches", &self.base_branches, branch_pattern),
            ("branches", &self.branches, branch_pattern),
            ("trusted_bots", &self.trusted_bots, login),
        ] {
            if items.len() > MAX_ITEMS {
                out.push(format!("{name} holds at most {MAX_ITEMS}"));
            }
            if let Some(bad) = items.iter().find(|i| !item(i)) {
                out.push(format!("{name}: `{bad}` is not valid"));
            }
        }
        if let Some(domain) = &self.domain
            && !domain_template(domain)
        {
            out.push(
                "domain is a host template with {resource} and {ref} under a domain \
                 (`{resource}-{ref}.preview.acme.com`)"
                    .to_owned(),
            );
        }
        out
    }
}

fn environment_name(name: &str) -> bool {
    let b = name.as_bytes();
    matches!(b.first(), Some(c) if c.is_ascii_lowercase())
        && b.len() <= 40
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A pull-request label: printable, no control characters, at most 50 characters.
fn label(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= 50 && !text.chars().any(char::is_control)
}

/// A branch name or a glob over branch names (`feature/*`): what git allows in a branch, plus
/// `*`.
fn branch_pattern(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 200
        && !text.starts_with(['-', '/'])
        && !text.ends_with(['/', '.'])
        && !text.contains("..")
        && !text.contains("//")
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./*".contains(&b))
}

/// A Git host account (`dependabot[bot]`).
fn login(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 100
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.[]".contains(&b))
}

/// A process's name, as H10's release commands name one: `web`, `jobs-2`.
fn process_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    matches!(bytes.first(), Some(b) if b.is_ascii_lowercase())
        && bytes.len() <= 63
        && bytes.last() != Some(&b'-')
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn relative_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 500
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.split('/').any(|part| part == ".." || part.is_empty())
        && !path.chars().any(char::is_control)
}

/// `{resource}-{ref}.preview.acme.com`: each placeholder once, in the first label (one label
/// under the zone, so a wildcard certificate covers it), and a domain of at least two labels.
fn domain_template(text: &str) -> bool {
    let Some((first, zone)) = text.split_once('.') else {
        return false;
    };
    let once = |p: &str| first.matches(p).count() == 1 && !zone.contains(p);
    let rest = first.replace("{resource}", "").replace("{ref}", "");
    once("{resource}")
        && once("{ref}")
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && zone.contains('.')
        && zone.len() <= 200
        && zone.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// A project's settings: its row, or the defaults.
///
/// # Errors
/// Storage failures; a stored row that no longer reads (`internal`).
pub async fn of_project(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    project_id: &str,
) -> Result<Settings, OneError> {
    let stored: Option<Value> = sqlx::query_scalar(
        "SELECT settings FROM p_previews.settings WHERE workspace_id = $1 AND project_id = $2",
    )
    .bind(workspace.to_string())
    .bind(project_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(upstream)?;
    stored.map_or_else(
        || Ok(Settings::default()),
        |value| {
            serde_json::from_value(value)
                .map_err(|e| OneError::internal(format!("stored preview settings: {e}")))
        },
    )
}

/// Writes a project's settings, checked first.
///
/// # Errors
/// [`Settings::problems`] (`invalid`); storage failures.
pub async fn save(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    project_id: &str,
    settings: &Settings,
    by: Option<&str>,
) -> Result<(), OneError> {
    if let Some(problem) = settings.problems().into_iter().next() {
        return Err(OneError::invalid(format!("invalid-settings: {problem}")));
    }
    let value = serde_json::to_value(settings).map_err(OneError::internal)?;
    sqlx::query(
        "INSERT INTO p_previews.settings (project_id, workspace_id, settings, updated_by)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (project_id) DO UPDATE
            SET settings = EXCLUDED.settings, updated_by = EXCLUDED.updated_by, updated_at = now()
          WHERE p_previews.settings.workspace_id = EXCLUDED.workspace_id",
    )
    .bind(project_id)
    .bind(workspace.to_string())
    .bind(value)
    .bind(by)
    .execute(&mut *conn)
    .await
    .map_err(upstream)?;
    Ok(())
}

fn upstream(error: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(error))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        DatabaseMode, PreviewAccess, PullRequests, SeedData, SeedWhen, Settings, Untrusted,
    };

    #[test]
    fn the_defaults_are_the_specs() {
        let d = Settings::parse(&json!({})).unwrap();
        assert_eq!(d, Settings::default());
        assert_eq!(d.pull_requests, PullRequests::Off, "explicit previews only");
        assert_eq!(d.untrusted, Untrusted::Off, "nothing for forks");
        assert_eq!(d.access, PreviewAccess::Platform);
        assert!(d.skip_drafts);
        assert_eq!(
            (
                d.max_active,
                d.idle_ttl_days,
                d.max_age_days,
                d.copy_max_gib
            ),
            (5, 7, 30, 20)
        );
        assert_eq!(
            (d.size.replicas, d.size.cpu_millis, d.size.memory_mib),
            (1, 500, 512)
        );
        assert!(!d.allow_production_data);
        assert_eq!(d.problems(), Vec::<String>::new());
        // What is written reads back as it was.
        let back: Settings = serde_json::from_value(serde_json::to_value(&d).unwrap()).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn every_key_reads() {
        let s = Settings::parse(&json!({
            "template": "staging", "pull_requests": "on", "labels": ["preview"],
            "skip_drafts": false, "base_branches": ["main"], "branches": ["feature/*"],
            "untrusted": "build-without-secrets", "trusted_bots": ["renovate[bot]"],
            "domain": "{resource}-{ref}.preview.acme.com", "access": "basic",
            "allow_production_data": true, "copy_max_gib": 50,
            "databases": { "db": "shared", "cache": "instance" },
            "seed": { "command": ["./seed", "--small"], "process": "api", "when": "every_deploy",
                      "timeout_seconds": 600, "data": { "kind": "repo_file", "path": "db/seed.sql" } },
            "max_active": 10, "size": { "replicas": 2, "cpu_millis": 1000, "memory_mib": 1024 },
            "monthly_budget_usd": 200, "idle_ttl_days": 3, "max_age_days": 60,
            "sleep_after_hours": 12
        }))
        .unwrap();
        assert_eq!(s.untrusted, Untrusted::BuildWithoutSecrets);
        let seed = s.seed.clone().unwrap();
        assert_eq!(seed.when, SeedWhen::EveryDeploy);
        assert_eq!(
            seed.data,
            SeedData::RepoFile {
                path: "db/seed.sql".into()
            }
        );
        assert_eq!(s.size.replicas, 2);
        assert_eq!(s.databases["db"], DatabaseMode::Shared);
        assert_eq!(s.databases["cache"], DatabaseMode::Instance);
        let back: Settings = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back.databases, s.databases);
    }

    /// Q-H12-5: never real data by default.
    #[test]
    fn a_database_not_named_gets_its_own_database_or_instance() {
        assert_eq!(DatabaseMode::default_for(true), DatabaseMode::Database);
        assert_eq!(DatabaseMode::default_for(false), DatabaseMode::Instance);
        assert!(Settings::default().databases.is_empty());
    }

    #[test]
    fn out_of_range_and_unsafe_values_are_refused() {
        for (bad, why) in [
            (json!({ "max_active": 0 }), "max_active"),
            (json!({ "max_active": 51 }), "max_active"),
            (json!({ "size": { "memory_mib": 32 } }), "size.memory_mib"),
            (json!({ "idle_ttl_days": 0 }), "idle_ttl_days"),
            (json!({ "template": "Staging" }), "template"),
            (json!({ "branches": ["--upload-pack=x"] }), "branches"),
            (json!({ "branches": ["../x"] }), "branches"),
            (json!({ "labels": ["a\nb"] }), "labels"),
            (json!({ "trusted_bots": ["a b"] }), "trusted_bots"),
            (json!({ "domain": "{ref}.preview.acme.com" }), "domain"),
            (json!({ "domain": "{resource}.{ref}.acme.com" }), "domain"),
            (json!({ "domain": "{resource}-{ref}" }), "domain"),
            (json!({ "seed": { "command": [] } }), "seed.command"),
            (
                json!({ "seed": { "command": ["x"], "data": { "kind": "repo_file", "path": "../etc/passwd" } } }),
                "seed.data.path",
            ),
            (
                json!({ "seed": { "command": ["x"], "timeout_seconds": 5 } }),
                "seed.timeout_seconds",
            ),
            (
                json!({ "seed": { "command": ["x"], "process": "Web" } }),
                "seed.process",
            ),
            (
                json!({ "seed": { "command": ["x"], "data": { "kind": "repo_file", "path": "db/${{ x }}.sql" } } }),
                "seed.data.path",
            ),
            (
                json!({ "seed": { "command": ["x"], "data": { "kind": "object", "key": "" } } }),
                "seed.data.key",
            ),
            (json!({ "databases": { "db": "copy" } }), "H15"),
            (json!({ "databases": { "db": "fork" } }), "H29"),
            (
                json!({ "databases": { "Db!": "shared" } }),
                "resource's name",
            ),
            (
                json!({ "databases": { "db": "mirror" } }),
                "unknown variant",
            ),
            (json!({ "untrusted": "yes" }), "unknown variant"),
            (json!({ "nope": 1 }), "nope"),
        ] {
            let err = Settings::parse(&bad).unwrap_err().to_string();
            assert!(err.contains(why), "{bad}: {err}");
        }
    }
}
