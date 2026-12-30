//! The App document (spec 089 / H68): `.works/works.yml` with `kind: app`, the one file that describes
//! an app for Ever One and Ever Works.
//!
//! [`read`] takes the text and gives the value, the typed document, its hash and its issues. The YAML
//! step is One's own ([`text`], S1 §1): each value keeps its place, line, column and byte offset. The
//! rules are those of `ever-app-spec` and the comparison with a target that of `ever-app-capability`
//! (`ever-co/primitives`, pinned in the workspace): what both products must judge alike is written
//! once there. This crate joins their issues to lines, adds One's own codes ([`OneCode`]), turns a
//! fix into a change of the text that is read again before it is offered, and exports a reading as
//! JSON in one canonical form ([`export`]) so that two readers can be compared byte for byte.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point; a failed unwrap IS the test failing"
    )
)]

mod draft;
mod export;
mod fix;
mod text;

pub use draft::{DraftRuntime, draft};
pub use ever_app_capability::{
    CapabilityReport, Comparison, ComparisonOptions, ResolvedNeed, compare_with_target,
};
pub use ever_app_spec::{
    AppDocument, AppFacts, AppFix, AppIssueCode, AppIssueLevel, AppParam, AppPlace,
    is_secret_setting,
};
pub use export::export;
pub use text::Reading;

use ever_app_spec::{AppIssue, app_spec_version_of, check_document, read_document};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// The most issues a reading reports (spec 089 decision 3).
pub const ISSUES_MAX: usize = 200;

macro_rules! one_codes {
    ($($name:ident = $text:literal, $level:ident, $message:literal;)*) => {
        /// One's own codes (plan §2.2): those of reading a text, of the files beside a document and
        /// of a release. Each is a stable word, never reused.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum OneCode {
            $(#[doc = $message] $name,)*
        }

        impl OneCode {
            /// Every code, in the order of the list.
            pub const ALL: &[Self] = &[$(Self::$name,)*];

            /// The stable text of the code.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$name => $text,)* }
            }

            /// How much it weighs.
            #[must_use]
            pub const fn level(self) -> AppIssueLevel {
                match self { $(Self::$name => AppIssueLevel::$level,)* }
            }

            /// Its sentence.
            #[must_use]
            pub const fn message(self) -> &'static str {
                match self { $(Self::$name => $message,)* }
            }
        }
    };
}

one_codes! {
    FileMissing = "file_missing", Error, "The document names a file that the repository does not have.";
    TwoDocuments = "two_documents", Warning, "Two files describe this app; the one named is used.";
    OwnedByDocument = "owned_by_document", Error, "The App document owns this field, so it cannot be set here.";
    AppFileUnclear = "app_file_unclear", Error, "Two files claim the same app, or none can be told apart.";
    AppIdPermanent = "app_id_permanent", Error, "The app id is permanent; change the name or the host instead.";
    FrameworkTooOld = "framework_too_old", Error, "The framework is older than the lowest version its adapter takes.";
    SmokeMethod = "smoke_method", Error, "A smoke call must use a method that changes nothing.";
    AliasedValue = "aliased_value", Error, "The value comes from an alias, so changing it would change other places too.";
    MigrationsAhead = "migrations_ahead", Error, "The database has migrations that this release does not know.";
    WaitsForSettings = "waits_for_settings", Info, "The release waits for settings that are still missing.";
    SignInWaits = "sign_in_waits", Warning, "The new way of signing in waits for a person's yes.";
    ReleaseOpenToAll = "release_open_to_all", Error, "A call without a session reached the app.";
    TestPersonRefused = "test_person_refused", Error, "The test identity was refused by the gateway.";
    HealthFailed = "health_failed", Error, "The health path or a smoke call did not answer.";
}

/// An issue's code: one of the shared list, or One's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    /// A code of `ever-app-spec`.
    App(AppIssueCode),
    /// One of [`OneCode`].
    One(OneCode),
}

impl Code {
    /// The stable text of the code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App(code) => code.as_str(),
            Self::One(code) => code.as_str(),
        }
    }
}

impl Serialize for Code {
    fn serialize<S: serde::Serializer>(&self, out: S) -> Result<S::Ok, S::Error> {
        out.serialize_str(self.as_str())
    }
}

/// One change of the text that settles an issue: the bytes `start..end` become `text`. It is offered
/// only after the changed text was read again and gave the value the fix asks for, and nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TextChange {
    /// The first byte replaced.
    pub start: usize,
    /// The byte after the last one replaced (`start` for an insertion).
    pub end: usize,
    /// What stands there afterwards.
    pub text: String,
    /// The line of `start`, from 1.
    pub line: u32,
    /// The column of `start`, in characters, from 1.
    pub column: u32,
}

