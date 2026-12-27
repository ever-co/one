//! Framework presets (spec 063 / H42 decisions 18–19): a preset is data — how a framework is
//! recognised and how it is built and served — and [`evaluate`] decides which presets a directory
//! matches. `supersedes` resolves overlaps (a meta-framework wins over its bundler); a `weak`
//! match is offered, never chosen. The eleven built-in presets are the JSON files of `presets/`
//! ([`builtin`]); H42's `frameworks` plugin adds the rest and may replace the list.

use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::manifest::{self, file_name};
use crate::tree::{EntryKind, FileTree, TreeError};

/// Whether a framework makes a site or an app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetKind {
    /// Pages and assets (maybe with functions).
    Site,
    /// A server.
    App,
}

/// How sure a match of the preset is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// A match may be chosen.
    #[default]
    Strong,
    /// A match is only offered.
    Weak,
}

/// What a build leaves (H42 decision 20's end states).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EndState {
    /// H42's build output (functions, assets, a server entry).
    BuildOutput,
    /// A server process.
    Server,
    /// Files served as they are.
    Static,
}

/// One detector item (decision 19): a file exists; with `match_package`, the manifest at `path`
/// names that dependency; with `match_content`, the file's text matches that pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetectorItem {
    /// The path from the directory, `*` matching within one segment (`next.config.*`).
    pub path: String,
    /// A dependency the manifest at `path` names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_package: Option<String>,
    /// A regular expression the file's text matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_content: Option<String>,
}

/// The detectors of a preset.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detectors {
    /// Items that must all hold.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub every: Vec<DetectorItem>,
    /// Items of which at least one must hold (when there are any).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub some: Vec<DetectorItem>,
}

/// The preset's commands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Commands {
    /// Install (when the package manager's own is not right).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    /// Build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// Development server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev: Option<String>,
}

/// The framework adapter a build uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adapter {
    /// The adapter's package.
    pub name: String,
    /// The platform adds it when the repository has none.
    #[serde(default)]
    pub inject: bool,
}

/// How the built app is served as a process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerEntry {
    /// The start command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// The port it listens on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// A health path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    /// The base image it runs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_image: Option<String>,
}

/// What a page that does not exist answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotFound {
    /// The app's `index.html` (a single-page app).
    Spa,
    /// The site's `404.html`.
    Page,
}

/// How the built files are served.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticSite {
    /// The directory of the built files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// A path that does not exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_found: Option<NotFound>,
    /// Paths cached for a year (hashed names).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub immutable: Vec<String>,
    /// Pages are served with a trailing slash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trailing_slash: Option<bool>,
}

/// Assets lifted out of a server build to be served as files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiftAssets {
    /// The directory of the build.
    pub dir: String,
    /// The address prefix they are served under.
    pub url_prefix: String,
    /// Cached for a year.
    #[serde(default)]
    pub immutable: bool,
}

/// A framework preset (H42 decision 18).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    /// A stable id (`nextjs`).
    pub id: String,
    /// The framework's name.
    pub name: String,
    /// Site or app.
    pub kind: PresetKind,
    /// How it is recognised.
    pub detectors: Detectors,
    /// Presets a match of this one sets aside.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    /// Strong (may be chosen) or weak (only offered).
    #[serde(default)]
    pub confidence: Confidence,
    /// Its commands.
    #[serde(default)]
    pub commands: Commands,
    /// Where a build leaves its output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    /// What a build leaves.
    pub end_state: EndState,
    /// The adapter a build uses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<Adapter>,
    /// How it runs as a server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerEntry>,
    /// How it is served as files.
    #[serde(default, rename = "static", skip_serializing_if = "Option::is_none")]
    pub static_site: Option<StaticSite>,
    /// Assets lifted out of a server build.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lift_assets: Vec<LiftAssets>,
    /// The prefix of variables the framework inlines into the browser's code (`NEXT_PUBLIC_`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_prefix: Option<String>,
    /// Variables the platform generates a value for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generated_env: Vec<String>,
    /// Directories kept between builds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cache_dirs: Vec<String>,
    /// The lowest version the preset supports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_version: Option<String>,
}

