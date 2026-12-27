//! The step kinds the engine itself carries out (spec 082 / H61 plan §6): `if` (a condition over
//! placeholders, with `true` and `false` edges), `run_workflow` (a child run, at most three deep)
//! and `approve` (the run waits for a person; the fallback until H23's approvals). Their runner is
//! the run program: the registration gives editors and agents their schemas and the save-time
//! checks.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_flow_api::step::{OnRule, ValueKind};
use ever_one_flow_api::{
    CheckEnv, Condition, FlowSteps, Output, Polled, Problem, Runner, StepCheck, StepDoc, StepEnv,
    StepFault, StepInput, StepKind, StepKindSpec, StepRun,
};
use serde_json::{Value, json};

use crate::run::MAX_DEPTH;

const OWNER: &str = "flows";

fn if_inputs() -> Value {
    json!({ "type": "object", "additionalProperties": false, "required": ["condition"],
            "properties": { "condition": { "type": "object",
                "description": "all / any / not, or { left, op, right } with op eq, ne, lt, le, gt, ge, contains, matches, exists." } } })
}

fn run_workflow_inputs() -> Value {
    json!({ "type": "object", "additionalProperties": false, "required": ["workflow"],
            "properties": {
                "workflow": { "type": "string", "maxLength": 64, "description": "The workflow to run (wfl_…), in this workspace. The child run starts only within seven days of when this run began (or the oldest run above it, for a replay or a child run); later, the step fails with replay_too_old, as after an approval answered late in its default wait, more than seven days after this run began." },
                "inputs": { "type": "object", "description": "Its inputs." } } })
}

fn approve_inputs() -> Value {
    json!({ "type": "object", "additionalProperties": false,
            "properties": {
                "permission": { "type": "string", "maxLength": 80, "description": "Who may approve (default flows:approve)." },
                "plan_text": { "type": "string", "maxLength": 4000, "description": "What follows, for the approver." },
                "not_saver": { "type": "boolean", "description": "The workflow's saver may not approve it." } } })
}

/// `if`.
pub(crate) const IF: StepKindSpec = StepKindSpec {
    sentence: "If {with.condition}",
    inputs: if_inputs,
    outputs: &[Output {
        name: "result",
        kind: ValueKind::Boolean,
        description: "The condition's answer.",
    }],
    on: OnRule::None,
    branches: true,
    timeout: Duration::from_secs(60),
    ..StepKindSpec::new("if", OWNER, "If")
};

/// `run_workflow`.
pub(crate) const RUN_WORKFLOW: StepKindSpec = StepKindSpec {
    sentence: "Run the workflow {with.workflow}",
    inputs: run_workflow_inputs,
    outputs: &[
        Output {
            name: "run",
            kind: ValueKind::String,
            description: "The child run (wfr_…).",
        },
        Output {
            name: "status",
            kind: ValueKind::String,
            description: "How the child run ended.",
        },
    ],
    permission: "flows:run",
    cancellable: true,
    timeout: Duration::from_hours(24),
    max_timeout: Duration::from_hours(24 * 7),
    // Handed on as they are, and followed into the child (`reach`); which workflow runs is not
    // data.
    data: &["/inputs"],
    ..StepKindSpec::new("run_workflow", OWNER, "Run a workflow")
};

/// `approve`.
pub(crate) const APPROVE: StepKindSpec = StepKindSpec {
    sentence: "Wait for an approval",
    inputs: approve_inputs,
    outputs: &[
        Output {
            name: "decision",
            kind: ValueKind::String,
            description: "approved or rejected.",
        },
        Output {
            name: "by",
            kind: ValueKind::String,
            description: "Who decided (an account id).",
        },
    ],
    timeout: Duration::from_hours(24),
    max_timeout: Duration::from_hours(24 * 7),
    ..StepKindSpec::new("approve", OWNER, "Approve")
};

/// The runner the engine never calls (it carries these kinds out itself).
struct Engine;

