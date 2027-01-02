//! The App package (spec 089 / H68, PR 6): what a build made, packed as S6 says.
//!
//! [`pack`] reads the App document with One's reader (a document with errors is never packed),
//! takes from it which folders of the build result make which part ([`Layout`]), checks the
//! packer's limits on the sizes before a byte is read (decision 38), and hands the files to the
//! shared `ever-app-package`, which writes the archives, the configuration, the manifest and the
//! digest (decision 35). One writes none of that again, so the Rust and the TypeScript packer reach
//! one digest for one build.
//!
//! **Where a file stands in the package.** Every name is relative to the folder of its part and
//! joined with `/` on every system:
//! - the worker part holds the files below the folder of `worker.entry`, so the entry stands in the
//!   archive as the file name of `worker.entry` (`dist/server/index.js` is `index.js`);
//! - the static files part holds the files below `worker.assets.dir` or `static.dir`;
//! - a migration is `<need>/<path below migrations.dir>`, and a file that `migrations.contract`
//!   names is a `contract` one.
//!
//! A folder of one part that lies below another's is packed once, in its own part.
//!
//! **Never in a package** (decision 37, T19): what version control keeps (left out without an
//! issue, and listed in [`Package::left_out`]), and, refused: an environment file, a private key or key store by its name, a link out of
//! its part's folder (a link to a file inside is packed as a copy, a link to a folder is not
//! followed), and a value that looks like a secret by the redaction's shapes and `secrets::looks`.
//! Such a value is an alarm: a person who says it is none clears it by its digest and a reason,
//! which the configuration then holds, and [`Package::cleared`] shows where it stands. An `expand`
//! migration whose SQL removes, renames or tightens is refused as `migration_mark` (decision 47).
//! A mark (decision 40, T20) must be declared for its file, stand where its context keeps its value
//! safe, and not be in a file that carries its own hash ([`check_marks`]); an installation fills
//! the marks ([`fill`]). The tools part waits for H69's builder (decision 39).

mod layout;
mod marks;
mod scan;
mod sql;
mod walk;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use ever_app_package::{
    MigrationFile, MigrationPhase, PackageBuild, PackageFile, PackageInput, PackageIssue,
    WrittenPackage, write_package,
};
use ever_one_app_document::AppIssueLevel;
use serde::Serialize;

pub use ever_app_package::{ClearedFinding, MarkContext, PackageConfig, PackageForm, PackageMark};
pub use layout::{Layout, Migrations, Worker, layout_of};
pub use marks::{
    Filled, MARK_IN_HASHED_FILE, MARK_LEFT, MARK_UNDECLARED, MARK_UNSAFE_PLACE, MARK_VALUE_UNSAFE,
    MarkedFile, VALUE_LIMIT, check_marks, encode, fill,
};

/// The build result is larger than the packer takes (decision 38). One's code.
pub const PACKAGE_TOO_LARGE: &str = "package_too_large";
/// The document names a file or folder that the build result does not have. One's code.
pub const FILE_MISSING: &str = "file_missing";
/// The shared crate's code for a build result that cannot be packed as it is.
pub const PACKAGE_UNSAFE: &str = "package_unsafe";
/// A file that is never in a package, or a value that looks like a secret (decision 37).
pub const SECRET_FOUND: &str = "secret_found";
/// A link that leads out of the folder of its part (decision 37).
pub const LINK_OUTSIDE: &str = "link_outside";
/// A migration whose mark says something else than its SQL does (decision 47).
pub const MIGRATION_MARK: &str = "migration_mark";

/// What the packer takes at most (decision 38). The target's own limits are its report's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Bytes of worker code.
    pub code_bytes: u64,
    /// Static files.
    pub static_files: usize,
    /// Bytes of every part together.
    pub all_bytes: u64,
}

impl Limits {
    /// 64 MiB of code, 100,000 static files, 2 GiB in all.
    pub const PACKER: Self = Self {
        code_bytes: 64 * 1024 * 1024,
        static_files: 100_000,
        all_bytes: 2 * 1024 * 1024 * 1024,
    };
}

/// What the build knows that the document does not say.
#[derive(Clone, Debug, Default)]
pub struct BuildFacts {
    /// The package's version, a label only (the digest names a release).
    pub version: String,
    /// The source commit; `None` for a folder.
    pub commit: Option<String>,
    /// The build strategy (`app` for the ones this packer packs).
    pub strategy: String,
    /// The framework adapter, when one made the result.
    pub adapter: Option<String>,
    /// Whether the same source gives the same package.
    pub repeatable: bool,
    /// The form to pack: one of `runtime.alternatives` (decision 36). `None` is the document's own.
    pub form: Option<PackageForm>,
    /// The image's digest, for the form `container`.
    pub image: Option<String>,
    /// The marks the build declared (decision 40).
    pub marks: Vec<PackageMark>,
}

