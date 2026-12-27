//! `ever-one-importer-api` — importers (spec 081 / H60 decision 8).
//!
//! An importer reads a project from somewhere else, an account's `app.project` item
//! ([`ImportSource::AccountItem`]) or a platform's project file ([`ImportSource::ProjectFile`]),
//! and answers an [`ImportPlan`]: the input of the Git deploy flow (H62's create input, so an
//! import is a Git deploy with pre-filled answers), the findings a person reads first (variables
//! that need values, domains to move with the DNS records to change), and what has no equivalent.
//!
//! An importer is **pure**: no I/O, no clock. What it reads was fetched by its caller (the
//! `accounts` plugin describes the item; a file is read in memory and dropped). It never sees a
//! variable's value unless the person asked to copy values, and then only to say which names have
//! one: values never enter a plan.
//!
//! Importers register into the [`Importers`] slot, which finds the importer of an item
//! ([`Importers::for_item`]) or of a file name ([`Importers::for_file`], the first matching glob).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

#[cfg(any(test, feature = "testing"))]
pub mod testing;

use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use ever_one_account_api::Described;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The largest project file an importer is given (plan §5.5).
pub const MAX_FILE_BYTES: usize = 1024 * 1024;

/// What is imported.
#[derive(Debug, Clone, PartialEq)]
pub enum ImportSource {
    /// An item of a connected account, described in full.
    AccountItem {
        /// The account provider's id.
        provider: String,
        /// The item kind (`app.project`).
        kind: String,
        /// What the provider described.
        described: Box<Described>,
    },
    /// A project file (a repository's platform file, or an uploaded export), in memory only.
    ProjectFile {
        /// Its file name.
        name: String,
        /// Its content (at most [`MAX_FILE_BYTES`]).
        content: Vec<u8>,
    },
}

/// What an importer understands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reads {
    /// Account items, as `(provider, kind)`.
    pub item_kinds: Vec<(&'static str, &'static str)>,
    /// File names, as globs (e.g. `vercel.json`, `*.platform.json`).
    pub files: Vec<&'static str>,
}

/// How much a finding matters.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Good to know.
    #[default]
    Info,
    /// Worth reading before applying.
    Warning,
    /// Applying is refused while it is open (a required variable without a value).
    Blocker,
}

/// Something a person reads before an import is applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportFinding {
    /// What it is about (`variable.value_needed`, `domain.move`, `framework.detected_again`).
    pub code: String,
    /// How much it matters.
    pub level: Level,
    /// What it is about: a variable's name, a domain, a setting.
    pub subject: String,
    /// What to do about it.
    pub fix: String,
}

/// A feature of the source with no equivalent in One.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unmapped {
    /// The feature (`scheduled_functions`, `edge_rewrites`).
    pub feature: String,
    /// What it is there, and where the docs say what to do instead.
    pub detail: String,
}

/// A variable the source's project sets, by name. Its value is given, copied or defaulted when the
/// import is applied, and never kept in a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportVariable {
    /// Its name.
    pub name: String,
    /// Whether its name looks like a secret's (its value is asked for as a secret).
    #[serde(default)]
    pub secret_like: bool,
    /// The source's default, when it marks one and the name does not look like a secret's: the
    /// value the import sets when no other is given or copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

/// An importer's answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportPlan {
    /// The Git deploy flow's input as `deploy-flow.plan` takes it (`repository`, `ref`, `root`,
    /// `project`, `build`, `variables` by name with where each value comes from, `domain`):
    /// names, never values. Each variable it marks `given` is one of [`ImportPlan::variables`].
    pub flow_input: Value,
    /// What to read first.
    #[serde(default)]
    pub findings: Vec<ImportFinding>,
    /// What has no equivalent.
    #[serde(default)]
    pub unmapped: Vec<Unmapped>,
    /// The variables the project sets, by name (a value comes with the apply, never here). Left
    /// out of the JSON when there is none, so a plan stored before the field reads the same.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<ImportVariable>,
}

impl ImportPlan {
    /// Whether a finding blocks applying.
    #[must_use]
    pub fn blocked(&self) -> bool {
        self.findings.iter().any(|f| f.level == Level::Blocker)
    }
}

/// Why an importer gave no plan.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImportError {
    /// The source is not one this importer reads.
    #[error("this importer does not read it: {0}")]
    Unsupported(String),
    /// The source is malformed (a file that does not parse).
    #[error("the source cannot be read: {0}")]
    Unreadable(String),
    /// The source parses but describes something that cannot be imported.
    #[error("the source cannot be imported: {0}")]
    Invalid(String),
}

/// One importer. Pure: [`Importer::plan`] does no I/O and reads no clock.
pub trait Importer: Send + Sync {
    /// Stable id (`fake`).
    fn id(&self) -> &'static str;

    /// What it reads.
    fn reads(&self) -> Reads;

    /// The plan for `source`.
    ///
    /// # Errors
    /// [`ImportError`] says why there is none.
    fn plan(&self, source: &ImportSource) -> Result<ImportPlan, ImportError>;
}

/// Why an importer was not registered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegisterError {
    /// Another importer holds the id.
    #[error("importer `{0}` is registered twice")]
    Taken(String),
    /// One of its file globs is not a glob.
    #[error("importer `{id}`: `{glob}` is not a file glob")]
    BadGlob {
        /// The importer.
        id: String,
        /// The glob.
        glob: String,
    },
}