/// Why a preset document is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("preset `{id}`: {why}")]
pub struct PresetError {
    /// The preset (or the file name).
    pub id: String,
    /// What is wrong.
    pub why: String,
}

impl Preset {
    /// Reads and checks a preset document.
    ///
    /// # Errors
    /// [`PresetError`] for a document that is not a preset, an id that is not `[a-z0-9-]`, no
    /// detector, or a pattern that does not compile.
    pub fn parse(text: &str) -> Result<Self, PresetError> {
        let preset: Self = serde_json::from_str(text).map_err(|e| PresetError {
            id: "?".into(),
            why: e.to_string(),
        })?;
        preset.check()?;
        Ok(preset)
    }

    fn check(&self) -> Result<(), PresetError> {
        let fail = |why: String| PresetError {
            id: self.id.clone(),
            why,
        };
        let id_ok = |id: &str| {
            !id.is_empty()
                && id.len() <= 63
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        if !id_ok(&self.id) {
            return Err(fail(
                "the id is 1 to 63 characters of a-z, 0-9 and `-`".into(),
            ));
        }
        if self.detectors.every.is_empty() && self.detectors.some.is_empty() {
            return Err(fail("a preset needs at least one detector".into()));
        }
        for item in self.items() {
            if item.path.is_empty() || item.path.starts_with('/') || item.path.contains("..") {
                return Err(fail(format!("`{}` is not a relative path", item.path)));
            }
            if let Some(pattern) = &item.match_content {
                Regex::new(pattern).map_err(|e| fail(format!("`{pattern}`: {e}")))?;
            }
        }
        if let Some(bad) = self.supersedes.iter().find(|s| !id_ok(s)) {
            return Err(fail(format!("`{bad}` is not a preset id")));
        }
        Ok(())
    }

    /// Every detector item.
    pub fn items(&self) -> impl Iterator<Item = &DetectorItem> {
        self.detectors.every.iter().chain(&self.detectors.some)
    }
}

/// The built-in presets' documents, in the order a tie between strong matches is broken.
pub const BUILTIN: &[(&str, &str)] = &[
    ("nextjs", include_str!("../presets/nextjs.json")),
    ("nuxt", include_str!("../presets/nuxt.json")),
    ("sveltekit", include_str!("../presets/sveltekit.json")),
    ("astro", include_str!("../presets/astro.json")),
    ("nestjs", include_str!("../presets/nestjs.json")),
    ("express", include_str!("../presets/express.json")),
    ("fastapi", include_str!("../presets/fastapi.json")),
    ("django", include_str!("../presets/django.json")),
    ("flask", include_str!("../presets/flask.json")),
    ("vite", include_str!("../presets/vite.json")),
    ("html", include_str!("../presets/html.json")),
];

/// The JSON Schema of a preset document.
pub const SCHEMA: &str = include_str!("../presets/preset.schema.json");

/// The built-in presets.
///
/// # Errors
/// [`PresetError`] for a built-in document that does not read (a test proves none does).
pub fn builtin() -> Result<Vec<Preset>, PresetError> {
    BUILTIN
        .iter()
        .map(|(file, text)| {
            Preset::parse(text).map_err(|e| PresetError {
                id: (*file).to_owned(),
                why: e.why,
            })
        })
        .collect()
}

/// Whether `path` matches `pattern`, segment by segment, `*` matching within one segment.
#[must_use]
pub fn path_matches(pattern: &str, path: &str) -> bool {
    let (mut p, mut s) = (pattern.split('/'), path.split('/'));
    loop {
        match (p.next(), s.next()) {
            (None, None) => return true,
            (Some(pp), Some(ss)) if segment_matches(pp.as_bytes(), ss.as_bytes()) => {}
            _ => return false,
        }
    }
}

fn segment_matches(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some(s) = star {
            p = s + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&b| b == b'*')
}

/// Why a detector item holds, or a preset was set aside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// The file that said so (relative to the repository's root).
    pub file: String,
    /// What it decided.
    pub decided: String,
    /// The part of the detection it decided, when it decided one (spec 083 / H62: the deploy screen
    /// shows it beside that part's setting); none for what concerns the reading itself (a file
    /// skipped or unreadable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<Part>,
}

