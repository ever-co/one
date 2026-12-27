//! The kinds `flows` owns itself, and what the editors and agents read about every kind.
//!
//! `flows` registers the trigger kinds `manual`, `schedule` (the job
//! `flows.schedule_due` fires it, `crate::schedule`) and `webhook` (and the step kinds `if`,
//! `run_workflow` and `approve`, `crate::engine_kinds`).
//! Every other kind is a registration of the plugin that owns the capability.

use std::time::Duration;

use ever_one_flow_api::catalogue;
use ever_one_flow_api::step::ValueKind;
use ever_one_flow_api::trigger::{TriggerKindSpec, TriggerSource};
use ever_one_flow_api::{FlowTriggers, Output};
use serde_json::{Value, json};

use crate::Deps;

/// The plugin's id, as the owner of its kinds.
const OWNER: &str = "flows";

fn manual_filter() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

fn schedule_filter() -> Value {
    json!({ "type": "object", "properties": {
        "cron": { "type": "string", "minLength": 1, "maxLength": ever_one_schedule_api::MAX_LEN,
                  "description": "Five fields: minute, hour, day of month, month, day of week (`30 2 * * *`, `*/15 * * * *`, `0 9 * * MON-FRI`), or @yearly, @monthly, @weekly, @daily, @hourly. L, W, #, seconds and years are refused." },
        "timezone": { "type": "string", "minLength": 1, "maxLength": 64,
                      "description": "An IANA time zone (`Europe/Berlin`); UTC when absent. A fixed time fires once on each day it names, also when the clock skips or repeats it; an interval follows real time." }
    }, "required": ["cron"], "additionalProperties": false })
}

fn webhook_filter() -> Value {
    json!({ "type": "object", "properties": {
        "fields": { "type": "array", "maxItems": 20,
                    "items": { "type": "string", "minLength": 1, "maxLength": 64 },
                    "description": "The keys of the request's JSON body a run may read, as {{trigger.body.<key>}}." }
    }, "additionalProperties": false })
}

/// `manual`: a person, an agent or the CLI runs the workflow (with its inputs).
pub(crate) const MANUAL: TriggerKindSpec = TriggerKindSpec {
    sentence: "When someone runs it",
    filter: manual_filter,
    source: TriggerSource::Manual,
    ..TriggerKindSpec::new("manual", OWNER, "By hand")
};

/// `schedule`: a cron expression in a time zone (`crate::schedule` fires it).
pub(crate) const SCHEDULE: TriggerKindSpec = TriggerKindSpec {
    sentence: "On the schedule {filter.cron}",
    filter: schedule_filter,
    fields: &[
        Output {
            name: "scheduled_at",
            kind: ValueKind::String,
            description: "The time the run was due, in RFC 3339 UTC.",
        },
        Output {
            name: "missed",
            kind: ValueKind::Number,
            description: "How many earlier times were due and did not run (the service was down, or a pass ran out of its time before reaching this schedule); only the latest runs. At most 1000 are counted.",
        },
    ],
    source: TriggerSource::Schedule,
    ..TriggerKindSpec::new("schedule", OWNER, "On a schedule")
};

/// `webhook`: a signed request to the workflow's own address.
pub(crate) const WEBHOOK: TriggerKindSpec = TriggerKindSpec {
    sentence: "When its address receives a signed request",
    filter: webhook_filter,
    fields: &[
        Output {
            name: "body",
            kind: ValueKind::Object,
            description: "The request body's keys listed in the filter's `fields`.",
        },
        Output {
            name: "delivery",
            kind: ValueKind::String,
            description: "The delivery id the caller sent (`X-Ever-Delivery`), or the SHA-256 of what it signed.",
        },
    ],
    source: TriggerSource::Webhook,
    debounce: Duration::ZERO,
    ..TriggerKindSpec::new("webhook", OWNER, "A webhook")
};

/// Registers the kinds `flows` owns.
pub(crate) fn register(triggers: &FlowTriggers) {
    for spec in [MANUAL, SCHEDULE, WEBHOOK] {
        let registered = triggers.register(spec, None);
        if !registered.taken() {
            tracing::warn!(
                kind = spec.id,
                ?registered,
                "flows: a trigger kind of its own was refused"
            );
        }
    }
}

/// What a workflow whose version uses `kinds` (`step:<id>`, `trigger:<id>`) needs that is not
/// registered, and the plugin expected to register it.
pub(crate) fn needs(deps: &Deps, kinds: &[String]) -> Vec<Value> {
    let mut out = Vec::new();
    for entry in kinds {
        let (what, id, plugin) = if let Some(id) = entry.strip_prefix("step:") {
            if deps.steps.get(id).is_some() {
                continue;
            }
            ("step", id, catalogue::step(id).map(|p| p.owner))
        } else if let Some(id) = entry.strip_prefix("trigger:") {
            if deps.triggers.get(id).is_some() {
                continue;
            }
            ("trigger", id, catalogue::trigger(id).map(|p| p.owner))
        } else {
            continue;
        };
        out.push(json!({ "what": what, "kind": id, "plugin": plugin }));
    }
    out
}

/// `flows.kinds`: every registered step and trigger kind with its schema, outputs and owner.
pub(crate) fn describe(deps: &Deps) -> Value {
    let steps: Vec<Value> = deps.steps.all().iter().map(|k| k.spec.describe()).collect();
    let triggers: Vec<Value> = deps
        .triggers
        .all()
        .iter()
        .map(|k| k.spec.describe())
        .collect();
    json!({ "steps": steps, "triggers": triggers })
}

#[cfg(test)]
mod tests {
    use ever_one_flow_api::FlowTriggers;

    #[test]
    fn flows_registers_its_own_trigger_kinds_once() {
        let triggers = FlowTriggers::new();
        super::register(&triggers);
        assert_eq!(triggers.ids(), vec!["manual", "schedule", "webhook"]);
        // A second registration (another app of the process) leaves the first in place.
        super::register(&triggers);
        assert_eq!(triggers.get("webhook").unwrap().spec.owner, "flows");
        assert!(triggers.event_types().is_empty(), "none listens to events");
    }
}