/// A written package: its manifest, whose digest names it, and every part by its digest.
#[derive(Clone, Debug)]
pub struct Package {
    /// `sha256:` and 64 digits.
    pub digest: String,
    /// Bytes of the manifest.
    pub size: usize,
    /// The configuration, as it stands in the package.
    pub config: PackageConfig,
    /// The manifest's bytes.
    pub manifest: Vec<u8>,
    /// The configuration and every other part, by digest.
    pub parts: BTreeMap<String, Vec<u8>>,
    /// The alarms a person cleared that this build holds, each at its place, for the plan to show.
    pub cleared: Vec<PackIssue>,
    /// What the packer left out without an issue, for the build log to show.
    pub left_out: Vec<LeftOut>,
}

/// A file or folder of a part's folder that the packer left out without an issue.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LeftOut {
    /// Where it stands in the build result, written with `/`.
    pub path: String,
    /// Why: `version_control` for what version control keeps (`.git`, `.hg`, `.svn`, `.bzr`, a
    /// folder or the file a submodule leaves).
    pub kind: &'static str,
}

/// Why a build result is not packed, at its place.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PackIssue {
    /// The stable code: the document's, the shared crate's or One's.
    pub code: &'static str,
    /// The shared crate's reason behind `package_unsafe` (`path_twice`, `not_a_file`, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// A path of the document, of the build result or of the package.
    pub path: String,
    /// The line in the file, for an alarm or a migration, from 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// What a person clears an alarm by: `sha256:` of the value, never the value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// What is wrong, in a sentence.
    pub message: String,
}

impl PackIssue {
    fn new(code: &'static str, path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code,
            reason: None,
            path: path.into(),
            line: None,
            digest: None,
            message: message.into(),
        }
    }

    fn unsafe_because(reason: &'static str, path: impl Into<String>, message: &str) -> Self {
        Self {
            reason: Some(reason),
            ..Self::new(PACKAGE_UNSAFE, path, message)
        }
    }

    fn of_package(found: &PackageIssue) -> Self {
        let code = found.code();
        Self {
            reason: (code == PACKAGE_UNSAFE).then_some(found.reason.name()),
            ..Self::new(code, found.path.clone(), found.to_string())
        }
    }
}

/// What [`pack`] gives instead of a package.
#[derive(Debug)]
pub enum PackError {
    /// What the build made cannot be packed: each reason at its place.
    Refused(Vec<PackIssue>),
    /// A file or folder could not be read; that says nothing about the package.
    Read {
        /// The file or folder.
        path: PathBuf,
        /// Why it could not be read.
        error: std::io::Error,
    },
}

impl fmt::Display for PackError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(issues) => {
                write!(out, "the build result is not packed:")?;
                for issue in issues {
                    write!(out, " {} at `{}`;", issue.code, issue.path)?;
                }
                Ok(())
            }
            Self::Read { path, error } => write!(out, "read {}: {error}", path.display()),
        }
    }
}

impl std::error::Error for PackError {}

/// Packs the build result at `result` as the App document `document` (its bytes, as they stand
/// in the repository) lays it out, with the alarms a person cleared written into the
/// configuration.
///
/// # Errors
/// [`PackError::Refused`] with every reason found (the document's errors first, alone), or
/// [`PackError::Read`] when a file cannot be read.
pub fn pack(
    result: &Path,
    document: &[u8],
    facts: &BuildFacts,
    cleared: &[ClearedFinding],
) -> Result<Package, PackError> {
    let read = ever_one_app_document::read_bytes(document);
    let errors: Vec<PackIssue> = read
        .issues
        .iter()
        .filter(|issue| issue.level == AppIssueLevel::Error)
        .map(|issue| PackIssue::new(issue.code.as_str(), &issue.path, &issue.message))
        .collect();
    if !errors.is_empty() {
        return Err(PackError::Refused(errors));
    }
    let Some(value) = read.value.as_ref() else {
        return Err(PackError::Refused(vec![PackIssue::new(
            "yaml_syntax",
            "",
            "The document could not be read.",
        )]));
    };
    let layout = layout_of(value, read.version, facts.form).map_err(PackError::Refused)?;
    pack_layout(result, document, &layout, facts, cleared, Limits::PACKER)
}