impl TextChange {
    /// `text` with this change made.
    #[must_use]
    pub fn apply(&self, text: &str) -> String {
        let mut changed = text.to_owned();
        changed.replace_range(self.start..self.end, &self.text);
        changed
    }
}

/// One thing to know about a document, at its place. Code, rule, level, path, parameters and the
/// shared fix are those of the App spec; the place, the sentence and the text change are One's.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Issue {
    /// The stable code.
    pub code: Code,
    /// The rule of S1 §4 it stands for (`V2-01`), when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<&'static str>,
    /// Error, warning or info.
    pub level: AppIssueLevel,
    /// JSON Pointer of the place in the document (`""`: the whole text).
    pub path: String,
    /// The values its sentence names; never a value of the document.
    pub params: BTreeMap<&'static str, AppParam>,
    /// The shared fix: write this value at this place.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested: Option<AppFix>,
    /// The line of the place, from 1: the key of an entry, the value of a list item.
    pub line: u32,
    /// The column of the place, in characters, from 1.
    pub column: u32,
    /// The byte offset of the place.
    pub offset: usize,
    /// One sentence, in English.
    pub message: String,
    /// The fix as a change of the text, when one is proven.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<TextChange>,
    /// The targets that would fit, named by the check (plan §2.1); empty from [`read`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fits: Vec<String>,
}

/// A document read.
#[derive(Clone, Debug)]
pub struct Read {
    /// The value the text holds, `None` when the text is refused.
    pub value: Option<Value>,
    /// The typed document, when its form is right.
    pub document: Option<AppDocument>,
    /// The version it states, `None` when that is not a version (it is judged by version 2).
    pub version: Option<u32>,
    /// How its text was read, when it was.
    pub reading: Option<Reading>,
    /// Sorted: errors first, then by place, then by code; at most [`ISSUES_MAX`].
    pub issues: Vec<Issue>,
    /// SHA-256 of the text's bytes, in hex.
    pub hash: String,
}

impl Read {
    /// Whether nothing is an error.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.value.is_some()
            && self
                .issues
                .iter()
                .all(|issue| issue.level != AppIssueLevel::Error)
    }
}

/// Reads a document's text and checks it as it stands, knowing nothing else about the repository.
#[must_use]
pub fn read(text: &str) -> Read {
    read_with(text, AppFacts::default())
}

/// Reads a document's text and checks it with what is known beside it (`facts`, `ever-app-spec`).
/// No code of the repository runs, no address is fetched and no other file is read.
#[must_use]
pub fn read_with(text: &str, facts: AppFacts<'_>) -> Read {
    inspect(text, facts, None).0
}

/// Validate for the selected place, then compare the resolved document with
/// the target. An invalid document never produces a placement. Both sorts of
/// issue retain the original line and column. No files or services are read.
#[must_use]
pub fn read_for_target(
    bytes: &[u8],
    report: &CapabilityReport,
    options: ComparisonOptions<'_>,
) -> (Read, Option<Comparison>) {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return (read_bytes(bytes), None);
    };
    let facts = AppFacts {
        place: AppPlace {
            target: Some(&report.kind),
            environment: options.environment,
        },
        ..AppFacts::default()
    };
    inspect(text, facts, Some((report, options)))
}