/// The part of a detection a piece of [`Evidence`] decided (spec 083 / H62).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    /// What it is and how it is built: the kind, the framework, the builder.
    Kind,
    /// The directory deployed.
    Root,
    /// The build and start commands, and the package manager.
    Build,
    /// The port.
    Port,
    /// The database it wants.
    Database,
    /// The variables' names.
    Variables,
}

/// What [`evaluate`] concluded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detection {
    /// The preset chosen: the strongest strong match left after `supersedes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen: Option<String>,
    /// The other matches, offered to the person: strong ones not chosen, then weak ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offered: Vec<String>,
    /// Why, file by file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
}

/// What the evaluator knows about one directory.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// Every file, relative to the directory.
    pub files: BTreeSet<String>,
    /// The text of the files read (others are unknown, not empty).
    pub texts: BTreeMap<String, String>,
    /// Shown before every evidence file (`apps/web/`), so evidence names the repository's paths.
    pub prefix: String,
}

impl Facts {
    fn matching<'a>(&'a self, pattern: &'a str) -> impl Iterator<Item = &'a String> + 'a {
        self.files.iter().filter(move |f| path_matches(pattern, f))
    }

    /// Why `item` holds, or `None`.
    fn holds(&self, item: &DetectorItem) -> Option<(String, String)> {
        for path in self.matching(&item.path) {
            let shown = format!("{}{path}", self.prefix);
            if let Some(package) = &item.match_package {
                let Some(text) = self.texts.get(path) else {
                    continue;
                };
                let wanted = if manifest::is_python(path) {
                    manifest::normalize_python(package)
                } else {
                    package.clone()
                };
                if manifest::dependencies(path, text).is_some_and(|d| d.contains(&wanted)) {
                    return Some((shown, format!("depends on `{package}`")));
                }
            } else if let Some(pattern) = &item.match_content {
                let (Some(text), Ok(re)) = (self.texts.get(path), Regex::new(pattern)) else {
                    continue;
                };
                if re.is_match(text) {
                    return Some((shown, format!("matches `{pattern}`")));
                }
            } else {
                return Some((shown, "exists".into()));
            }
        }
        None
    }
}

/// The files `presets`' detectors read in a directory holding `files`: manifests named by a
/// `match_package` item and files named by a `match_content` item, those that exist, once each,
/// in preset order.
#[must_use]
pub fn wanted(files: &BTreeSet<String>, presets: &[Preset]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in presets.iter().flat_map(Preset::items) {
        if item.match_package.is_none() && item.match_content.is_none() {
            continue;
        }
        for path in files.iter().filter(|f| path_matches(&item.path, f)) {
            if !out.contains(path) {
                out.push(path.clone());
            }
        }
    }
    out
}

