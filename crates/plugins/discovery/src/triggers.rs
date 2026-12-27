//! The workflow triggers `discovery.item.found`, `discovery.item.gone` and `certificate.expiring`
//! (spec 082 / H61; plan §14, the H59 row).
//!
//! Each listens to the event of its name, which a scan appends for each item it found or no longer
//! finds (up to the scan's cap). A place's first scan records everything as found and tells nobody
//! (`first_scan`), so it fires nothing: a workflow starts on what changed after the platform first
//! looked. Neither does a probe's first look at a place scanned before (`first_look`: it failed or
//! was skipped on the first scan, or came with an agent upgrade). A crowded scan, whose found and
//! changed events tell no person one by one, still fires each: a workflow is not an inbox. An item
//! that was gone and comes back appends `discovery.item.back`, not `found`, so `found` does not
//! fire for it. Registered into the `FlowTriggers` slot when the server has one: this plugin
//! depends on no workflow plugin.
//!
//! Filter: `kind` (an item kind, `container`, `site`) and `place` (the id of the place scanned);
//! any when absent. A run knows the item's id, key, kind, name and state, the place's kind and id,
//! and the scan (`{{trigger.<field>}}`): names and ids, never what the item holds. Each item is
//! its own debounce key.
//!
//! `certificate.expiring` (spec 080, the notes half) listens to `discovery.item.noted` of
//! the code `certificate.expiring`: "a certificate found on {place}", where a scan's certificate
//! item comes within 21 days of its end. A scan notes it when it appears and again each time its
//! stage steps down (21, 14, 7, 3, 1, 0 days: `crate::noted`), so `days` is one of those steps
//! (a value between them would fire at the next step down, later than "ends
//! within" promises, and the filter's schema refuses it). A placeholder passes that check as its
//! stand-in and may still give a value off the steps at run time; it rounds up to the next step,
//! so the trigger fires no later than asked (`days: 10` as `14`, above 21 at the appearance). A
//! trigger with `days` fires once, at the
//! crossing whose stage is at most `days` and whose stage before was above it (`stage <= days <
//! from_stage`, no stage before standing for "above any"): `days: 7` fires when the certificate
//! steps to 7 days or under, `days: 21` when it first comes within 21. One that jumps several steps
//! at once is one crossing. Without `days` it fires at every step, the appearance included. It
//! matches `certificate.expiring` only: a certificate that goes from a few
//! days left to ended while its place is unscanned is noted `certificate.expired`, and fires no
//! `days: 1` or `0`. A crowded scan's `noted` still fires (a workflow is not an inbox). Never on a
//! place's first scan nor a probe's first look, which note nothing. Filter `place` too; a run knows
//! the item, the place, the scan, the days left and this plugin's sentence for the note. An
//! uploaded certificate of the domains plugin does not feed it (a known limit).

use std::sync::Arc;

use ever_one_core::Event;
use ever_one_flow_api::FlowTriggers;
use ever_one_flow_api::step::{Output, ValueKind};
use ever_one_flow_api::trigger::{Fired, TriggerKindSpec, TriggerMatch, TriggerSource};
use serde_json::{Map, Value, json};

use crate::noted;

/// The plugin that registers them.
const OWNER: &str = "discovery";
const FOUND_EVENT: &str = "discovery.item.found";
const GONE_EVENT: &str = "discovery.item.gone";
const NOTED_EVENT: &str = "discovery.item.noted";

const fn field(name: &'static str, description: &'static str) -> Output {
    Output {
        name,
        kind: ValueKind::String,
        description,
    }
}

const FIELDS: &[Output] = &[
    field("item", "The item's id."),
    field("key", "The item's key within its place."),
    field("kind", "The item's kind (`container`, `site`)."),
    field("name", "The item's name."),
    field("state", "The item's state when the scan looked."),
    field("place_kind", "The kind of place scanned."),
    field("place", "The id of the place scanned."),
    field("scan", "The scan's id."),
];

