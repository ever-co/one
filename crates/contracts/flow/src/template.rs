//! Templates: documents with inputs that plugins ship (spec 082 decision 11), and the
//! [`FlowTemplates`] slot. A workspace's own templates live in the `flows` plugin's tables; the
//! gallery shows both, and a template whose kinds are missing says which plugin it needs.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use serde::Serialize;

use crate::catalogue;
use crate::doc::{self, Document};
use crate::step::valid_id;
use crate::validate::KindsView;

/// A template a plugin ships.
#[derive(Debug, Clone, Copy)]
pub struct Template {
    /// Its id (`deploy_on_push`), unique across plugins.
    pub id: &'static str,
    /// The plugin that ships it.
    pub owner: &'static str,
    /// What a person calls it.
    pub title: &'static str,
    /// Who it is for (`developers`, `operators`), for the gallery's filters.
    pub audience: &'static [&'static str],
    /// A sentence about it.
    pub description: &'static str,
    /// The document (JSON or YAML) with its inputs.
    pub document: &'static str,
}

impl Template {
    /// The parsed document.
    ///
    /// # Errors
    /// The document's problems (a template that does not parse is refused at registration).
    pub fn parse(&self) -> Result<Document, Vec<crate::validate::Problem>> {
        doc::parse(self.document)
    }
}

/// A kind a template uses that nobody has registered, and who should.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Need {
    /// `step` or `trigger`.
    pub what: &'static str,
    /// The kind's id.
    pub kind: String,
    /// The plugin expected to register it, when the catalogue knows.
    pub plugin: Option<&'static str>,
}

/// What a document needs that `kinds` does not have.
#[must_use]
pub fn needs(document: &Document, kinds: &dyn KindsView) -> Vec<Need> {
    let mut out = Vec::new();
    for kind in document.step_kinds() {
        if kinds.step(&kind).is_none() {
            out.push(Need {
                what: "step",
                plugin: catalogue::step(&kind).map(|p| p.owner),
                kind,
            });
        }
    }
    for kind in document.trigger_kinds() {
        if kinds.trigger(&kind).is_none() {
            out.push(Need {
                what: "trigger",
                plugin: catalogue::trigger(&kind).map(|p| p.owner),
                kind,
            });
        }
    }
    out
}

/// The slot plugins register their templates into. Cloning shares the same registry.
#[derive(Clone, Default)]
pub struct FlowTemplates {
    inner: Arc<RwLock<BTreeMap<&'static str, Template>>>,
}

impl fmt::Debug for FlowTemplates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.ids()).finish()
    }
}

impl FlowTemplates {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a template. An id is taken once; a malformed id or a document that does not
    /// parse is refused. Answers whether it was taken.
    #[must_use = "a refused template is not in the gallery"]
    pub fn register(&self, template: Template) -> bool {
        if !valid_id(template.id) || template.parse().is_err() {
            return false;
        }
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if map.contains_key(template.id) {
            return false;
        }
        map.insert(template.id, template);
        true
    }

    /// The template `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Template> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .copied()
    }

    /// Every template, by id.
    #[must_use]
    pub fn all(&self) -> Vec<Template> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .copied()
            .collect()
    }

    /// The registered ids, sorted.
    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{FlowTemplates, Template, needs};
    use crate::step::{FlowSteps, Runner, StepKindSpec};
    use crate::testing::ScriptedStep;
    use crate::trigger::FlowTriggers;
    use crate::validate::Kinds;
    use std::sync::Arc;

    const NIGHTLY: Template = Template {
        id: "nightly_backup",
        owner: "backups",
        title: "Nightly backup",
        audience: &["operators"],
        description: "Back up every night.",
        document: r#"{"schema":"ever-flow/v1","name":"Nightly backup",
            "triggers":[{"kind":"schedule","filter":{"cron":"0 2 * * *"}}],
            "steps":{"backup":{"kind":"backup"},"tell":{"kind":"notify"}},
            "edges":[{"from":"backup","to":"tell","when":"always"}]}"#,
    };

    #[test]
    fn a_template_needing_a_missing_kind_names_the_plugin() {
        let kinds = Kinds::new(FlowSteps::new(), FlowTriggers::new());
        let doc = NIGHTLY.parse().unwrap();
        let missing = needs(&doc, &kinds);
        assert_eq!(missing.len(), 3);
        let backup = missing.iter().find(|n| n.kind == "backup").unwrap();
        assert_eq!(backup.plugin, Some("backups"));
        assert_eq!(
            missing.iter().find(|n| n.kind == "schedule").unwrap().what,
            "trigger"
        );
        // Control: once the kinds are registered, nothing is missing.
        for id in ["backup", "notify"] {
            assert!(
                kinds
                    .steps
                    .register(
                        StepKindSpec::new(id, "p", "T"),
                        Runner::Code(Arc::new(ScriptedStep::new())),
                    )
                    .taken()
            );
        }
        assert!(
            kinds
                .triggers
                .register(
                    crate::trigger::TriggerKindSpec::new("schedule", "flows", "On a schedule"),
                    None,
                )
                .taken()
        );
        assert_eq!(needs(&doc, &kinds), [] as [crate::template::Need; 0]);
    }

    #[test]
    fn templates_register_once_and_must_parse() {
        let templates = FlowTemplates::new();
        assert!(templates.register(NIGHTLY));
        assert!(!templates.register(NIGHTLY));
        assert!(!templates.register(Template {
            id: "broken",
            document: "{ not json",
            ..NIGHTLY
        }));
        assert!(!templates.register(Template {
            id: "Bad Id",
            ..NIGHTLY
        }));
        assert_eq!(templates.ids(), vec!["nightly_backup"]);
    }
}