/// The files of one part: each name in the package, where it stands in the result, its bytes.
struct Part {
    files: Vec<(String, String, Vec<u8>)>,
}

impl Part {
    fn bytes(&self) -> u64 {
        self.files
            .iter()
            .map(|(_, _, bytes)| bytes.len() as u64)
            .sum()
    }

    /// The alarms in its files: those a person cleared go to `kept`, the others to `issues`.
    fn scan(
        &self,
        cleared: &[ClearedFinding],
        issues: &mut Vec<PackIssue>,
        kept: &mut Vec<PackIssue>,
    ) {
        for (_, at, bytes) in &self.files {
            for alarm in scan::alarms(bytes) {
                let message = format!(
                    "Line {} holds what looks like {}: if it is no secret, a person clears it by its digest.",
                    alarm.line, alarm.why
                );
                let is_cleared = cleared.iter().any(|c| c.digest == alarm.digest);
                let issue = PackIssue {
                    reason: Some(alarm.reason),
                    line: Some(alarm.line),
                    digest: Some(alarm.digest),
                    ..PackIssue::new(SECRET_FOUND, at.clone(), message)
                };
                if is_cleared {
                    kept.push(issue);
                } else {
                    issues.push(issue);
                }
            }
        }
    }

    fn package_files(&self) -> Vec<PackageFile<'_>> {
        self.files
            .iter()
            .map(|(name, _, bytes)| PackageFile {
                path: Cow::Borrowed(name.as_str()),
                bytes,
            })
            .collect()
    }
}

/// Packs the build result at `result` as `layout` says, `spec` being the document's bytes. [`pack`]
/// is this after the document was read; a caller that already holds the layout (the vectors' test,
/// an index over several forms) calls it directly.
///
/// # Errors
/// As [`pack`].
pub fn pack_layout(
    result: &Path,
    spec: &[u8],
    layout: &Layout,
    facts: &BuildFacts,
    cleared: &[ClearedFinding],
    limits: Limits,
) -> Result<Package, PackError> {
    let found = walk::gather(result, layout)?;
    let left_out = found.left_out;
    let mut issues = found.issues;
    if let Some(worker) = &layout.worker
        && !found.worker.iter().any(|file| file.name == worker.entry)
    {
        issues.push(PackIssue::new(
            FILE_MISSING,
            worker.entry_path(),
            "The build made no file where `worker.entry` points.",
        ));
    }
    let code = walk::size_of(&found.worker);
    let all = code + walk::size_of(&found.assets) + walk::size_of(&found.migrations);
    issues.extend(over_limits(
        code,
        found.assets.len(),
        all + spec.len() as u64,
        limits,
    ));
    if !issues.is_empty() {
        return Err(PackError::Refused(issues));
    }

    let parts = Parts {
        worker: walk::read(found.worker)?,
        assets: walk::read(found.assets)?,
        migrations: walk::read(found.migrations)?,
    };
    // A file that grew while it was read is judged by what was read.
    let code = parts.worker.bytes();
    let all = code + parts.assets.bytes() + parts.migrations.bytes() + spec.len() as u64;
    let mut issues = over_limits(code, parts.assets.files.len(), all, limits);
    if !issues.is_empty() {
        return Err(PackError::Refused(issues));
    }
    // What looks like a secret stops the build unless a person cleared it (decision 37).
    let mut kept = Vec::new();
    for part in [&parts.worker, &parts.assets, &parts.migrations] {
        part.scan(cleared, &mut issues, &mut kept);
    }
    // A mark is declared, in a file without its own hash, where its context keeps its value in
    // place (decision 40, S6 §2.3).
    issues.extend(wrong_places(&parts, &facts.marks));
    let written = match write(spec, layout, facts, cleared, &parts) {
        Ok(written) => written,
        Err(found) => {
            issues.extend(found);
            return Err(PackError::Refused(issues));
        }
    };
    issues.extend(wrong_marks(&written.head.config, &parts.migrations));
    if !issues.is_empty() {
        return Err(PackError::Refused(issues));
    }
    Ok(Package {
        digest: written.head.digest,
        size: written.head.size,
        config: written.head.config,
        manifest: written.manifest,
        parts: written.blobs,
        cleared: kept,
        left_out,
    })
}

/// The bytes of each part.
struct Parts {
    worker: Part,
    assets: Part,
    migrations: Part,
}

