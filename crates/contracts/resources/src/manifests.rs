//! Manifest formats (spec 022 / H01 decision 19): how a config-as-code document (the App manifest
//! `ever-app.json`, later Compose files and others, spec H37) becomes resources, and back.
//!
//! The format's owner (the `apps` plugin for `ever-app.json`) registers a [`ManifestFormat`] in
//! the [`ManifestFormats`] slot; the `resources` plugin's `import` and `export` actions use it,
//! so neither plugin depends on the other. A format only translates: the `resources` plugin
//! validates each declared spec against its kind, computes the plan, and writes.

use std::sync::{Arc, PoisonError, RwLock};

use ever_app_capability::CapabilityReport;
use ever_one_deploy_api::workload_target::TargetKind;
use serde::Serialize;
use serde_json::Value;

use crate::labels::Labels;
use crate::schema::Problem;

/// The system label naming the manifest a resource was imported from.
pub const MANIFEST_LABEL: &str = "ever.manifest";

/// One resource a manifest declares, in one environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeclaredResource {
    /// The project environment's name.
    pub environment: String,
    /// The kind.
    pub kind: String,
    /// The name (unique in the environment).
    pub name: String,
    /// The kind's spec.
    pub spec: Value,
    /// Its labels (system `ever.*` labels the format sets, such as [`MANIFEST_LABEL`]).
    pub labels: Labels,
}

/// What a manifest declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Declaration {
    /// The manifest's id (the value of [`MANIFEST_LABEL`] on its resources).
    pub manifest: String,
    /// The environments its resources live in (created when the project lacks one).
    pub environments: Vec<String>,
    /// Its resources.
    pub resources: Vec<DeclaredResource>,
    /// What the format read but did not map, for the import's report (`path: why`): a format
    /// that maps everything has none (spec 026 / H05 decision 17: never dropped silently).
    pub notes: Vec<String>,
}

/// Where a document is declared for (spec 089 / H68 decision 9): the kind of target it is placed on,
/// what that target can give (its capability report, when it has one), and the environment the
/// import names. A format that does not depend on the place ignores it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeclareCx {
    /// The kind of target the resources go to, when the import names one.
    pub target_kind: Option<TargetKind>,
    /// What that target can give.
    pub report: Option<CapabilityReport>,
    /// The environment the import names (a format whose documents name none takes it).
    pub environment: Option<String>,
}

/// A resource as an export reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExistingResource {
    /// The environment's name.
    pub environment: String,
    /// The kind.
    pub kind: String,
    /// The name.
    pub name: String,
    /// The spec.
    pub spec: Value,
    /// The labels.
    pub labels: Labels,
}

/// A config-as-code format.
pub trait ManifestFormat: Send + Sync {
    /// The format's id (`ever-app`).
    fn id(&self) -> &'static str;

    /// Whether `doc` is a document of this format.
    fn accepts(&self, doc: &Value) -> bool;

    /// Whether the format's documents name the environments their resources live in. One that
    /// names none (a Compose file) takes the import's `environment` instead (spec 026 / H05).
    fn names_environments(&self) -> bool {
        true
    }

    /// The resources `doc` declares.
    ///
    /// # Errors
    /// Every problem of the document, with its pointer.
    fn declare(&self, doc: &Value) -> Result<Declaration, Vec<Problem>>;

    /// The resources `doc` declares for the place `cx` (spec 089 / H68): an App document chooses
    /// its form and its needs by the target. The default is [`ManifestFormat::declare`], so the
    /// formats that do not depend on the place are unchanged.
    ///
    /// # Errors
    /// Every problem of the document, with its pointer.
    fn declare_for(&self, doc: &Value, _cx: &DeclareCx) -> Result<Declaration, Vec<Problem>> {
        self.declare(doc)
    }

    /// The document the resources describe (`manifest`: which one, when several are imported).
    ///
    /// # Errors
    /// Resources the format cannot express, or no `manifest` named among several.
    fn export(
        &self,
        project: &str,
        manifest: Option<&str>,
        resources: &[ExistingResource],
    ) -> Result<Value, Vec<Problem>>;
}

