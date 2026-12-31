//! The whole detection of one repository (spec 083 / H62 plan §4, steps 3–9 and 11): the tree,
//! the root candidates of a monorepo, the bounded read set, the rules that decide `kind` and
//! `builder`, the port, the variables (names only), what the app wants (a database, a cache), the
//! findings and the next actions. Locating the repository, pinning its ref and the target's
//! compatibility (steps 1, 2 and 10) are the `deploy-flow` plugin's.
//!
//! Every read goes through a [`BudgetTree`]: at most 40 files and 2 MiB, 256 KiB a file, 10 s.
//! Lock files count by name and are never read; the sample variables file is parsed as it is read
//! and its text is never kept.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::budget::{Budget, BudgetTree, ReadStats};
use crate::finding::{Finding, Level, Next};
use crate::generate;
use crate::lang::{self, VERSION_FILES, View};
use crate::manifest::{self, MANIFESTS, PackageJson};
use crate::plan::BuildPlan;
use crate::presets::{self, Detection, EndState, Evidence, Facts, Part, Preset};
use crate::sample_env::{self, SAMPLE_FILES, SAMPLE_MAX_BYTES, SampleEnv};
use crate::tree::{EntryKind, FileTree, TreeError};

/// The most entries of the tree listed.
pub const TREE_LIMIT: usize = 5_000;
/// The most root candidates listed.
pub const ROOTS_MAX: usize = 20;
/// The deepest directory that may be a root (the repository's root is 0).
pub const ROOT_DEPTH_MAX: usize = 3;
/// The stack files, in the order the first is taken.
pub const STACK_FILES: &[&str] = &[
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];
/// Files that make a directory a monorepo's root.
const MONOREPO_FILES: &[&str] = &["pnpm-workspace.yaml", "turbo.json", "nx.json", "lerna.json"];
/// Directories never looked into.
const IGNORED: &[&str] = &[
    "node_modules",
    ".git",
    "vendor",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".output",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    "coverage",
];

/// What is deployed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A process.
    App,
    /// Files served as they are.
    Static,
    /// Several services from a stack file.
    Stack,
    /// An image someone else built.
    Image,
}

/// How it is built (H11's strategies).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Builder {
    /// From the build plan the detector wrote.
    Detect,
    /// From the repository's Dockerfile.
    Dockerfile,
    /// Built files (or the files as they are) served by the static server.
    Static,
    /// Each service of the stack file.
    Stack,
    /// Nothing to build.
    Image,
}

/// A directory that may be deployed on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Root {
    /// The path from the repository's root (`""` is the root).
    pub path: String,
    /// It has a start command, a framework, a Dockerfile or a stack file.
    pub runnable: bool,
    /// The framework preset it matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
    /// Its language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

/// Where a variable's name came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VariableSource {
    /// The sample variables file.
    Sample,
    /// The framework preset (a value the platform generates).
    Preset,
}

/// A variable the app needs, by name (never its value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variable {
    /// The name.
    pub name: String,
    /// It must be given before the app starts.
    pub required: bool,
    /// The sample gives a usable default.
    pub has_default: bool,
    /// The name looks like a secret's.
    pub secret_like: bool,
    /// Where the name came from.
    pub source: VariableSource,
    /// What provides it once attached (`database`, `cache`): a reference, not a value to give.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provided_by: Option<String>,
}

/// Something the app seems to want attached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Want {
    /// `database` or `cache`.
    pub kind: String,
    /// `postgres`, `mysql`, `mongodb` or `redis`.
    pub engine: String,
    /// The dependency and variable names that said so.
    pub because: Vec<String>,
}

/// What the detector concluded about a repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Analysis {
    /// What is deployed; `None` when nothing tells.
    #[serde(default)]
    pub kind: Option<Kind>,
    /// How it is built.
    #[serde(default)]
    pub builder: Option<Builder>,
    /// How it may be built: its `Dockerfile` when the directory has one, the detector's Dockerfile
    /// when the plan gives one (a language it builds, a start command), the static server when the
    /// plan has an output directory (a static framework's build, or an `index.html`); and always
    /// the rules' own builder. None for a stack, an image or a layout nothing decided.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub builders: Vec<Builder>,
    /// The builder the rules decided, when a builder was asked ([`Options::builder`]) and taken:
    /// `builder` is then the one asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_builder: Option<Builder>,
    /// The framework preset chosen.
    #[serde(default)]
    pub framework: Option<String>,
    /// The preset evaluation of the chosen root.
    pub preset: Detection,
    /// The directory deployed (`""` = the repository's root); `None` until one is picked.
    #[serde(default)]
    pub root: Option<String>,
    /// The directories that could be deployed, runnable ones first (at most [`ROOTS_MAX`]).
    pub roots: Vec<Root>,
    /// More candidates exist than are listed.
    pub roots_truncated: bool,
    /// The repository declares workspaces (or a monorepo tool).
    pub monorepo: bool,
    /// How to build and start it.
    pub plan: BuildPlan,
    /// The port it listens on.
    #[serde(default)]
    pub port: Option<u16>,
    /// The variables it names.
    pub variables: Vec<Variable>,
    /// What it seems to want attached.
    pub wants: Vec<Want>,
    /// What stops or worries a deploy.
    pub findings: Vec<Finding>,
    /// What the caller supplies next (`ready` when nothing).
    pub next_actions: Vec<Next>,
    /// File → what it decided.
    pub evidence: Vec<Evidence>,
    /// What was read.
    pub read: ReadStats,
    /// A stack's files, when it is one ([`StackFiles`]). Not on the wire: the evidence names the
    /// stack file, and the deploy flow reads them (spec 083 / H62).
    #[serde(skip)]
    pub stack_files: Option<StackFiles>,
}