/// `discovery.item.found`: a scan found an item the place did not have.
pub(crate) const FOUND: TriggerKindSpec = TriggerKindSpec {
    sentence: "When a scan of {filter.place} finds a new {filter.kind}",
    filter: filter_schema,
    fields: FIELDS,
    source: TriggerSource::Event {
        types: &[FOUND_EVENT],
    },
    ..TriggerKindSpec::new(FOUND_EVENT, OWNER, "Something new found")
};

/// `discovery.item.gone`: a scan no longer finds an item.
pub(crate) const GONE: TriggerKindSpec = TriggerKindSpec {
    sentence: "When a scan of {filter.place} no longer finds a {filter.kind}",
    filter: filter_schema,
    fields: FIELDS,
    source: TriggerSource::Event {
        types: &[GONE_EVENT],
    },
    ..TriggerKindSpec::new(GONE_EVENT, OWNER, "Something gone")
};

/// What a run started by `certificate.expiring` knows.
const EXPIRING_FIELDS: &[Output] = &[
    field("item", "The certificate's item id."),
    field("key", "The certificate's key within its place."),
    field("name", "The certificate's name."),
    field("place_kind", "The kind of place scanned."),
    field("place", "The id of the place scanned."),
    field("scan", "The scan's id."),
    Output {
        name: "days",
        kind: ValueKind::Number,
        description: "The days left when the scan looked (0 on its last day or after).",
    },
    field(
        "said",
        "What is noted, in words (\"the certificate ends in 12 days\").",
    ),
];

/// `certificate.expiring`: a certificate a scan found comes within `days` of its end.
pub(crate) const EXPIRING: TriggerKindSpec = TriggerKindSpec {
    sentence: "When a certificate found on {filter.place} ends within {filter.days} days",
    filter: expiring_filter_schema,
    fields: EXPIRING_FIELDS,
    source: TriggerSource::Event {
        types: &[NOTED_EVENT],
    },
    ..TriggerKindSpec::new(noted::CERTIFICATE_EXPIRING, OWNER, "A certificate ending")
};

fn expiring_filter_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "days": { "type": "integer", "enum": noted::STAGES, "description": "Fire once, when the certificate comes within this many days of its end: one of 21, 14, 7, 3, 1 and 0, the days a scan notes; at each of them when absent. A value off the steps that a placeholder gives at run time rounds up to the next step (above 21: when the certificate first comes within 21), so it fires no later than asked. A certificate that ends while its place goes unscanned is noted `certificate.expired` instead, which this trigger does not match." },
            "place": { "type": "string", "maxLength": 128, "description": "Only certificates of this place (its id); any when absent." }
        },
        "additionalProperties": false
    })
}

fn filter_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "kind": { "type": "string", "maxLength": 64, "description": "Only items of this kind (`container`, `site`); any when absent." },
            "place": { "type": "string", "maxLength": 128, "description": "Only scans of this place (its id); any when absent." }
        },
        "additionalProperties": false
    })
}

/// Registers the three into `triggers`.
pub(crate) fn register(triggers: &FlowTriggers) {
    let _ = triggers.register(FOUND, Some(Arc::new(ItemEvent)));
    let _ = triggers.register(GONE, Some(Arc::new(ItemEvent)));
    let _ = triggers.register(EXPIRING, Some(Arc::new(Expiring)));
}

/// Matches a `noted` of a certificate's `certificate.expiring` at the crossing its `days` names,
/// never one of a place's first scan or a probe's first look.
struct Expiring;