struct Entry {
    importer: Arc<dyn Importer>,
    reads: Reads,
    globs: Vec<globset::GlobMatcher>,
}

/// The slot importers register into, in registration order. Cloning shares the registry.
#[derive(Clone, Default)]
pub struct Importers {
    inner: Arc<RwLock<Vec<Entry>>>,
}

impl fmt::Debug for Importers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.ids()).finish()
    }
}

impl Importers {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `importer` (after those registered before it).
    ///
    /// # Errors
    /// [`RegisterError::Taken`] for an id already registered; [`RegisterError::BadGlob`].
    pub fn register(&self, importer: Arc<dyn Importer>) -> Result<(), RegisterError> {
        let reads = importer.reads();
        let mut globs = Vec::with_capacity(reads.files.len());
        for glob in &reads.files {
            let matcher = globset::GlobBuilder::new(glob)
                .literal_separator(true)
                .build()
                .map_err(|_| RegisterError::BadGlob {
                    id: importer.id().to_owned(),
                    glob: (*glob).to_owned(),
                })?
                .compile_matcher();
            globs.push(matcher);
        }
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if list.iter().any(|e| e.importer.id() == importer.id()) {
            return Err(RegisterError::Taken(importer.id().to_owned()));
        }
        list.push(Entry {
            importer,
            reads,
            globs,
        });
        Ok(())
    }

    /// The importer `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn Importer>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|e| e.importer.id() == id)
            .map(|e| e.importer.clone())
    }

    /// The registered ids, in registration order.
    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|e| e.importer.id())
            .collect()
    }

    /// The first importer that reads items of `kind` from `provider`.
    #[must_use]
    pub fn for_item(&self, provider: &str, kind: &str) -> Option<Arc<dyn Importer>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|e| {
                e.reads
                    .item_kinds
                    .iter()
                    .any(|(p, k)| *p == provider && *k == kind)
            })
            .map(|e| e.importer.clone())
    }

    /// The importer of the first glob that matches the file `name` (importers in registration
    /// order, each one's globs in order). Only the name is matched, never a path.
    #[must_use]
    pub fn for_file(&self, name: &str) -> Option<Arc<dyn Importer>> {
        let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|e| e.globs.iter().any(|g| g.is_match(name)))
            .map(|e| e.importer.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::{
        ImportError, ImportFinding, ImportPlan, ImportSource, Importer, Importers, Level, Reads,
        RegisterError,
    };

    struct Named(&'static str, Vec<&'static str>);

    impl Importer for Named {
        fn id(&self) -> &'static str {
            self.0
        }
        fn reads(&self) -> Reads {
            Reads {
                item_kinds: vec![("fake", "app.project")],
                files: self.1.clone(),
            }
        }
        fn plan(&self, _source: &ImportSource) -> Result<ImportPlan, ImportError> {
            Ok(ImportPlan {
                flow_input: json!({ "version": 1, "by": self.0 }),
                findings: vec![ImportFinding {
                    code: "variable.value_needed".into(),
                    level: Level::Blocker,
                    subject: "API_KEY".into(),
                    fix: "give it a value".into(),
                }],
                unmapped: Vec::new(),
                variables: Vec::new(),
            })
        }
    }

    #[test]
    fn for_file_takes_the_first_matching_glob() {
        let importers = Importers::new();
        importers
            .register(Arc::new(Named(
                "first",
                vec!["*.platform.json", "app.yaml"],
            )))
            .unwrap();
        importers
            .register(Arc::new(Named(
                "second",
                vec!["shop.platform.json", "*.toml"],
            )))
            .unwrap();
        // Both match; the first registered wins.
        assert_eq!(
            importers.for_file("shop.platform.json").unwrap().id(),
            "first"
        );
        assert_eq!(importers.for_file("deploy/app.yaml").unwrap().id(), "first");
        // Control: only the second matches.
        assert_eq!(importers.for_file("netlify.toml").unwrap().id(), "second");
        assert!(importers.for_file("README.md").is_none());
        // A glob never matches across a path: only the name is read.
        assert!(importers.for_file("a.platform.json/evil").is_none());
        assert_eq!(
            importers.for_item("fake", "app.project").unwrap().id(),
            "first"
        );
        assert!(importers.for_item("fake", "cloud.server").is_none());
        assert_eq!(
            importers.register(Arc::new(Named("first", vec![]))),
            Err(RegisterError::Taken("first".into()))
        );
        assert!(matches!(
            importers.register(Arc::new(Named("bad", vec!["[unclosed"]))),
            Err(RegisterError::BadGlob { .. })
        ));
        assert_eq!(importers.ids(), vec!["first", "second"]);
    }

    #[test]
    fn a_plan_with_a_blocker_is_blocked() {
        let plan = Named("x", vec![])
            .plan(&ImportSource::ProjectFile {
                name: "a".into(),
                content: Vec::new(),
            })
            .unwrap();
        assert!(plan.blocked());
        let open = ImportPlan {
            findings: Vec::new(),
            ..plan
        };
        assert!(!open.blocked());
        assert_eq!(
            serde_json::to_value(Level::Blocker).unwrap(),
            json!("blocker")
        );
    }
}
