//! What a step's outputs carry of what it was given (spec 082 / H61).
//!
//! A kind's outputs are its own (computed: an address, a release id) unless it declares that some
//! give back what the step was given ([`crate::step::StepKindSpec::carries`]: an echo of its
//! `with`). Through such an output, `{{steps.<id>.<output>}}` reads whatever step `<id>`'s own
//! `with` and `on` read, as far back as carried outputs go: a value a trigger filled stays chosen
//! by nobody after a step passed it on, and a webhook's field stays out of a target. The `flows`
//! plugin follows it for who chose a child run's inputs (`reach`), the validator for a step's
//! target.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::doc::Document;
use crate::placeholder::{self, Namespace};
use crate::step::StepKindSpec;

/// What a placeholder reads: its namespace and its words (`(Inputs, ["app"])`).
pub type Read = (Namespace, Vec<String>);

/// The reads each carried output of a document stands for, by step and output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Carried {
    by: BTreeMap<(String, String), BTreeSet<Read>>,
}

/// Every read of `text` (none when it is malformed: the validator refuses it).
fn plain_reads(text: &str) -> BTreeSet<Read> {
    placeholder::references(text)
        .map(|found| found.into_iter().map(|r| (r.namespace, r.path)).collect())
        .unwrap_or_default()
}

impl Carried {
    /// What `document`'s steps carry, with `kind_of` giving a step kind's spec (none for a kind
    /// that is not registered: it carries nothing anyone can run).
    #[must_use]
    pub fn of(document: &Document, kind_of: &dyn Fn(&str) -> Option<StepKindSpec>) -> Self {
        let carriers: Vec<(&String, &'static [&'static str])> = document
            .steps
            .iter()
            .filter_map(|(id, step)| {
                kind_of(&step.kind)
                    .map(|spec| spec.carries)
                    .filter(|c| !c.is_empty())
                    .map(|c| (id, c))
            })
            .collect();
        let mut out = Self::default();
        // A carried output may read another's: until nothing changes, at most once per step (the
        // validator keeps placeholders to earlier steps, so a chain is never longer).
        for _ in 0..=carriers.len() {
            let mut changed = false;
            for (id, outputs) in &carriers {
                let step = &document.steps[*id];
                let mut reads = BTreeSet::new();
                placeholder::walk_strings(&Value::Object(step.with.clone()), "", &mut |_, text| {
                    reads.extend(out.reads(text));
                });
                if let Some(on) = &step.on {
                    reads.extend(out.reads(on.id()));
                }
                for output in *outputs {
                    let slot = out
                        .by
                        .entry(((*id).clone(), (*output).to_owned()))
                        .or_default();
                    if *slot != reads {
                        slot.clone_from(&reads);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        out
    }

    /// What `text` reads: its own placeholders, and for each carried output it names, what that
    /// output stands for.
    #[must_use]
    pub fn reads(&self, text: &str) -> BTreeSet<Read> {
        let mut out = plain_reads(text);
        let carried: Vec<BTreeSet<Read>> = out
            .iter()
            .filter(|(namespace, _)| *namespace == Namespace::Steps)
            .filter_map(|(_, path)| match path.as_slice() {
                [step, output, ..] => self.by.get(&(step.clone(), output.clone())).cloned(),
                _ => None,
            })
            .collect();
        for reads in carried {
            out.extend(reads);
        }
        out
    }

    /// Whether the document has no carried output at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::Carried;
    use crate::doc;
    use crate::placeholder::Namespace;
    use crate::step::{Output, StepKindSpec, ValueKind};

    const OUTPUTS: &[Output] = &[
        Output {
            name: "echo",
            kind: ValueKind::String,
            description: "What it was given.",
        },
        Output {
            name: "id",
            kind: ValueKind::String,
            description: "What it made.",
        },
    ];

    fn kind_of(id: &str) -> Option<StepKindSpec> {
        (id == "relay").then_some(StepKindSpec {
            outputs: OUTPUTS,
            carries: &["echo"],
            ..StepKindSpec::new("relay", "test", "Relay")
        })
    }

    /// A carried output reads what its step was given, through a chain of carriers; an output the
    /// kind computes reads nothing.
    #[test]
    fn a_carried_output_reads_what_its_step_was_given() {
        let document = doc::from_value(&json!({
            "schema": "ever-flow/v1", "name": "n",
            "inputs": { "app": { "type": "string" } },
            "steps": {
                "a": { "kind": "relay", "with": { "text": "{{trigger.app}}" } },
                "b": { "kind": "relay", "with": { "text": "x-{{steps.a.echo}}", "and": ["{{inputs.app}}"] } },
                "c": { "kind": "other", "with": { "text": "{{trigger.app}}" } }
            },
            "edges": [{ "from": "a", "to": "b", "when": "success" }, { "from": "b", "to": "c", "when": "success" }]
        }))
        .unwrap();
        let carried = Carried::of(&document, &kind_of);
        let trigger = (Namespace::Trigger, vec!["app".to_owned()]);
        let input = (Namespace::Inputs, vec!["app".to_owned()]);
        assert!(carried.reads("{{steps.a.echo}}").contains(&trigger));
        let through = carried.reads("{{ steps.b.echo }}");
        assert!(
            through.contains(&trigger) && through.contains(&input),
            "{through:?}"
        );
        // Control: what a kind computes, and a kind that declares nothing, carry nothing.
        assert_eq!(
            carried.reads("{{steps.a.id}}"),
            BTreeSet::from([(Namespace::Steps, vec!["a".to_owned(), "id".to_owned()])])
        );
        assert!(!carried.reads("{{steps.c.echo}}").contains(&trigger));
        assert!(Carried::of(&document, &|_| None).is_empty());
    }
}