impl TriggerMatch for Expiring {
    fn matches(&self, filter: &Value, event: &Event) -> Option<Fired> {
        let data = event.data.as_object()?;
        let text = |name: &str| data.get(name).and_then(Value::as_str);
        if text("code") != Some(noted::CERTIFICATE_EXPIRING)
            || data.get("first_scan").and_then(Value::as_bool) != Some(false)
            || data.get("first_look").and_then(Value::as_bool) == Some(true)
        {
            return None;
        }
        if let Some(want) = filter.get("place").and_then(Value::as_str)
            && text("source_id") != Some(want)
        {
            return None;
        }
        if let Some(asked) = filter.get("days").and_then(Value::as_i64) {
            // A value off the steps can still come at run time, from a placeholder the schema
            // check saw as its stand-in: it rounds up to its
            // step, so the trigger fires no later than asked; above 21, at the appearance.
            let days = noted::stage(asked).unwrap_or(i64::MAX);
            // The crossing whose stage is at most `days` and whose stage before was above it; no
            // stage before is above any.
            let stage = data.get("stage").and_then(Value::as_i64)?;
            let above = data
                .get("from_stage")
                .and_then(Value::as_i64)
                .is_none_or(|from| days < from);
            if stage > days || !above {
                return None;
            }
        }
        let item = text("id")?;
        let mut fields = Map::new();
        for (from, to) in [
            ("id", "item"),
            ("key", "key"),
            ("name", "name"),
            ("source_kind", "place_kind"),
            ("source_id", "place"),
            ("scan", "scan"),
            ("said", "said"),
        ] {
            if let Some(value) = text(from) {
                fields.insert(to.into(), json!(value));
            }
        }
        if let Some(days) = data.get("days").and_then(Value::as_i64) {
            fields.insert("days".into(), json!(days));
        }
        Some(Fired {
            fields,
            subject: None,
            bucket: item.to_owned(),
        })
    }
}

/// Matches an item event, never one of a place's first scan or a probe's first look.
struct ItemEvent;