/// The formats this platform reads.
#[derive(Clone, Default)]
pub struct ManifestFormats {
    inner: Arc<RwLock<Vec<Arc<dyn ManifestFormat>>>>,
}

impl std::fmt::Debug for ManifestFormats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManifestFormats")
            .field("formats", &self.ids())
            .finish()
    }
}

impl ManifestFormats {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a format (a later one with the same id replaces the earlier).
    pub fn register(&self, format: Arc<dyn ManifestFormat>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|f| f.id() != format.id());
        list.push(format);
    }

    /// Every format's id.
    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|f| f.id())
            .collect()
    }

    /// The format with this id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn ManifestFormat>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|f| f.id() == id)
            .cloned()
    }

    /// The first format that accepts `doc`.
    #[must_use]
    pub fn find(&self, doc: &Value) -> Option<Arc<dyn ManifestFormat>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|f| f.accepts(doc))
            .cloned()
    }
}

/// The JSON Pointers at which `after` differs from `before` (an added, removed or changed leaf
/// or a changed array), sorted: what an import plan reports as an update's changed paths.
#[must_use]
pub fn changed_paths(before: &Value, after: &Value) -> Vec<String> {
    let mut out = Vec::new();
    diff(before, after, "", &mut out);
    out.sort();
    out
}

fn diff(before: &Value, after: &Value, at: &str, out: &mut Vec<String>) {
    match (before, after) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, va) in a {
                let here = crate::schema::child(at, k);
                match b.get(k) {
                    Some(vb) => diff(va, vb, &here, out),
                    None => out.push(here),
                }
            }
            for k in b.keys().filter(|k| !a.contains_key(*k)) {
                out.push(crate::schema::child(at, k));
            }
        }
        (a, b) if a == b => {}
        _ => out.push(if at.is_empty() {
            "/".to_owned()
        } else {
            at.to_owned()
        }),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        Declaration, DeclareCx, ExistingResource, ManifestFormat, Problem, TargetKind, Value,
        changed_paths,
    };

    /// A format that does not depend on the place.
    struct Plain;

    impl ManifestFormat for Plain {
        fn id(&self) -> &'static str {
            "plain"
        }
        fn accepts(&self, _: &Value) -> bool {
            true
        }
        fn declare(&self, doc: &Value) -> Result<Declaration, Vec<Problem>> {
            Ok(Declaration {
                manifest: doc["name"].as_str().unwrap_or_default().to_owned(),
                environments: Vec::new(),
                resources: Vec::new(),
                notes: Vec::new(),
            })
        }
        fn export(
            &self,
            _: &str,
            _: Option<&str>,
            _: &[ExistingResource],
        ) -> Result<Value, Vec<Problem>> {
            Ok(Value::Null)
        }
    }

    #[test]
    fn a_format_that_does_not_depend_on_the_place_declares_as_before() {
        let doc = json!({ "name": "shop" });
        let cx = DeclareCx {
            target_kind: Some(TargetKind::Node),
            report: None,
            environment: Some("production".to_owned()),
        };
        assert_eq!(Plain.declare_for(&doc, &cx), Plain.declare(&doc));
        assert_eq!(
            Plain.declare_for(&doc, &DeclareCx::default()),
            Plain.declare(&doc)
        );
    }

    #[test]
    fn changed_paths_name_each_difference() {
        let a = json!({ "image": "x:1", "processes": [{ "name": "web" }], "env": { "A": "1", "B": "2" } });
        let b = json!({ "image": "x:2", "processes": [{ "name": "web" }], "env": { "A": "1", "C": "3" } });
        assert_eq!(changed_paths(&a, &b), ["/env/B", "/env/C", "/image"]);
        assert!(changed_paths(&a, &a).is_empty());
        assert_eq!(changed_paths(&json!([1]), &json!([2])), ["/"]);
    }
}
