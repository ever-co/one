//! Who chooses what a workflow's steps act on. A step acts with its saver's rights,
//! so whoever chooses its target or another of its parameters through an input must hold the
//! step's permission too: the person who starts a run (the inputs they give), and for a child run
//! of `run_workflow`, the parent workflow's saver (who wrote what the step gives the child) and
//! whoever chose the parent inputs that is filled from. The rule follows an input down a chain of
//! `run_workflow` steps: at save and at a start over the children's current versions, and again
//! when each child run starts, over the version it will run.
//!
//! What a trigger fills (`{{trigger.…}}`) is chosen by nobody: a chooser with no rights,
//! so a trigger's field handed to a child never reaches a step's target or another parameter
//! there, whichever trigger fills it and whoever saved the parent, except a parameter its kind
//! declares only data (`StepKindSpec::data`: a notification's title, a child run's inputs, which
//! are followed into the child). Its hosts, and every parameter a kind
//! does not declare so, stay out of a trigger's reach. It is followed as the input [`TRIGGER`].
//! The workflow's own steps keep the validator's rule for a trigger's fields (a webhook's never a
//! target, an event's may name what the event is about: scenario 1).

use std::collections::BTreeSet;

use ever_one_core::{OneError, WorkspaceId};
use ever_one_flow_api::carry::Carried;
use ever_one_flow_api::placeholder::{self, Namespace};
use ever_one_flow_api::{Document, Problem};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::PgConnection;

use crate::Deps;
use crate::run::MAX_DEPTH;
use crate::store::{self, pg};

/// Someone who chose some of a run's inputs, with the permissions they held when they did (only
/// those a step kind needs; a role's other permissions are no step's business).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Chooser {
    /// Who, for a refusal: "whoever started the run", "the saver of `wfl_…`".
    pub(crate) who: String,
    /// The step kinds' permissions they held.
    pub(crate) may: BTreeSet<String>,
    /// The inputs of the run they chose.
    pub(crate) inputs: BTreeSet<String>,
}

impl Chooser {
    /// Whether a person chose (every parameter of a step is theirs to need the step's permission
    /// for) or nobody did ([`nobody`]).
    pub(crate) fn by(&self) -> By {
        if self.who == NOBODY {
            By::Nobody
        } else {
            By::Someone
        }
    }
}

/// Who chose an input, for which parameters of a step it may not reach without the step's
/// permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum By {
    /// Someone with rights: every parameter, data or not.
    Someone,
    /// Nobody, for what a trigger fills: every parameter but those the kind declares only
    /// data.
    Nobody,
}

/// A permission whoever chooses an input needs, and the step that needs it (`wfl_…/step` below a
/// child run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Need {
    pub(crate) permission: &'static str,
    pub(crate) step: String,
}

/// What a trigger fills, followed as if it were an input (no input is named so): any
/// `{{trigger.…}}` reads it.
pub(crate) const TRIGGER: &str = "{trigger}";

/// The run inputs any string inside `value` reads (`{{inputs.<name>…}}`), by name, and
/// [`TRIGGER`] when one reads a trigger's fields, also through an earlier step's output that gives
/// back what that step was given (`carried`).
fn inputs_read(carried: &Carried, value: &Value, out: &mut BTreeSet<String>) {
    placeholder::walk_strings(value, "", &mut |_, text| text_reads(carried, text, out));
}

/// The run inputs one string reads, as [`inputs_read`] names them.
fn text_reads(carried: &Carried, text: &str, out: &mut BTreeSet<String>) {
    for (namespace, path) in carried.reads(text) {
        match namespace {
            Namespace::Inputs => {
                if let Some(name) = path.first() {
                    out.insert(name.clone());
                }
            }
            Namespace::Trigger => {
                out.insert(TRIGGER.to_owned());
            }
            _ => {}
        }
    }
}

/// What `document`'s steps give back of what they were given: a
/// trigger's value an earlier step passed on through such an output is still chosen by nobody,
/// and an input still by whoever chose it. An output a kind computes is its own.
pub(crate) fn carried(deps: &Deps, document: &Document) -> Carried {
    Carried::of(document, &|kind| deps.steps.get(kind).map(|k| k.spec))
}

/// Every input of a child run: what a `run_workflow` step hands on when one placeholder fills its
/// child's `inputs` whole (`"inputs": "{{trigger.body}}"`), so any input could come from it.
pub(crate) const EVERY_INPUT: &str = "{every input}";