impl TriggerMatch for ItemEvent {
    fn matches(&self, filter: &Value, event: &Event) -> Option<Fired> {
        let data = event.data.as_object()?;
        if data.get("first_scan").and_then(Value::as_bool) != Some(false)
            || data.get("first_look").and_then(Value::as_bool) == Some(true)
        {
            return None;
        }
        let text = |name: &str| data.get(name).and_then(Value::as_str);
        let item = text("id")?;
        for (wanted, have) in [("kind", "kind"), ("place", "source_id")] {
            if let Some(want) = filter.get(wanted).and_then(Value::as_str)
                && text(have) != Some(want)
            {
                return None;
            }
        }
        let mut fields = Map::new();
        for (from, to) in [
            ("id", "item"),
            ("key", "key"),
            ("kind", "kind"),
            ("name", "name"),
            ("state", "state"),
            ("source_kind", "place_kind"),
            ("source_id", "place"),
            ("scan", "scan"),
        ] {
            if let Some(value) = text(from) {
                fields.insert(to.into(), json!(value));
            }
        }
        Some(Fired {
            fields,
            subject: None,
            bucket: item.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(first_scan: bool) -> Event {
        Event::new(
            ulid::Ulid::new(),
            1,
            format!("discovery:{}", ever_one_core::WorkspaceId::new()),
            FOUND_EVENT,
            time::OffsetDateTime::UNIX_EPOCH,
            json!({ "id": "dit_1", "key": "container:web", "kind": "container", "name": "web",
                    "state": "running", "class": "app", "source_kind": "node", "source_id": "nod_1",
                    "scan": "dsc_1", "changed": [], "first_scan": first_scan }),
        )
    }

    #[test]
    fn a_first_scan_fires_nothing_and_a_later_one_fires_with_the_item() {
        assert!(ItemEvent.matches(&json!({}), &found(true)).is_none());
        let fired = ItemEvent.matches(&json!({}), &found(false)).unwrap();
        assert_eq!(fired.bucket, "dit_1");
        assert_eq!(
            Value::Object(fired.fields),
            json!({ "item": "dit_1", "key": "container:web", "kind": "container", "name": "web",
                    "state": "running", "place_kind": "node", "place": "nod_1", "scan": "dsc_1" })
        );
        assert!(
            ItemEvent
                .matches(
                    &json!({ "kind": "container", "place": "nod_1" }),
                    &found(false)
                )
                .is_some()
        );
        assert!(
            ItemEvent
                .matches(&json!({ "kind": "site" }), &found(false))
                .is_none()
        );
        assert!(
            ItemEvent
                .matches(&json!({ "place": "nod_2" }), &found(false))
                .is_none()
        );
    }

    /// A probe's first look fires nothing either. An event written
    /// before `first_look` existed fires as it did (the control).
    #[test]
    fn a_probes_first_look_fires_nothing() {
        let with = |first_look: Value| {
            let mut event = found(false);
            if let Some(map) = event.data.as_object_mut() {
                map.insert("first_look".into(), first_look);
            }
            event
        };
        assert!(ItemEvent.matches(&json!({}), &with(json!(true))).is_none());
        assert!(ItemEvent.matches(&json!({}), &with(json!(false))).is_some());
        assert!(ItemEvent.matches(&json!({}), &found(false)).is_some());
    }

    #[test]
    fn the_three_register() {
        let triggers = FlowTriggers::new();
        register(&triggers);
        assert_eq!(triggers.listening(FOUND_EVENT).len(), 1);
        assert_eq!(triggers.listening(GONE_EVENT).len(), 1);
        assert_eq!(triggers.listening(NOTED_EVENT).len(), 1);
    }

    /// A `noted` of `certificate.expiring` at `days`, stepping from `from_stage` (`None`: it
    /// appeared).
    fn expiring(days: i64, from_stage: Option<i64>) -> Event {
        let stage = noted::stage(days);
        Event::new(
            ulid::Ulid::new(),
            1,
            format!("discovery:{}", ever_one_core::WorkspaceId::new()),
            NOTED_EVENT,
            time::OffsetDateTime::UNIX_EPOCH,
            json!({ "id": "dit_c", "key": "certificate:ab12", "kind": "certificate",
                    "name": "shop.example", "state": "running", "class": null,
                    "source_kind": "node", "source_id": "nod_1", "scan": "dsc_1",
                    "changed": ["certificate.expiring"], "first_scan": false, "first_look": false,
                    "quiet": from_stage.is_some(), "code": "certificate.expiring",
                    "level": "warning", "days": days, "stage": stage, "from_stage": from_stage,
                    "restaged": from_stage.is_some(), "said": noted::said("certificate.expiring", Some(days)) }),
        )
    }

    /// The notes half: a certificate seen at 20, 12 and 6 days writes an appearance (stage
    /// 21) and two steps (21 to 14, 14 to 7). `days: 7` fires once, at the step to 7; `days: 21`
    /// fires at the appearance; `days: 14` at the step to 14; no `days` at each. A jump over
    /// several steps is one crossing.
    #[test]
    fn certificate_expiring_fires_once_at_the_crossing_its_days_names() {
        let walk = [
            expiring(20, None),
            expiring(12, Some(21)),
            expiring(6, Some(14)),
        ];
        let fired = |filter: Value| -> Vec<usize> {
            walk.iter()
                .enumerate()
                .filter(|(_, e)| Expiring.matches(&filter, e).is_some())
                .map(|(n, _)| n)
                .collect()
        };
        assert_eq!(fired(json!({ "days": 7 })), [2]);
        assert_eq!(fired(json!({ "days": 14 })), [1]);
        assert_eq!(fired(json!({ "days": 21 })), [0]);
        assert_eq!(fired(json!({ "days": 0 })), Vec::<usize>::new());
        assert_eq!(fired(json!({})), [0, 1, 2]);
        assert_eq!(fired(json!({ "place": "nod_2" })), Vec::<usize>::new());
        // From 15 days straight to 2: one crossing for 14, 7 and 3.
        let jump = expiring(2, Some(21));
        for days in [3, 7, 14] {
            assert!(
                Expiring.matches(&json!({ "days": days }), &jump).is_some(),
                "{days}"
            );
        }
        assert!(Expiring.matches(&json!({ "days": 1 }), &jump).is_none());
        assert!(Expiring.matches(&json!({ "days": 21 }), &jump).is_none());
        let run = Expiring
            .matches(&json!({ "days": 7, "place": "nod_1" }), &walk[2])
            .unwrap();
        assert_eq!(run.bucket, "dit_c");
        assert_eq!(
            Value::Object(run.fields),
            json!({ "item": "dit_c", "key": "certificate:ab12", "name": "shop.example",
                    "place_kind": "node", "place": "nod_1", "scan": "dsc_1", "days": 6,
                    "said": "the certificate ends in 6 days" })
        );
    }

    /// The notes half: without `days`, a certificate that walks over
    /// three stages (it appears at 20 days, steps to 14, then to 7) fires three times, once at
    /// each; with `days`, once.
    #[test]
    fn certificate_expiring_without_days_fires_at_every_step() {
        let walk = [
            expiring(20, None),
            expiring(12, Some(21)),
            expiring(6, Some(14)),
        ];
        let fired = |filter: &Value| {
            walk.iter()
                .filter(|e| Expiring.matches(filter, e).is_some())
                .count()
        };
        assert_eq!(fired(&json!({})), 3);
        assert_eq!(
            fired(&json!({ "place": "nod_1" })),
            3,
            "a place alone is no `days`"
        );
        assert_eq!(
            fired(&json!({ "days": 14 })),
            1,
            "control: with `days`, once"
        );
    }

    /// `days` is one of the steps a scan notes, so "ends within N days" holds
    /// exactly; a value between them (which would fire at the next step down), above them or below
    /// them is refused when the workflow is saved, as the editor's schema check refuses it.
    #[test]
    fn certificate_expiring_takes_only_the_steps_as_days() {
        let schema = (EXPIRING.filter)();
        let check = |filter: Value| ever_one_plugin_api::schema::validate(&schema, &filter);
        for days in [0, 1, 3, 7, 14, 21] {
            assert!(check(json!({ "days": days })).is_ok(), "{days}");
        }
        assert!(check(json!({})).is_ok());
        assert!(check(json!({ "days": 7, "place": "nod_1" })).is_ok());
        for days in [10, 2, 5, 13, 20, 22, 30, -1] {
            assert!(check(json!({ "days": days })).is_err(), "{days}");
        }
        assert!(check(json!({ "days": "7" })).is_err(), "a number, not text");
    }

    /// A value off the steps that reaches the matcher anyway (a
    /// placeholder, which the save-time check sees as its stand-in) rounds up to the next step,
    /// so it fires no later than asked and is never dropped: 10 fires as 14, 2 as 3, 22 and 30 at
    /// the appearance, as 21 does.
    #[test]
    fn certificate_expiring_rounds_a_days_off_the_steps_up() {
        let walk = [
            expiring(20, None),
            expiring(12, Some(21)),
            expiring(6, Some(14)),
            expiring(2, Some(7)),
        ];
        let fired = |days: i64| -> Vec<usize> {
            walk.iter()
                .enumerate()
                .filter(|(_, e)| Expiring.matches(&json!({ "days": days }), e).is_some())
                .map(|(n, _)| n)
                .collect()
        };
        assert_eq!(fired(14), [1], "control: a step");
        assert_eq!(
            fired(10),
            [1],
            "10 rounds up to 14: before 10 days are left, not at 7"
        );
        assert_eq!(fired(13), [1]);
        assert_eq!(fired(2), [3], "2 rounds up to 3");
        assert_eq!(fired(22), [0], "above 21: at the appearance");
        assert_eq!(fired(30), [0]);
        assert_eq!(
            fired(-1),
            Vec::<usize>::new(),
            "-1 rounds up to 0, never reached here"
        );
    }

    /// Another note's `noted` (`certificate.expired` included), a first scan's or a first look's,
    /// never fires; a crowded scan's (quiet for people) still does.
    #[test]
    fn certificate_expiring_fires_on_nothing_else() {
        let with = |field: &str, value: Value| {
            let mut event = expiring(12, None);
            if let Some(map) = event.data.as_object_mut() {
                map.insert(field.into(), value);
            }
            event
        };
        assert!(Expiring.matches(&json!({}), &expiring(12, None)).is_some());
        assert!(
            Expiring
                .matches(&json!({ "days": 14 }), &with("quiet", json!(true)))
                .is_some(),
            "a crowded scan's `noted` still starts workflows"
        );
        for event in [
            with("code", json!("certificate.expired")),
            with("first_scan", json!(true)),
            with("first_look", json!(true)),
        ] {
            assert!(
                Expiring.matches(&json!({}), &event).is_none(),
                "{}",
                event.data
            );
        }
    }
}