/// What is wrong with the marks of the build result, each at its path in the result.
fn wrong_places(parts: &Parts, marks: &[PackageMark]) -> Vec<PackIssue> {
    let places: Vec<(String, &str, &[u8])> = [
        ("worker", &parts.worker),
        ("assets", &parts.assets),
        ("migrations", &parts.migrations),
    ]
    .into_iter()
    .flat_map(|(part, files)| {
        files
            .files
            .iter()
            .map(move |(name, at, bytes)| (format!("{part}/{name}"), at.as_str(), bytes.as_slice()))
    })
    .collect();
    let files: Vec<MarkedFile<'_>> = places
        .iter()
        .map(|(place, _, bytes)| MarkedFile {
            path: place.as_str(),
            bytes,
        })
        .collect();
    let mut issues = check_marks(&files, marks);
    for issue in &mut issues {
        if let Some((_, at, _)) = places.iter().find(|(place, _, _)| *place == issue.path) {
            issue.path = (*at).to_owned();
        }
    }
    issues
}

/// The package the shared writer makes of `parts`.
fn write(
    spec: &[u8],
    layout: &Layout,
    facts: &BuildFacts,
    cleared: &[ClearedFinding],
    parts: &Parts,
) -> Result<WrittenPackage, Vec<PackIssue>> {
    // `migrations.contract` names a file by its path in the result or below `migrations.dir`.
    let contract = |name: &str, at: &str| {
        layout.migrations.iter().any(|need| {
            need.contract
                .iter()
                .any(|file| file == at || crate::layout::joined(&need.need, file) == name)
        })
    };
    let input = PackageInput {
        name: &layout.name,
        version: &facts.version,
        form: layout.form,
        commit: facts.commit.as_deref(),
        build: PackageBuild {
            strategy: facts.strategy.clone(),
            adapter: facts.adapter.clone(),
            repeatable: facts.repeatable,
            cleared: Some(cleared.to_vec()),
        },
        marks: facts.marks.clone(),
        spec,
        worker: parts.worker.package_files(),
        assets: parts.assets.package_files(),
        migrations: parts
            .migrations
            .files
            .iter()
            .map(|(name, at, bytes)| MigrationFile {
                file: PackageFile {
                    path: Cow::Borrowed(name.as_str()),
                    bytes,
                },
                phase: contract(name.as_str(), at.as_str()).then_some(MigrationPhase::Contract),
            })
            .collect(),
        // The tools part is made by H69's builder; until then a package has none (decision 39).
        tools: None,
        image: facts.image.as_deref(),
    };
    write_package(input).map_err(|found| found.iter().map(PackIssue::of_package).collect())
}

/// The `expand` migrations whose SQL removes, renames or tightens (decision 47), each at the line
/// of that statement. The phase is the shared writer's, read from the first line or the document.
fn wrong_marks(config: &PackageConfig, migrations: &Part) -> Vec<PackIssue> {
    let Some(list) = &config.migrations else {
        return Vec::new();
    };
    list.files
        .iter()
        .filter(|fact| fact.phase == MigrationPhase::Expand)
        .filter_map(|fact| {
            let (_, at, bytes) = migrations
                .files
                .iter()
                .find(|(name, _, _)| *name == fact.path)?;
            let found = sql::removing(&String::from_utf8_lossy(bytes))?;
            let message = format!(
                "Line {} ({}) takes away what the release before may still use: start the file \
                 with `-- ever: contract`, or name it in `migrations.contract`.",
                found.line, found.what
            );
            Some(PackIssue {
                line: Some(found.line),
                ..PackIssue::new(MIGRATION_MARK, at.clone(), message)
            })
        })
        .collect()
}

fn over_limits(code: u64, static_files: usize, all: u64, limits: Limits) -> Vec<PackIssue> {
    let mut issues = Vec::new();
    if code > limits.code_bytes {
        issues.push(PackIssue::new(
            PACKAGE_TOO_LARGE,
            "worker",
            format!(
                "The worker code is {code} bytes; the packer takes at most {}.",
                limits.code_bytes
            ),
        ));
    }
    if static_files > limits.static_files {
        issues.push(PackIssue::new(
            PACKAGE_TOO_LARGE,
            "assets",
            format!(
                "There are {static_files} static files; the packer takes at most {}.",
                limits.static_files
            ),
        ));
    }
    if all > limits.all_bytes {
        issues.push(PackIssue::new(
            PACKAGE_TOO_LARGE,
            "",
            format!(
                "The package would be {all} bytes; the packer takes at most {}.",
                limits.all_bytes
            ),
        ));
    }
    issues
}

#[cfg(test)]
mod tests;