#[async_trait]
impl StepRun for Engine {
    async fn start(
        &self,
        _cx: &dyn StepEnv,
        _input: &StepInput,
    ) -> Result<ever_one_flow_api::Started, StepFault> {
        Err(StepFault::Permanent(
            "carried out by the run program".into(),
        ))
    }

    async fn poll(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<Polled, StepFault> {
        Err(StepFault::Permanent(
            "carried out by the run program".into(),
        ))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }
}

/// `if`'s save-time check: the condition is one.
struct IfCheck;

#[async_trait]
impl StepCheck for IfCheck {
    async fn check(&self, _cx: &dyn CheckEnv, step: &StepDoc<'_>) -> Vec<Problem> {
        match Condition::parse(step.step.with.get("condition").unwrap_or(&Value::Null)) {
            Ok(_) => Vec::new(),
            Err(e) => vec![Problem::new(
                "with.schema",
                step.path("/with/condition"),
                e.to_string(),
            )],
        }
    }
}

/// `run_workflow`'s save-time check: the workflow exists and the nesting stays within three runs.
struct NestCheck;

/// How many `run_workflow` levels run below `workflow`, at `depth` (1: a child run). The walk
/// stops past the limit, so a longer chain counts as one level more than the limit.
async fn nesting(cx: &dyn CheckEnv, workflow: &str, depth: u32) -> Result<u32, String> {
    if depth > MAX_DEPTH {
        return Ok(0);
    }
    let got = cx
        .read("flows.get", json!({ "workflow": workflow }))
        .await
        .map_err(|_| format!("there is no workflow `{workflow}` in this workspace"))?;
    let mut deepest = 0;
    if let Some(steps) = got["document"]["steps"].as_object() {
        for step in steps.values() {
            if step["kind"] == "run_workflow"
                && let Some(child) = step["with"]["workflow"].as_str()
            {
                let below = Box::pin(nesting(cx, child, depth + 1)).await?;
                deepest = deepest.max(1 + below);
            }
        }
    }
    Ok(deepest)
}

#[async_trait]
impl StepCheck for NestCheck {
    async fn check(&self, cx: &dyn CheckEnv, step: &StepDoc<'_>) -> Vec<Problem> {
        let Some(target) = step.step.with.get("workflow").and_then(Value::as_str) else {
            return Vec::new();
        };
        match nesting(cx, target, 1).await {
            Err(why) => vec![Problem::new(
                "with.schema",
                step.path("/with/workflow"),
                why,
            )],
            Ok(below) if 1 + below > MAX_DEPTH => vec![Problem::new(
                "limits.depth",
                step.path("/with/workflow"),
                format!(
                    "run_workflow nests at most {MAX_DEPTH} runs deep; this one nests at least {}",
                    1 + below
                ),
            )],
            Ok(_) => Vec::new(),
        }
    }
}

/// Registers `if`, `run_workflow` and `approve`.
pub(crate) fn register(steps: &FlowSteps) {
    let engine: Arc<dyn StepRun> = Arc::new(Engine);
    for kind in [
        StepKind::new(IF, Runner::Code(engine.clone())).with_check(Arc::new(IfCheck)),
        StepKind::new(RUN_WORKFLOW, Runner::Code(engine.clone())).with_check(Arc::new(NestCheck)),
        StepKind::new(APPROVE, Runner::Code(engine.clone())),
    ] {
        let id = kind.spec.id;
        let registered = steps.register_kind(kind);
        if !registered.taken() {
            tracing::warn!(
                kind = id,
                ?registered,
                "flows: a step kind of its own was refused"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_flow_api::FlowSteps;

    #[test]
    fn the_engine_kinds_register_once() {
        let steps = FlowSteps::new();
        super::register(&steps);
        assert_eq!(steps.ids(), vec!["approve", "if", "run_workflow"]);
        assert!(steps.get("if").unwrap().spec.branches);
        super::register(&steps);
        assert_eq!(steps.ids().len(), 3);
    }
}