/// A stack's files, each by its path from the repository's root: what the deploy flow reads its
/// services from (spec 083 / H62), within what is left of the detection's budget
/// ([`Budget::left`](crate::Budget::left)). The detector itself reads none of them for a stack but
/// the sample file, of which it keeps the names only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackFiles {
    /// The stack file (`compose.yaml`, …).
    pub compose: String,
    /// The `.env` beside it, when the listing has one: Compose reads its values for the file's
    /// `${…}`.
    pub dotenv: Option<String>,
    /// The sample variables file beside it (`.env.example`, …), when there is one.
    pub sample: Option<String>,
}

/// Whether `finding` keeps a detection from `ready`: a blocker, or a manifest or a file the
/// detection could not read. The one rule, kept here: [`analyze`] decides `next_actions` by it, and
/// a caller that asks whether a detection is sure of what it read ([`Analysis::not_ready`]) asks
/// it, never a list of codes of its own.
#[must_use]
pub fn keeps_from_ready(finding: &Finding) -> bool {
    finding.is_blocker()
        || finding.code == "detect.manifest_unreadable"
        || finding.code == "detect.file_unreadable"
}

impl Analysis {
    /// Takes the builder asked ([`Options::builder`]) as the caller's setting, not a choice the
    /// detection refuses: a resource's build strategy, which builds as the rules say when this
    /// directory does not offer it. `detect.builder_unavailable` is left out, and so is `set_build`
    /// when no other finding asks for it (`ready` when nothing else is left).
    ///
    /// Where the directory's own builder is its Dockerfile, the refusal stays, as a warning. The
    /// Dockerfile's plan is empty (the Dockerfile builds and starts it), so the strategy builds
    /// with only the resource's own commands: `detect` with a start command writes a Dockerfile
    /// with no install step.
    pub fn accept_builder_asked(&mut self) {
        let refused = |f: &Finding| f.code == "detect.builder_unavailable" && f.is_blocker();
        if !self.findings.iter().any(refused) {
            return;
        }
        if self.builder == Some(Builder::Dockerfile) {
            for f in self.findings.iter_mut().filter(|f| refused(f)) {
                f.level = Level::Warning;
                // A static site is served from an output directory, a setting and not a command.
                let needs = if f.subject == "static" {
                    "set `output_dir` and the commands the build needs"
                } else {
                    "set each command the build needs"
                };
                f.fix = format!(
                    "This directory has its own Dockerfile, which the `{}` strategy does not build \
                     from: the build runs only the resource's own commands, with no install step \
                     unless one is set. Set the strategy to `dockerfile` to build from it, or \
                     {needs}.",
                    f.subject
                );
            }
        } else {
            self.findings.retain(|f| !refused(f));
        }
        if self
            .findings
            .iter()
            .any(|f| f.next == Some(Next::SetBuild) && keeps_from_ready(f))
        {
            return;
        }
        self.next_actions.retain(|n| *n != Next::SetBuild);
        if self.next_actions.is_empty() {
            self.next_actions.push(Next::Ready);
        }
    }

    /// The resource's settings give the strategy what it builds with beside the directory's own
    /// Dockerfile (an install command for `detect`, an output directory for `static`), so the
    /// warning [`Analysis::accept_builder_asked`] leaves there is said as information only. The
    /// caller knows the settings; nothing else changes.
    pub fn accept_builder_settings(&mut self) {
        for f in self
            .findings
            .iter_mut()
            .filter(|f| f.code == "detect.builder_unavailable" && f.level == Level::Warning)
        {
            f.level = Level::Info;
        }
    }

    /// The findings that keep this detection from `ready` ([`keeps_from_ready`]), each as
    /// `code (subject)`.
    #[must_use]
    pub fn not_ready(&self) -> Vec<String> {
        self.findings
            .iter()
            .filter(|f| keeps_from_ready(f))
            .map(|f| format!("{} ({})", f.code, f.subject))
            .collect()
    }

    /// What this detection asked to read and did not: the read budget spent (`detect.budget_spent`,
    /// with the part that ran out), and each file it asked for that was skipped as larger than a
    /// read allows, unless a finding names it already (a manifest skipped so is
    /// `detect.manifest_unreadable`). Each as `code (subject)`, a skipped file as `read.skipped
    /// (<path>)`. Not part of `ready`: a deploy flow shows the warning in its plan, which a person
    /// confirms; a caller that writes what the detection makes without a review (`ever-one build
    /// eject`) refuses on it, since a reading that missed a file the detector wanted (a version
    /// file, the sample variables) may make a Dockerfile that builds something other than the
    /// folder.
    #[must_use]
    pub fn read_short(&self) -> Vec<String> {
        let spent = self
            .findings
            .iter()
            .filter(|f| f.code == "detect.budget_spent")
            .map(|f| format!("{} ({})", f.code, f.subject));
        let skipped = self
            .read
            .skipped
            .iter()
            .filter(|path| !self.findings.iter().any(|f| f.subject == **path))
            .map(|path| format!("read.skipped ({path})"));
        spent.chain(skipped).collect()
    }
}

/// What a caller already decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// The directory to deploy (`""` or `.` for the root).
    pub root: Option<String>,
    /// The port, when the person chose one.
    pub port: Option<u16>,
    /// How to build it, when the person chose (spec 083 / H62): one of [`Analysis::builders`] in
    /// place of the rules' builder, with the kind, the plan and the port that follow from it. One
    /// the directory cannot be built by is a blocker (`detect.builder_unavailable`), and the rules'
    /// builder stays.
    pub builder: Option<Builder>,
    /// The read budget.
    pub budget: Budget,
}