/// Whether `read` (what a value or a step reads) reads any of `from`: with [`EVERY_INPUT`] in
/// `from`, any input of the run at all.
fn reads_any(read: &BTreeSet<String>, from: &BTreeSet<String>) -> bool {
    if from.contains(EVERY_INPUT) {
        read.iter().any(|name| name != TRIGGER)
    } else {
        !read.is_disjoint(from)
    }
}

/// [`TRIGGER`] alone: what a trigger fills.
fn filled_by_a_trigger() -> BTreeSet<String> {
    BTreeSet::from([TRIGGER.to_owned()])
}

/// The chooser of the child inputs a `run_workflow` step fills from a trigger's fields:
/// nobody, with no rights, so no child step acts on them. `None` when it fills none.
pub(crate) fn nobody(carried: &Carried, with: &Map<String, Value>) -> Option<Chooser> {
    let inputs = handed(carried, with, Some(&filled_by_a_trigger()));
    (!inputs.is_empty()).then(|| Chooser {
        who: NOBODY.to_owned(),
        may: BTreeSet::new(),
        inputs,
    })
}

/// How a refusal names the chooser of what a trigger fills.
const NOBODY: &str = "nobody (a trigger filled it)";

/// The permissions any registered step kind needs: what a chooser's rights are kept to.
pub(crate) fn kind_permissions(deps: &Deps, held: &BTreeSet<String>) -> BTreeSet<String> {
    deps.steps
        .ids()
        .into_iter()
        .filter_map(|id| deps.steps.get(id))
        .map(|kind| kind.spec.permission)
        .filter(|p| !p.is_empty() && held.contains(*p))
        .map(str::to_owned)
        .collect()
}

/// The steps of `document` that act with the saver's rights on something one of `inputs`
/// chooses: the kind needs a permission and the step's target or another parameter reads the
/// input; when nobody chose it, a parameter the kind declares only data does not count.
pub(crate) fn aimed(
    deps: &Deps,
    document: &Document,
    inputs: &BTreeSet<String>,
    by: By,
) -> Vec<Need> {
    let mut out = Vec::new();
    if inputs.is_empty() {
        return out;
    }
    let carried = carried(deps, document);
    for (id, step) in &document.steps {
        let Some(kind) = deps.steps.get(&step.kind) else {
            continue;
        };
        if kind.spec.permission.is_empty() {
            continue;
        }
        let mut read = BTreeSet::new();
        placeholder::walk_strings(&Value::Object(step.with.clone()), "", &mut |at, text| {
            if by == By::Someone || !kind.spec.is_data(at) {
                text_reads(&carried, text, &mut read);
            }
        });
        if let Some(on) = &step.on {
            text_reads(&carried, on.id(), &mut read);
        }
        if reads_any(&read, inputs) {
            out.push(Need {
                permission: kind.spec.permission,
                step: id.clone(),
            });
        }
    }
    out
}

/// The inputs of a child run that a `run_workflow` step's `with` fills from `from` (the parent
/// run's inputs, [`TRIGGER`] for what a trigger fills), or every input it gives the child when
/// `from` is `None`. One placeholder that fills the child's `inputs` whole hands on
/// [`EVERY_INPUT`].
pub(crate) fn handed(
    carried: &Carried,
    with: &Map<String, Value>,
    from: Option<&BTreeSet<String>>,
) -> BTreeSet<String> {
    let reads = |value: &Value| {
        from.is_none_or(|from| {
            let mut read = BTreeSet::new();
            inputs_read(carried, value, &mut read);
            reads_any(&read, from)
        })
    };
    match with.get("inputs") {
        Some(Value::Object(given)) => given
            .iter()
            .filter(|(_, value)| reads(value))
            .map(|(name, _)| name.clone())
            .collect(),
        Some(whole @ Value::String(_)) if reads(whole) => BTreeSet::from([EVERY_INPUT.to_owned()]),
        _ => BTreeSet::new(),
    }
}

/// The current version's document of `workflow`, if it is a live workflow of `workspace`, read
/// through `conn` (a start's transaction reads it through its own connection).
async fn current(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    workflow: &str,
) -> Result<Option<Document>, OneError> {
    let Ok(found) = store::live_workflow(&mut *conn, workspace, workflow).await else {
        return Ok(None);
    };
    Ok(
        crate::runs::version_row(&mut *conn, workflow, found.current_version)
            .await?
            .map(|v| v.document),
    )
}