/// Which presets a directory matches (decision 19).
#[must_use]
pub fn evaluate(facts: &Facts, presets: &[Preset]) -> Detection {
    struct Matched<'a> {
        preset: &'a Preset,
        order: usize,
        because: Vec<(String, String)>,
    }
    let mut matched: Vec<Matched<'_>> = Vec::new();
    for (order, preset) in presets.iter().enumerate() {
        let every: Option<Vec<_>> = preset
            .detectors
            .every
            .iter()
            .map(|i| facts.holds(i))
            .collect();
        let Some(mut because) = every else {
            continue;
        };
        if !preset.detectors.some.is_empty() {
            let some: Vec<_> = preset
                .detectors
                .some
                .iter()
                .filter_map(|i| facts.holds(i))
                .collect();
            if some.is_empty() {
                continue;
            }
            because.extend(some);
        }
        matched.push(Matched {
            preset,
            order,
            because,
        });
    }
    let mut evidence = Vec::new();
    let mut set_aside: BTreeSet<&str> = BTreeSet::new();
    for m in &matched {
        for other in &matched {
            if m.preset.supersedes.contains(&other.preset.id) && m.preset.id != other.preset.id {
                set_aside.insert(&other.preset.id);
                evidence.push(Evidence {
                    file: other
                        .because
                        .first()
                        .map(|b| b.0.clone())
                        .unwrap_or_default(),
                    decided: format!(
                        "{} set aside: {} supersedes it",
                        other.preset.id, m.preset.id
                    ),
                    part: Some(Part::Kind),
                });
            }
        }
    }
    let mut kept: Vec<&Matched<'_>> = matched
        .iter()
        .filter(|m| !set_aside.contains(m.preset.id.as_str()))
        .collect();
    // Strong first; among them, the most evidence, then the built-in order.
    kept.sort_by_key(|m| {
        (
            m.preset.confidence == Confidence::Weak,
            std::cmp::Reverse(m.because.len()),
            m.order,
        )
    });
    let chosen = kept
        .first()
        .filter(|m| m.preset.confidence == Confidence::Strong)
        .map(|m| m.preset.id.clone());
    for m in &kept {
        for (file, why) in &m.because {
            evidence.push(Evidence {
                file: file.clone(),
                decided: format!("{}: {why}", m.preset.id),
                part: Some(Part::Kind),
            });
        }
    }
    let offered = kept
        .iter()
        .map(|m| m.preset.id.clone())
        .filter(|id| Some(id) != chosen.as_ref())
        .collect();
    Detection {
        chosen,
        offered,
        evidence,
    }
}

/// Which presets the root of `tree` matches: it lists the tree, reads the files the detectors
/// need (through whatever budget `tree` has) and [`evaluate`]s. A file too large to read, or one
/// past the budget, is unknown: its items do not hold.
///
/// # Errors
/// The tree's listing errors, and its source errors on a read.
pub async fn detect(tree: &dyn FileTree, presets: &[Preset]) -> Result<Detection, TreeError> {
    let listing = tree.list(5_000).await?;
    let files: BTreeSet<String> = listing
        .entries
        .into_iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| e.path)
        .collect();
    let mut facts = Facts {
        files,
        ..Facts::default()
    };
    for path in wanted(&facts.files, presets) {
        match tree.read(&path, 256 * 1024).await {
            Ok(Some(bytes)) => {
                facts
                    .texts
                    .insert(path, String::from_utf8_lossy(&bytes).into_owned());
            }
            Ok(None) | Err(TreeError::TooLarge { .. }) => {}
            Err(TreeError::Budget(_)) => break,
            Err(e) => return Err(e),
        }
    }
    Ok(evaluate(&facts, presets))
}

/// The preset with `id`.
#[must_use]
pub fn find<'a>(presets: &'a [Preset], id: &str) -> Option<&'a Preset> {
    presets.iter().find(|p| p.id == id)
}

/// Whether the file `name` is one a preset reads by name (used to keep evidence short).
#[must_use]
pub fn is_manifest(name: &str) -> bool {
    manifest::MANIFESTS.contains(&file_name(name))
}

#[cfg(test)]
mod tests {
    use super::{Confidence, Preset, builtin, detect, path_matches};
    use crate::tree::MemoryTree;