fn ignored(path: &str) -> bool {
    path.split('/').any(|seg| IGNORED.contains(&seg))
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn depth(dir: &str) -> usize {
    if dir.is_empty() {
        0
    } else {
        dir.matches('/').count() + 1
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn is_root_marker(name: &str) -> bool {
    MANIFESTS.contains(&name)
        || name == "Dockerfile"
        || name == "index.html"
        || STACK_FILES.contains(&name)
}

/// The files of `dir`, relative to it.
fn under(files: &BTreeSet<String>, dir: &str) -> BTreeSet<String> {
    if dir.is_empty() {
        return files.clone();
    }
    let prefix = format!("{dir}/");
    files
        .iter()
        .filter_map(|f| f.strip_prefix(&prefix).map(str::to_owned))
        .collect()
}

fn python_entry(files: &BTreeSet<String>) -> bool {
    ["manage.py", "main.py", "app.py", "wsgi.py", "app/main.py"]
        .iter()
        .any(|f| files.contains(*f))
}

fn go_main(files: &BTreeSet<String>) -> bool {
    files.contains("main.go")
        || files.iter().any(|f| {
            f.starts_with("cmd/") && f.ends_with("/main.go") && f.matches('/').count() == 2
        })
}

/// Reads through the budget, keeping each text once.
struct Reader<'a> {
    tree: &'a BudgetTree<'a>,
    cache: BTreeMap<String, Option<String>>,
    stopped: bool,
    evidence: Vec<Evidence>,
    /// The files the tree lists that could not be opened or read, with the system's reason: each is
    /// a finding, never an absent file.
    unopened: Vec<(String, String)>,
}

impl<'a> Reader<'a> {
    fn new(tree: &'a BudgetTree<'a>) -> Self {
        Self {
            tree,
            cache: BTreeMap::new(),
            stopped: false,
            evidence: Vec::new(),
            unopened: Vec::new(),
        }
    }

    /// Notes a file that could not be opened or read.
    fn note_unopened(&mut self, path: &str, why: String) {
        self.evidence.push(Evidence {
            file: path.to_owned(),
            decided: "skipped: could not be read".to_owned(),
            part: None,
        });
        if !self.unopened.iter().any(|(p, _)| p == path) {
            self.unopened.push((path.to_owned(), why));
        }
    }

    /// Whether `path` could not be opened or read.
    fn was_unopened(&self, path: &str) -> bool {
        self.unopened.iter().any(|(p, _)| p == path)
    }

    /// The text at `path`; `None` when absent, too large, or past the budget.
    async fn text(&mut self, path: &str, max: u64) -> Result<Option<String>, TreeError> {
        if let Some(known) = self.cache.get(path) {
            return Ok(known.clone());
        }
        if self.stopped {
            return Ok(None);
        }
        let text = match self.tree.read(path, max).await {
            Ok(bytes) => bytes.map(|b| String::from_utf8_lossy(&b).into_owned()),
            Err(TreeError::TooLarge { limit, .. }) => {
                self.evidence.push(Evidence {
                    file: path.to_owned(),
                    decided: format!("skipped: larger than {limit} bytes"),
                    part: None,
                });
                None
            }
            Err(TreeError::Budget(_)) => {
                self.stopped = true;
                None
            }
            Err(TreeError::Unreadable { why, .. }) => {
                self.note_unopened(path, why);
                None
            }
            Err(e) => return Err(e),
        };
        self.cache.insert(path.to_owned(), text.clone());
        Ok(text)
    }

    /// Reads the sample variables file at `path` and keeps only its names: the text itself is
    /// never cached or returned.
    async fn sample(&mut self, path: &str) -> Result<Option<SampleEnv>, TreeError> {
        if self.stopped {
            return Ok(None);
        }
        match self.tree.read(path, SAMPLE_MAX_BYTES).await {
            Ok(bytes) => Ok(bytes.map(|b| sample_env::parse(&String::from_utf8_lossy(&b)))),
            Err(TreeError::TooLarge { limit, .. }) => {
                self.evidence.push(Evidence {
                    file: path.to_owned(),
                    decided: format!("skipped: larger than {limit} bytes"),
                    part: None,
                });
                Ok(None)
            }
            Err(TreeError::Budget(_)) => {
                self.stopped = true;
                Ok(None)
            }
            Err(TreeError::Unreadable { why, .. }) => {
                self.note_unopened(path, why);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

const PER_FILE: u64 = 256 * 1024;

/// What one candidate directory is, from its files and at most its `package.json`.
async fn assess(
    reader: &mut Reader<'_>,
    files: &BTreeSet<String>,
    dir: &str,
    presets: &[Preset],
) -> Result<Root, TreeError> {
    let here = under(files, dir);
    let mut root = Root {
        path: dir.to_owned(),
        runnable: false,
        framework: None,
        language: None,
    };
    if here.contains("Dockerfile") || STACK_FILES.iter().any(|f| here.contains(*f)) {
        root.runnable = true;
    }
    if here.contains("package.json") {
        root.language = Some("node".into());
        if let Some(text) = reader.text(&join(dir, "package.json"), PER_FILE).await? {
            let pkg = manifest::package_json(&text).unwrap_or_default();
            let facts = Facts {
                files: here.clone(),
                texts: BTreeMap::from([("package.json".to_owned(), text)]),
                prefix: String::new(),
            };
            root.framework = presets::evaluate(&facts, presets).chosen;
            root.runnable |= pkg.scripts.contains_key("start")
                || pkg.scripts.contains_key("start:prod")
                || root.framework.is_some();
        }
    } else if ["pyproject.toml", "requirements.txt", "Pipfile"]
        .iter()
        .any(|f| here.contains(*f))
    {
        root.language = Some("python".into());
        root.runnable |= python_entry(&here);
    } else if here.contains("go.mod") {
        root.language = Some("go".into());
        root.runnable |= go_main(&here);
    } else if let Some(lang) = MANIFESTS
        .iter()
        .find(|m| here.contains(**m))
        .and_then(|m| manifest::language_of(m))
    {
        root.language = Some(lang.into());
    } else if here.contains("index.html") {
        root.language = Some("static".into());
        root.runnable = true;
    }
    Ok(root)
}

/// Whether a read manifest is one the detector understands.
fn parses(name: &str, text: &str) -> bool {
    match name {
        "package.json" => manifest::package_json(text).is_some(),
        "pyproject.toml" => manifest::pyproject(text).is_some(),
        "Pipfile" => manifest::pipfile(text).is_some(),
        "Cargo.toml" => text.parse::<toml::Table>().is_ok(),
        "composer.json" | "deno.json" => serde_json::from_str::<serde_json::Value>(text).is_ok(),
        // Line-based manifests: any text that decoded.
        _ => !text.contains('�'),
    }
}

/// The manifest of a directory (by its name there) that lists the dependency `dep`, from the texts
/// read: `package.json`, the Python manifests, `go.mod`.
fn dependency_file(
    texts: &BTreeMap<String, String>,
    pkg: Option<&manifest::PackageJson>,
    dep: &str,
) -> Option<&'static str> {
    if pkg.is_some_and(|p| p.dependencies.contains(dep)) {
        return Some("package.json");
    }
    let lists = |name: &str| -> bool {
        let Some(text) = texts.get(name) else {
            return false;
        };
        match name {
            "requirements.txt" => manifest::requirements(text).contains(dep),
            "pyproject.toml" => {
                manifest::pyproject(text).is_some_and(|p| p.dependencies.contains(dep))
            }
            "Pipfile" => manifest::pipfile(text).is_some_and(|(d, _)| d.contains(dep)),
            "go.mod" => manifest::go_mod(text).requires.contains(dep),
            _ => false,
        }
    };
    ["requirements.txt", "pyproject.toml", "Pipfile", "go.mod"]
        .into_iter()
        .find(|name| lists(name))
}

/// Engines the app seems to want, from dependency and variable names only.
fn wants(deps: &BTreeSet<String>, names: &[String]) -> Vec<Want> {
    const BY_DEPENDENCY: &[(&str, &str, &str)] = &[
        ("pg", "database", "postgres"),
        ("postgres", "database", "postgres"),
        ("pg-promise", "database", "postgres"),
        ("psycopg", "database", "postgres"),
        ("psycopg2", "database", "postgres"),
        ("psycopg2-binary", "database", "postgres"),
        ("psycopg-binary", "database", "postgres"),
        ("asyncpg", "database", "postgres"),
        ("github.com/lib/pq", "database", "postgres"),
        ("github.com/jackc/pgx/v5", "database", "postgres"),
        ("mysql2", "database", "mysql"),
        ("mysql", "database", "mysql"),
        ("pymysql", "database", "mysql"),
        ("mysqlclient", "database", "mysql"),
        ("mongoose", "database", "mongodb"),
        ("mongodb", "database", "mongodb"),
        ("pymongo", "database", "mongodb"),
        ("motor", "database", "mongodb"),
        ("ioredis", "cache", "redis"),
        ("redis", "cache", "redis"),
        ("@redis/client", "cache", "redis"),
    ];
    let mut out: Vec<Want> = Vec::new();
    let mut add = |kind: &str, engine: &str, because: String| match out
        .iter_mut()
        .find(|w| w.engine == engine)
    {
        Some(w) => {
            if !w.because.contains(&because) {
                w.because.push(because);
            }
        }
        None => out.push(Want {
            kind: kind.to_owned(),
            engine: engine.to_owned(),
            because: vec![because],
        }),
    };
    for (dep, kind, engine) in BY_DEPENDENCY {
        if deps.contains(*dep) {
            add(kind, engine, format!("dependency {dep}"));
        }
    }
    for name in names {
        if let Some((kind, engine)) = provided(name) {
            add(kind, engine, format!("variable {name}"));
        }
    }
    out
}

/// What attachment provides a variable by its name (`DATABASE_URL` → a Postgres database).
fn provided(name: &str) -> Option<(&'static str, &'static str)> {
    let upper = name.to_ascii_uppercase();
    if upper == "DATABASE_URL"
        || upper.starts_with("POSTGRES_")
        || matches!(
            upper.as_str(),
            "PGHOST" | "PGPORT" | "PGUSER" | "PGPASSWORD" | "PGDATABASE"
        )
    {
        Some(("database", "postgres"))
    } else if upper.starts_with("MYSQL_") {
        Some(("database", "mysql"))
    } else if upper.starts_with("MONGO") {
        Some(("database", "mongodb"))
    } else if upper == "REDIS_URL" || upper.starts_with("REDIS_") {
        Some(("cache", "redis"))
    } else {
        None
    }
}

fn blocker(code: &str, subject: &str, fix: &str, next: Next) -> Finding {
    Finding::blocker(code, subject, fix).with_next(next)
}

/// A builder's name, as the wire says it.
const fn builder_name(builder: Builder) -> &'static str {
    match builder {
        Builder::Detect => "detect",
        Builder::Dockerfile => "dockerfile",
        Builder::Static => "static",
        Builder::Stack => "stack",
        Builder::Image => "image",
    }
}

/// Detects what the repository in `tree` is (spec 083 / H62 plan §4).
///
/// # Errors
/// The tree's source errors (a host that fails); a source without a file API is not an error but
/// the finding `detect.no_file_api`.
pub async fn analyze(
    tree: &dyn FileTree,
    presets: &[Preset],
    options: &Options,
) -> Result<Analysis, TreeError> {
    let budget = BudgetTree::new(tree, options.budget);
    let listing = budget.list(TREE_LIMIT).await;
    listed(&budget, listing, presets, options).await
}

/// Continue detection after checking higher priority files. Use the same
/// budget and listing throughout, including when a file belongs to another kind.
///
/// # Errors
/// As for [`analyze`]. A host without a file API produces a finding.
#[allow(
    clippy::too_many_lines,
    reason = "one pass over the plan's steps, in their order"
)]
pub async fn listed(
    budget: &BudgetTree<'_>,
    listing: Result<crate::Listing, TreeError>,
    presets: &[Preset],
    options: &Options,
) -> Result<Analysis, TreeError> {
    let mut out = Analysis::default();
    let listing = match listing {
        Ok(listing) => listing,
        Err(TreeError::Unsupported(_)) => {
            out.findings.push(blocker(
                "detect.no_file_api",
                "repository",
                "This host cannot show files: give the build and start commands, or add a Dockerfile.",
                Next::SetBuild,
            ));
            out.next_actions = vec![Next::SetBuild];
            out.read = budget.stats();
            return Ok(out);
        }
        Err(e) => return Err(e),
    };
    let files: BTreeSet<String> = listing
        .entries
        .into_iter()
        .filter(|e| e.kind == EntryKind::File && !ignored(&e.path))
        .map(|e| e.path)
        .collect();
    let dirs = crate::tree::dirs_of(&files);
    let mut reader = Reader::new(budget);
    let mut evidence: Vec<Evidence> = Vec::new();

    // Step 4: the roots.
    let mut candidates: Vec<String> = files
        .iter()
        .filter(|f| is_root_marker(manifest::file_name(f)))
        .map(|f| parent(f).to_owned())
        .filter(|d| depth(d) <= ROOT_DEPTH_MAX)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    candidates.sort_by(|a, b| (depth(a), a).cmp(&(depth(b), b)));
    out.roots_truncated = candidates.len() > ROOTS_MAX;
    candidates.truncate(ROOTS_MAX);
    let root_pkg: Option<PackageJson> = if files.contains("package.json") {
        reader
            .text("package.json", PER_FILE)
            .await?
            .and_then(|t| manifest::package_json(&t))
    } else {
        None
    };
    out.monorepo = root_pkg.as_ref().is_some_and(|p| p.workspaces)
        || MONOREPO_FILES.iter().any(|f| files.contains(*f));
    for dir in &candidates {
        out.roots
            .push(assess(&mut reader, &files, dir, presets).await?);
    }
    // Runnable first, then by depth and path.
    out.roots.sort_by(|a, b| {
        (!a.runnable, depth(&a.path), &a.path).cmp(&(!b.runnable, depth(&b.path), &b.path))
    });
    let wanted_root = options
        .root
        .as_deref()
        .map(|r| r.trim().trim_matches('/').trim_start_matches("./"))
        .map(|r| if r == "." { "" } else { r });
    let root: Option<String> = match wanted_root {
        Some(r) if r.is_empty() || dirs.contains(r) => {
            evidence.push(Evidence {
                file: r.to_owned(),
                decided: "root: chosen".into(),
                part: Some(Part::Root),
            });
            Some(r.to_owned())
        }
        Some(r) => {
            out.findings.push(blocker(
                "detect.root_missing",
                r,
                "The repository has no such directory: pick one of the roots listed.",
                Next::PickRoot,
            ));
            None
        }
        None if !out.monorepo && candidates.iter().any(String::is_empty) => Some(String::new()),
        None => {
            let runnable: Vec<&Root> = out
                .roots
                .iter()
                .filter(|r| r.runnable && !r.path.is_empty())
                .collect();
            match runnable.as_slice() {
                [only] => {
                    evidence.push(Evidence {
                        file: only.path.clone(),
                        decided: "root: the only directory that runs".into(),
                        part: Some(Part::Root),
                    });
                    Some(only.path.clone())
                }
                [] => Some(
                    candidates
                        .iter()
                        .find(|c| c.is_empty())
                        .or_else(|| candidates.first())
                        .cloned()
                        .unwrap_or_default(),
                ),
                _ => {
                    out.findings.push(blocker(
                        "detect.several_roots",
                        "repository",
                        "Several directories can be deployed: pick one.",
                        Next::PickRoot,
                    ));
                    None
                }
            }
        }
    };

    if let Some(root) = root.clone() {
        let here = under(&files, &root);
        let at = |name: &str| join(&root, name);
        let outer_files: BTreeSet<String> = if root.is_empty() {
            BTreeSet::new()
        } else {
            files.iter().filter(|f| !f.contains('/')).cloned().collect()
        };
        let mut texts: BTreeMap<String, String> = BTreeMap::new();
        let mut outer_texts: BTreeMap<String, String> = BTreeMap::new();

        // Step 5: the read set, in order.
        let stack = STACK_FILES.iter().find(|f| here.contains(**f)).copied();
        if here.contains("Dockerfile")
            && let Some(t) = reader.text(&at("Dockerfile"), PER_FILE).await?
        {
            texts.insert("Dockerfile".into(), t);
        }
        let mut unreadable: Vec<String> = Vec::new();
        for name in [
            "package.json",
            "pyproject.toml",
            "requirements.txt",
            "Pipfile",
            "go.mod",
            "Cargo.toml",
            "Gemfile",
            "composer.json",
            "mix.exs",
            "deno.json",
        ] {
            if !here.contains(name) {
                continue;
            }
            // Read and understood, or said: a manifest skipped for its size, past the budget or
            // not valid is never taken for an absent one.
            match reader.text(&at(name), PER_FILE).await? {
                Some(t) if parses(name, &t) => {
                    texts.insert(name.into(), t);
                }
                _ => unreadable.push(name.to_owned()),
            }
        }
        for name in VERSION_FILES {
            if here.contains(*name) {
                if let Some(t) = reader.text(&at(name), PER_FILE).await? {
                    texts.insert((*name).into(), t);
                }
            } else if outer_files.contains(*name)
                && let Some(t) = reader.text(name, PER_FILE).await?
            {
                outer_texts.insert((*name).into(), t);
            }
        }
        for name in presets::wanted(&here, presets) {
            if !texts.contains_key(&name)
                && !unreadable.contains(&name)
                && let Some(t) = reader.text(&at(&name), PER_FILE).await?
            {
                texts.insert(name, t);
            }
        }
        let sample_file = SAMPLE_FILES.iter().find(|f| here.contains(**f)).copied();
        let sample = match sample_file {
            Some(name) => reader.sample(&at(name)).await?,
            None => None,
        };
        let procfile = if here.contains("Procfile") {
            match reader
                .text(&at("Procfile"), PER_FILE)
                .await?
                .map(|t| lang::procfile_web(&t))
            {
                Some(Ok(web)) => web,
                Some(Err(_)) => {
                    evidence.push(Evidence {
                        file: at("Procfile"),
                        decided:
                            "the web command is not used: too long, or it holds a control character"
                                .into(),
                        part: Some(Part::Build),
                    });
                    None
                }
                None => None,
            }
        } else {
            None
        };

        // The presets.
        let facts = Facts {
            files: here.clone(),
            texts: texts.clone(),
            prefix: if root.is_empty() {
                String::new()
            } else {
                format!("{root}/")
            },
        };
        let detection = presets::evaluate(&facts, presets);
        let preset = detection
            .chosen
            .as_deref()
            .and_then(|id| presets::find(presets, id));
        let view = View {
            files: &here,
            texts: &texts,
            outer_files: &outer_files,
            outer_texts: &outer_texts,
        };
        let pkg = texts
            .get("package.json")
            .and_then(|t| manifest::package_json(t));
        let has_python = ["pyproject.toml", "requirements.txt", "Pipfile"]
            .iter()
            .any(|f| here.contains(*f));
        let other_manifest = MANIFESTS
            .iter()
            .find(|m| here.contains(**m))
            .and_then(|m| manifest::language_of(m));

        // Step 6: the rules, first match decides.
        let (kind, builder) = if let Some(file) = stack {
            evidence.push(Evidence {
                file: at(file),
                decided: "kind stack: a stack file at the root".into(),
                part: Some(Part::Kind),
            });
            out.stack_files = Some(StackFiles {
                compose: at(file),
                dotenv: here.contains(".env").then(|| at(".env")),
                sample: sample_file.map(at),
            });
            (Some(Kind::Stack), Some(Builder::Stack))
        } else if here.contains("Dockerfile") {
            evidence.push(Evidence {
                file: at("Dockerfile"),
                decided: "builder dockerfile".into(),
                part: Some(Part::Kind),
            });
            (Some(Kind::App), Some(Builder::Dockerfile))
        } else if let Some(p) = preset {
            if p.end_state == EndState::Static {
                (Some(Kind::Static), Some(Builder::Static))
            } else {
                (Some(Kind::App), Some(Builder::Detect))
            }
        } else if let Some(lang) = other_manifest {
            evidence.push(Evidence {
                file: at(MANIFESTS
                    .iter()
                    .find(|m| here.contains(**m))
                    .copied()
                    .unwrap_or("")),
                decided: format!("kind app: a {lang} manifest"),
                part: Some(Part::Kind),
            });
            (Some(Kind::App), Some(Builder::Detect))
        } else if here.contains("index.html") {
            evidence.push(Evidence {
                file: at("index.html"),
                decided: "kind static: an index.html and no build".into(),
                part: Some(Part::Kind),
            });
            (Some(Kind::Static), Some(Builder::Static))
        } else {
            out.findings.push(blocker(
                "detect.unknown_layout",
                if root.is_empty() { "repository" } else { root.as_str() },
                "Nothing here says how to build or start it: give the build and start commands, or add a Dockerfile.",
                Next::SetBuild,
            ));
            (None, None)
        };

        // The plan, by language.
        let mut plan = if kind.is_none() || kind == Some(Kind::Stack) {
            BuildPlan::default()
        } else if here.contains("package.json") {
            lang::node(&view, pkg.as_ref(), preset)
        } else if has_python {
            lang::python(&view, preset)
        } else if here.contains("go.mod") {
            lang::go(&view)
        } else if let Some(language) = other_manifest {
            lang::other(language, &view).unwrap_or_else(|| BuildPlan {
                language: Some(language.into()),
                warnings: vec![format!(
                    "{language} is recognised but not built by the detector yet: give the build and start commands"
                )],
                ..BuildPlan::default()
            })
        } else if builder == Some(Builder::Dockerfile) {
            // The Dockerfile builds and starts it: never the static server's plan, nor its port.
            // With no EXPOSE (and no PORT) it is an app with no port, a worker: no route.
            BuildPlan::default()
        } else {
            lang::static_files()
        };
        if let Some(web) = procfile {
            evidence.push(Evidence {
                file: at("Procfile"),
                decided: "start: the Procfile's web process".into(),
                part: Some(Part::Build),
            });
            plan.start = Some(web);
        }

        // How it may be built: its Dockerfile when the directory has one; the detector's Dockerfile
        // and the static server only when the plan builds that way (a start command; an output
        // directory, of a language's build or of an `index.html`), so each builder offered gives a
        // build. The rules' own builder is always listed: what its plan lacks is said as for any
        // plan. The builder the person asked for in its place: the kind follows (a static site, or
        // an app), and so do the plan and the port below.
        if matches!(kind, Some(Kind::App | Kind::Static)) {
            let serves = generate::serving(&plan, presets)
                .is_some_and(|s| generate::static_site(&plan, &s).is_ok())
                && (other_manifest.is_some() || here.contains("index.html"));
            let generates = other_manifest.is_some() && generate::dockerfile(&plan).is_ok();
            out.builders = [
                (here.contains("Dockerfile"), Builder::Dockerfile),
                (generates, Builder::Detect),
                (serves, Builder::Static),
            ]
            .into_iter()
            .filter_map(|(may, b)| (may || builder == Some(b)).then_some(b))
            .collect();
        }
        let (kind, builder) = match (options.builder, kind, builder) {
            (Some(asked), Some(_), Some(rules)) if out.builders.contains(&asked) => {
                out.detected_builder = Some(rules);
                if asked == rules {
                    (kind, builder)
                } else {
                    evidence.push(Evidence {
                        file: String::new(),
                        decided: format!(
                            "builder {}: chosen, in place of {}",
                            builder_name(asked),
                            builder_name(rules)
                        ),
                        part: Some(Part::Kind),
                    });
                    let kind = if asked == Builder::Static {
                        Kind::Static
                    } else {
                        Kind::App
                    };
                    (Some(kind), Some(asked))
                }
            }
            (Some(asked), Some(found), _) => {
                out.findings.push(blocker(
                    "detect.builder_unavailable",
                    builder_name(asked),
                    match (found, asked) {
                        (Kind::Stack, _) => {
                            "A stack is built from its stack file: drop the builder asked for."
                        }
                        (_, Builder::Dockerfile) => {
                            "There is no Dockerfile here to build from: pick another builder, or add one."
                        }
                        (_, Builder::Detect) if other_manifest.is_none() => {
                            "No manifest here names a language to build from: pick another builder."
                        }
                        (_, Builder::Detect) => {
                            "The detector writes no Dockerfile for it (no start command found, or a language it does not build yet): pick another builder."
                        }
                        (_, Builder::Static) => {
                            "Nothing here is served as a static site (no output directory, no index.html): pick another builder."
                        }
                        _ => "It cannot be built that way here: pick another builder.",
                    },
                    Next::SetBuild,
                ));
                (kind, builder)
            }
            _ => (kind, builder),
        };
        if builder == Some(Builder::Dockerfile) {
            // The Dockerfile builds and starts it.
            plan.install = None;
            plan.build = None;
            plan.start = None;
            plan.static_output = None;
            plan.warnings.clear();
        }
        if out.detected_builder.is_some() && builder == Some(Builder::Static) {
            // Asked for a static site: the static server starts it, never the app's own start
            // command.
            plan.start = None;
        }
        if let Some(manager) = &plan.package_manager {
            for lock in [
                "package-lock.json",
                "npm-shrinkwrap.json",
                "pnpm-lock.yaml",
                "yarn.lock",
                "bun.lockb",
                "bun.lock",
                "poetry.lock",
                "uv.lock",
                "Pipfile.lock",
            ] {
                if here.contains(lock) || outer_files.contains(lock) {
                    let file = if here.contains(lock) {
                        at(lock)
                    } else {
                        lock.to_owned()
                    };
                    evidence.push(Evidence {
                        file,
                        decided: format!("package manager {manager} (the lock file is never read)"),
                        part: Some(Part::Build),
                    });
                }
            }
        }

        // Step 7: the port.
        let expose = texts
            .get("Dockerfile")
            .and_then(|t| lang::dockerfile_expose(t));
        let preset_port = preset.and_then(|p| p.server.as_ref()).and_then(|s| s.port);
        let language_port = plan.language.as_deref().and_then(lang::default_port);
        let sample_port = sample.as_ref().and_then(|s| s.port);
        let sample_at = sample_file.map(&at).unwrap_or_default();
        let port: Option<(u16, String, &str)> = match (options.port, kind) {
            (Some(p), _) => Some((p, String::new(), "chosen")),
            (None, Some(Kind::Stack) | None) => None,
            (None, Some(Kind::Static)) => Some((8080, String::new(), "the static server")),
            // The Dockerfile's EXPOSE only when the Dockerfile builds it (another builder asked for
            // leaves it unused).
            (None, _) => expose
                .filter(|_| builder == Some(Builder::Dockerfile))
                .map(|p| (p, at("Dockerfile"), "its first EXPOSE"))
                .or_else(|| preset_port.map(|p| (p, String::new(), "the framework's default")))
                .or_else(|| sample_port.map(|p| (p, sample_at.clone(), "its PORT")))
                .or_else(|| language_port.map(|p| (p, String::new(), "the language's default"))),
        };
        if let Some((p, file, why)) = &port {
            evidence.push(Evidence {
                file: file.clone(),
                decided: format!("port {p}: {why}"),
                part: Some(Part::Port),
            });
        }
        out.port = port.map(|(p, _, _)| p);
        plan.port = out.port;
        if builder == Some(Builder::Dockerfile) && kind == Some(Kind::App) && out.port.is_none() {
            // A Dockerfile app with no port runs as a worker. Said, beside `pick_port`, which the
            // deploy screens do not show: such a folder is often a web server's image whose
            // `EXPOSE` is its base image's.
            out.findings.push(
                Finding::warning(
                    "detect.no_port",
                    at("Dockerfile"),
                    "No port was found: the app runs as a worker, with no address. An EXPOSE inherited from the base image is not read: give the port the app listens on to reach it.",
                )
                .with_next(Next::PickPort),
            );
        }

        // A manifest that could not be opened is said once, as such (below).
        for name in unreadable.iter().filter(|n| !reader.was_unopened(&at(n))) {
            let file = at(name);
            out.findings.push(
                Finding::warning(
                    "detect.manifest_unreadable",
                    file.clone(),
                    format!(
                        "`{file}` could not be read (larger than a read allows, past the read budget, or not valid): check the build and start commands."
                    ),
                )
                .with_next(Next::SetBuild),
            );
        }
        if let (Some(name), Some(found)) = (sample_file, sample.as_ref())
            && found.more > 0
        {
            out.findings.push(Finding::warning(
                "detect.variables_truncated",
                at(name),
                format!(
                    "{} variable names are listed, and {} more were not.",
                    found.variables.len(),
                    found.more
                ),
            ));
        }

        // Step 8: the variables (names only).
        if let (Some(name), Some(found)) = (sample_file, sample.as_ref()) {
            evidence.push(Evidence {
                file: at(name),
                decided: format!("variable names: {}", found.variables.len()),
                part: Some(Part::Variables),
            });
            out.variables
                .extend(found.variables.iter().map(|v| Variable {
                    name: v.name.clone(),
                    required: v.required,
                    has_default: v.has_default,
                    secret_like: v.secret_like,
                    source: VariableSource::Sample,
                    provided_by: None,
                }));
        }
        if let Some(p) = preset {
            for name in &p.generated_env {
                if !out.variables.iter().any(|v| &v.name == name) {
                    out.variables.push(Variable {
                        name: name.clone(),
                        required: false,
                        has_default: false,
                        secret_like: sample_env::secret_like(name),
                        source: VariableSource::Preset,
                        provided_by: None,
                    });
                }
            }
        }

        // Step 9: what it wants.
        let mut deps: BTreeSet<String> = pkg
            .as_ref()
            .map(|p| p.dependencies.clone())
            .unwrap_or_default();
        deps.extend(lang::python_dependencies(&view));
        if let Some(m) = texts.get("go.mod").map(|t| manifest::go_mod(t)) {
            deps.extend(m.requires);
        }
        let names: Vec<String> = out.variables.iter().map(|v| v.name.clone()).collect();
        out.wants = wants(&deps, &names);
        if kind == Some(Kind::Stack) {
            // A stack brings its own services: what they provide is part of the stack, not a want.
            out.wants.clear();
        }
        for v in &mut out.variables {
            v.provided_by = provided(&v.name)
                .filter(|(_, engine)| out.wants.iter().any(|w| w.engine == *engine))
                .map(|(kind, _)| kind.to_owned());
        }
        // The file each reason for a database came from (the deploy screen names it beside its
        // Database part): the manifest that lists the dependency, the sample variables file that
        // names the variable; none for a variable a preset knows.
        let sampled = |name: &str| {
            sample
                .as_ref()
                .is_some_and(|s| s.variables.iter().any(|v| v.name == name))
        };
        for want in out.wants.iter().filter(|w| w.kind == "database") {
            for because in &want.because {
                let file = match (
                    because.strip_prefix("dependency "),
                    because.strip_prefix("variable "),
                ) {
                    (Some(dep), _) => dependency_file(&texts, pkg.as_ref(), dep),
                    (None, Some(name)) => sample_file.filter(|_| sampled(name)),
                    (None, None) => None,
                };
                evidence.push(Evidence {
                    file: file.map(at).unwrap_or_default(),
                    decided: format!("database {}: {because}", want.engine),
                    part: Some(Part::Database),
                });
            }
        }

        out.kind = kind;
        out.builder = builder;
        out.framework = detection.chosen.clone();
        plan.framework.clone_from(&out.framework);
        evidence.extend(detection.evidence.iter().cloned());
        out.preset = detection;
        out.plan = plan;
        if here.contains("ever.yml") {
            evidence.push(Evidence {
                file: at("ever.yml"),
                decided: "an Ever Zero site (read by the Zero builder)".into(),
                part: Some(Part::Kind),
            });
        }
    }
    out.root = root;

    // Findings about the read itself, and the next actions. A file the tree lists that could not be
    // opened or read is said, never taken for an absent one.
    for (file, why) in &reader.unopened {
        out.findings.push(
            Finding::warning(
                "detect.file_unreadable",
                file.clone(),
                format!(
                    "could not be read: `{file}` ({why}); the detection went on without it: free it, or check the build and start commands."
                ),
            )
            .with_next(Next::SetBuild),
        );
    }
    evidence.append(&mut reader.evidence);
    out.read = budget.stats();
    if let Some(spent) = out.read.spent {
        out.findings.push(Finding::warning(
            "detect.budget_spent",
            spent.to_string(),
            "The detector stopped reading at its limit: check the build and start commands.",
        ));
    }
    if listing.truncated {
        out.findings.push(Finding::info(
            "detect.tree_truncated",
            "repository",
            format!("Only the first {TREE_LIMIT} entries were looked at."),
        ));
    }
    let mut next: Vec<Next> = Vec::new();
    for f in &out.findings {
        // A blocker's action, and an unreadable manifest's or file's: the detection is not
        // `ready`.
        if let Some(n) = f.next
            && keeps_from_ready(f)
            && !next.contains(&n)
        {
            next.push(n);
        }
    }
    if out
        .variables
        .iter()
        .any(|v| v.required && v.provided_by.is_none())
    {
        next.push(Next::SetVariable);
    }
    if out.root.is_some() && out.port.is_none() && matches!(out.kind, Some(Kind::App | Kind::Stack))
    {
        next.push(Next::PickPort);
    }
    if next.is_empty() {
        next.push(Next::Ready);
    }
    out.next_actions = next;
    out.evidence = evidence;
    Ok(out)
}