/// What whoever chooses `inputs` of a run of `document` (at `depth`: 0 for a run started by hand)
/// needs: the steps aimed at them, and through each `run_workflow` step that hands them on, the
/// same in the child's current version, as deep as runs nest.
pub(crate) async fn needed(
    deps: &Deps,
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    document: &Document,
    inputs: &BTreeSet<String>,
    (depth, by): (u32, By),
) -> Result<Vec<Need>, OneError> {
    let mut out = aimed(deps, document, inputs, by);
    out.extend(
        handed_on(deps, conn, workspace, document, inputs, (depth, by))
            .await?
            .into_iter()
            .map(|(_, need)| need),
    );
    Ok(out)
}

/// The children's half of [`needed`]: through each `run_workflow` step of `document` that hands
/// on any of `inputs`, what the child's current version does with them, as deep as runs nest,
/// with the step that hands them on.
async fn handed_on(
    deps: &Deps,
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    document: &Document,
    inputs: &BTreeSet<String>,
    (depth, by): (u32, By),
) -> Result<Vec<(String, Need)>, OneError> {
    let mut out = Vec::new();
    if depth >= MAX_DEPTH {
        return Ok(out);
    }
    let carried = carried(deps, document);
    for (id, step) in &document.steps {
        let Some(child) = (step.kind == "run_workflow")
            .then(|| step.with.get("workflow").and_then(Value::as_str))
            .flatten()
        else {
            continue;
        };
        let handed = handed(&carried, &step.with, Some(inputs));
        if handed.is_empty() {
            continue;
        }
        let Some(below) = current(&mut *conn, workspace, child).await? else {
            continue;
        };
        for need in Box::pin(needed(
            deps,
            &mut *conn,
            workspace,
            &below,
            &handed,
            (depth + 1, by),
        ))
        .await?
        {
            out.push((
                id.clone(),
                Need {
                    permission: need.permission,
                    step: format!("{child}/{}", need.step),
                },
            ));
        }
    }
    Ok(out)
}

/// The start-time check: a start of `document` (by hand, a replay, a trigger) is refused
/// when it hands a trigger's field to a child input that a step of the child's current version
/// acts on. The words of the refusal.
///
/// # Errors
/// Storage failures.
pub(crate) async fn trigger_refusal(
    deps: &Deps,
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    document: &Document,
) -> Result<Option<String>, OneError> {
    let needs: Vec<Need> = handed_on(
        deps,
        conn,
        workspace,
        document,
        &filled_by_a_trigger(),
        (0, By::Nobody),
    )
    .await?
    .into_iter()
    .map(|(_, need)| need)
    .collect();
    Ok(refusal(&needs, &BTreeSet::new(), NOBODY))
}

/// Each permission a document's `run_workflow` steps need from its saver for what they give
/// their children (their current versions), with the step that gives it.
pub(crate) async fn child_needs(
    deps: &Deps,
    workspace: WorkspaceId,
    document: &Document,
) -> Result<Vec<(String, Need)>, OneError> {
    let mut out = Vec::new();
    let carried = carried(deps, document);
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    for (id, step) in &document.steps {
        let Some(child) = (step.kind == "run_workflow")
            .then(|| step.with.get("workflow").and_then(Value::as_str))
            .flatten()
        else {
            continue;
        };
        let Some(below) = current(&mut conn, workspace, child).await? else {
            continue;
        };
        for need in needed(
            deps,
            &mut conn,
            workspace,
            &below,
            &handed(&carried, &step.with, None),
            (1, By::Someone),
        )
        .await?
        {
            out.push((
                id.clone(),
                Need {
                    permission: need.permission,
                    step: format!("{child}/{}", need.step),
                },
            ));
        }
    }
    Ok(out)
}

/// The save-time half: a `run_workflow` step may give its child only what its saver may act
/// on with the child's rights (`permission.missing`), and never what a trigger fills, which nobody
/// chose (`on.untrusted`): neither a webhook's caller nor an event's source.
pub(crate) async fn problems(
    deps: &Deps,
    workspace: WorkspaceId,
    document: &Document,
    held: &BTreeSet<String>,
) -> Result<Vec<Problem>, OneError> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for (id, need) in child_needs(deps, workspace, document).await? {
        if held.contains(need.permission) || !seen.insert((id.clone(), need.permission)) {
            continue;
        }
        found.push(
            Problem::new(
                "permission.missing",
                format!("/steps/{id}/with/inputs"),
                format!(
                    "`{}` acts with its saver's rights on what this step gives it; giving it needs `{}`, which your role does not include",
                    need.step, need.permission
                ),
            )
            .at_step(id.clone()),
        );
    }
    let mut untrusted = BTreeSet::new();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    for (id, need) in handed_on(
        deps,
        &mut conn,
        workspace,
        document,
        &filled_by_a_trigger(),
        (0, By::Nobody),
    )
    .await?
    {
        if !untrusted.insert(id.clone()) {
            continue;
        }
        found.push(
            Problem::new(
                "on.untrusted",
                format!("/steps/{id}/with/inputs"),
                format!(
                    "`{}` would act on what a trigger fills, which nobody chose: give it a value of your own, or take it from an input",
                    need.step
                ),
            )
            .at_step(id),
        );
    }
    Ok(found)
}