    #[test]
    fn every_built_in_preset_reads_and_follows_the_schema() {
        let schema = ever_one_resources_api::schema::Schema::compile(
            serde_json::from_str(super::SCHEMA).unwrap(),
        )
        .unwrap();
        let presets = builtin().unwrap();
        assert_eq!(presets.len(), 11);
        for (file, text) in super::BUILTIN {
            let doc: serde_json::Value = serde_json::from_str(text).unwrap();
            let problems = schema.validate(&doc);
            assert!(problems.is_empty(), "{file}: {problems:?}");
            assert_eq!(doc["id"], *file, "the file is named after the preset");
        }
        // The control: a document the schema refuses, and one the types refuse.
        let bad = serde_json::json!({ "id": "Bad Id", "name": "x", "kind": "app",
                                       "detectors": {}, "end_state": "server" });
        assert!(!schema.validate(&bad).is_empty());
        assert!(Preset::parse(&bad.to_string()).is_err());
        assert!(
            Preset::parse(
                r#"{"id":"x","name":"x","kind":"app","detectors":{},"end_state":"server"}"#
            )
            .unwrap_err()
            .why
            .contains("detector")
        );
        assert!(
            Preset::parse(
                r#"{"id":"x","name":"x","kind":"app","end_state":"server",
                    "detectors":{"every":[{"path":"a","match_content":"("}]}}"#
            )
            .is_err()
        );
        assert_eq!(
            presets
                .iter()
                .filter(|p| p.confidence == Confidence::Weak)
                .count(),
            1,
            "html is the one weak preset"
        );
    }

    #[test]
    fn paths_match_segment_by_segment() {
        assert!(path_matches("next.config.*", "next.config.mjs"));
        assert!(path_matches("*.py", "manage.py"));
        assert!(path_matches("a/*/c", "a/b/c"));
        assert!(!path_matches("*.py", "app/manage.py"), "no crossing a `/`");
        assert!(!path_matches("next.config.*", "next.config"));
        assert!(path_matches("package.json", "package.json"));
        assert!(!path_matches("package.json", "apps/package.json"));
    }

    /// On a tree with both, `nextjs` supersedes `vite`; a weak match is offered and never chosen
    /// (the control: a strong match beside it is chosen).
    #[tokio::test]
    async fn a_meta_framework_supersedes_its_bundler_and_weak_matches_are_only_offered() {
        let presets = builtin().unwrap();
        let both = MemoryTree::new().with(
            "package.json",
            r#"{"dependencies":{"next":"15","react":"19"},"devDependencies":{"vite":"6"}}"#,
        );
        let found = detect(&both, &presets).await.unwrap();
        assert_eq!(found.chosen.as_deref(), Some("nextjs"));
        assert!(found.offered.is_empty(), "{found:?}");
        assert!(
            found
                .evidence
                .iter()
                .any(|e| e.decided == "vite set aside: nextjs supersedes it"),
            "{found:?}"
        );
        // Control: vite alone is chosen.
        let vite = MemoryTree::new().with("package.json", r#"{"devDependencies":{"vite":"6"}}"#);
        assert_eq!(
            detect(&vite, &presets).await.unwrap().chosen.as_deref(),
            Some("vite")
        );

        let html = MemoryTree::new().with("index.html", "<h1>hi</h1>");
        let found = detect(&html, &presets).await.unwrap();
        assert_eq!(found.chosen, None, "weak: never chosen");
        assert_eq!(found.offered, ["html"]);
        // Beside a strong match it is still only offered (vite supersedes html, so use
        // express, which does not).
        let both = MemoryTree::new()
            .with("index.html", "<h1>hi</h1>")
            .with("package.json", r#"{"dependencies":{"express":"4"}}"#);
        let found = detect(&both, &presets).await.unwrap();
        assert_eq!(found.chosen.as_deref(), Some("express"));
        assert_eq!(found.offered, ["html"]);
    }

    #[tokio::test]
    async fn python_presets_read_every_manifest_kind_and_need_all_of_every() {
        let presets = builtin().unwrap();
        let fastapi =
            MemoryTree::new().with("pyproject.toml", "[project]\ndependencies=['FastAPI']\n");
        assert_eq!(
            detect(&fastapi, &presets).await.unwrap().chosen.as_deref(),
            Some("fastapi")
        );
        // Django needs `manage.py` as well as the dependency.
        let half = MemoryTree::new().with("requirements.txt", "Django==5.0\n");
        assert_eq!(detect(&half, &presets).await.unwrap().chosen, None);
        let whole = half.with("manage.py", "#!/usr/bin/env python\n");
        assert_eq!(
            detect(&whole, &presets).await.unwrap().chosen.as_deref(),
            Some("django")
        );
    }
}