fn inspect(
    text: &str,
    facts: AppFacts<'_>,
    target: Option<(&CapabilityReport, ComparisonOptions<'_>)>,
) -> (Read, Option<Comparison>) {
    let hash = hex::encode(Sha256::digest(text.as_bytes()));
    let lines = Lines::of(text);
    let tree = if text.len() > ever_one_yaml::BYTES_MAX {
        Err(too_large())
    } else {
        text::step(text)
    };
    let tree = match tree {
        Ok(tree) => tree,
        Err(refusal) => return (refused(text, &lines, hash, refusal), None),
    };
    let mut issues = check_document(&tree.value, facts);
    let comparison = target
        .filter(|_| {
            !issues
                .iter()
                .any(|issue| issue.level == AppIssueLevel::Error)
        })
        .map(|(report, options)| compare_with_target(&tree.value, report, options));
    if let Some(found) = &comparison {
        issues.extend(found.issues.iter().cloned());
        issues.sort_by(ever_app_spec::compare_issues);
    }
    issues.truncate(ISSUES_MAX);
    let issues = issues
        .into_iter()
        .map(|issue| {
            let mut item = join(issue, text, &tree, &lines);
            if item.level == AppIssueLevel::Error
                && let Some(found) = &comparison
            {
                item.fits.clone_from(&found.fits);
            }
            item
        })
        .collect();
    (
        Read {
            document: read_document(&tree.value),
            version: app_spec_version_of(&tree.value),
            reading: Some(tree.reading),
            value: Some(tree.value),
            issues,
            hash,
        },
        comparison,
    )
}

/// Reads a document's bytes as [`read`] reads its text. Bytes that are not UTF-8 are refused as
/// `yaml_syntax` at the first one that is not, with its place: they are never read with a
/// replacement character, which would make a text its author never wrote.
#[must_use]
pub fn read_bytes(bytes: &[u8]) -> Read {
    let at = match std::str::from_utf8(bytes) {
        Ok(text) => return read(text),
        Err(e) => e.valid_up_to(),
    };
    // What comes before that byte is text: the place is counted in it.
    let before = bytes
        .get(..at)
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or_default();
    let refusal = if bytes.len() > ever_one_yaml::BYTES_MAX {
        too_large()
    } else {
        text::not_utf8(at)
    };
    let hash = hex::encode(Sha256::digest(bytes));
    refused(before, &Lines::of(before), hash, refusal)
}

/// The refusal of a text longer than [`ever_one_yaml::BYTES_MAX`].
fn too_large() -> text::Refusal {
    text::Refusal {
        code: Code::App(AppIssueCode::FileTooLarge),
        path: String::new(),
        at: 0,
        message: format!("The file {}.", ever_one_yaml::Refused::TooLarge),
    }
}

/// A text refused as a whole: no value, and one error at the place of `refusal` in `text`.
fn refused(text: &str, lines: &Lines, hash: String, refusal: text::Refusal) -> Read {
    let (line, column) = lines.at(text, refusal.at);
    let issue = Issue {
        code: refusal.code,
        rule: None,
        level: AppIssueLevel::Error,
        path: refusal.path,
        params: BTreeMap::new(),
        suggested: None,
        line,
        column,
        offset: refusal.at,
        message: refusal.message,
        fix: None,
        fits: Vec::new(),
    };
    Read {
        value: None,
        document: None,
        version: None,
        reading: None,
        issues: vec![issue],
        hash,
    }
}

/// A shared issue at its place, with its sentence and its fix as a text change.
fn join(issue: AppIssue, text: &str, tree: &text::Tree, lines: &Lines) -> Issue {
    let offset = tree.place(&issue.path);
    let (line, column) = lines.at(text, offset);
    let change = match (&issue.fix, issue.params.get("closest")) {
        (Some(suggested), _) => fix::write(
            text,
            tree,
            &suggested.path,
            &fix::value_of(&suggested.value),
        ),
        (None, Some(AppParam::Text(closest))) if issue.code == AppIssueCode::UnknownField => {
            fix::rename(text, tree, &issue.path, closest)
        }
        _ => None,
    };
    let fix = change.map(|(start, end, written)| {
        let (line, column) = lines.at(text, start);
        TextChange {
            start,
            end,
            text: written,
            line,
            column,
        }
    });
    Issue {
        code: Code::App(issue.code),
        rule: issue.rule,
        level: issue.level,
        message: issue.to_string(),
        path: issue.path,
        params: issue.params,
        suggested: issue.fix,
        line,
        column,
        offset,
        fix,
        fits: Vec::new(),
    }
}

/// Where each line of a text starts, in bytes.
struct Lines(Vec<usize>);

impl Lines {
    fn of(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut starts = vec![if text.starts_with('\u{feff}') { 3 } else { 0 }];
        for (at, &byte) in bytes.iter().enumerate() {
            let breaks = byte == b'\n' || (byte == b'\r' && bytes.get(at + 1) != Some(&b'\n'));
            if breaks {
                starts.push(at + 1);
            }
        }
        Self(starts)
    }

    /// Line and column (characters) of a byte offset, from 1.
    fn at(&self, text: &str, offset: usize) -> (u32, u32) {
        let line = self.0.partition_point(|&start| start <= offset).max(1);
        let start = self.0[line - 1].min(offset);
        let column = text
            .get(start..offset)
            .map_or(0, |before| before.chars().count());
        let number = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        (number(line), number(column + 1))
    }
}

#[cfg(test)]
mod tests;