/// The first need of `needs` that `may` lacks, as the refusal's words for `who`.
pub(crate) fn refusal(needs: &[Need], may: &BTreeSet<String>, who: &str) -> Option<String> {
    needs.iter().find(|n| !may.contains(n.permission)).map(|n| {
        format!(
            "input_target: step `{}` acts with its saver's rights on what {who} chose; that needs `{}`",
            n.step, n.permission
        )
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use ever_one_flow_api::carry::Carried;
    use serde_json::json;

    #[test]
    fn a_child_is_handed_what_its_inputs_read() {
        let none = Carried::default();
        let with = json!({ "workflow": "wfl_x", "inputs": {
            "app": "{{inputs.app}}", "fixed": "res_a", "both": "{{ inputs.env }}-{{inputs.app}}"
        } });
        let with = with.as_object().unwrap();
        let from = BTreeSet::from(["app".to_owned()]);
        assert_eq!(
            super::handed(&none, with, Some(&from)),
            BTreeSet::from(["app".to_owned(), "both".to_owned()])
        );
        assert_eq!(super::handed(&none, with, None).len(), 3);
        assert!(super::handed(&none, with, Some(&BTreeSet::new())).is_empty());
    }

    /// A trigger's field is followed as [`super::TRIGGER`], wherever it is written, and its
    /// chooser is nobody, with no rights.
    #[test]
    fn what_a_trigger_fills_is_handed_on_as_chosen_by_nobody() {
        let none = Carried::default();
        let with = json!({ "workflow": "wfl_x", "inputs": {
            "app": "{{trigger.body.app}}", "deep": ["{{ trigger.app }}"],
            "mixed": "{{inputs.env}}-{{trigger.app}}", "own": "{{inputs.app}}", "fixed": "res_a"
        } });
        let with = with.as_object().unwrap();
        let trigger = super::filled_by_a_trigger();
        let filled = BTreeSet::from(["app".to_owned(), "deep".to_owned(), "mixed".to_owned()]);
        assert_eq!(super::handed(&none, with, Some(&trigger)), filled);
        let nobody = super::nobody(&none, with).unwrap();
        assert!(nobody.may.is_empty());
        assert_eq!(nobody.inputs, filled);
        let own =
            json!({ "workflow": "wfl_x", "inputs": { "app": "{{inputs.app}}", "fixed": "res_a" } });
        assert!(super::nobody(&none, own.as_object().unwrap()).is_none());
        // A webhook's body handed whole fills every input of the child; a parent's own input
        // handed whole is not a trigger's.
        let whole = json!({ "workflow": "wfl_x", "inputs": "{{trigger.body}}" });
        assert_eq!(
            super::nobody(&none, whole.as_object().unwrap())
                .unwrap()
                .inputs,
            BTreeSet::from([super::EVERY_INPUT.to_owned()])
        );
        let forwarded = json!({ "workflow": "wfl_x", "inputs": "{{inputs.all}}" });
        assert!(super::nobody(&none, forwarded.as_object().unwrap()).is_none());
        assert_eq!(
            super::handed(&none, forwarded.as_object().unwrap(), None),
            BTreeSet::from([super::EVERY_INPUT.to_owned()])
        );
        let every = BTreeSet::from([super::EVERY_INPUT.to_owned()]);
        assert!(super::reads_any(
            &BTreeSet::from(["app".to_owned()]),
            &every
        ));
        assert!(!super::reads_any(
            &BTreeSet::from([super::TRIGGER.to_owned()]),
            &every
        ));
        let need = super::Need {
            permission: "test:run",
            step: "wfl_x/deploy".into(),
        };
        assert!(
            super::refusal(&[need], &nobody.may, &nobody.who)
                .is_some_and(|r| r.contains("input_target") && r.contains("nobody"))
        );
    }
}
