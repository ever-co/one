//! Comparing a scan with what the platform already holds for its place (plan §3), as pure
//! functions: which items are new, which changed (and which facts), which went missing, and
//! which of those are gone now.
//!
//! The rules (spec 080 decision 17):
//!
//! - a key the place never reported before is `found`;
//! - a key whose fingerprint differs is `changed`, and the event names the top-level facts that
//!   differ (the `attrs` keys, plus `name`, `state`, `managed`, `role` and `links`);
//! - a key missing from **two consecutive scans in which the probe that reported it ran `ok`**
//!   is `gone`. A probe that was skipped, failed or timed out never ages its items, and neither
//!   does an inventory that was cut short (`truncated`). An item a refiner made (a stack, a
//!   database) carries the probe its inputs came from, so it ages with them; an item with no
//!   probe at all ages in a scan in which no probe failed or timed out (a probe that is skipped
//!   on this host every time is normal and does not hold it);
//! - a gone key that is reported again is `back`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ever_one_discovery_api::inventory::{Item, Link, Note, ProbeReport, ProbeStatus, Role};
use ever_one_discovery_api::{Inventory, Level, State};
use serde_json::Value;

/// Scans in a row (with the reporting probe `ok`) that must miss a key before it is gone.
pub(crate) const GONE_AFTER: i16 = 2;

/// The note an item gets when it was already failing the first time the platform looked.
pub(crate) const FOUND_FAILED: &str = "found.failed";

/// What the platform holds for one key of a place, as much as the comparison needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stored {
    /// The item's id (`dsi_…`).
    pub(crate) id: String,
    /// The fingerprint of its facts at the last scan that carried it.
    pub(crate) fingerprint: String,
    /// The probe that reported it.
    pub(crate) probe: String,
    /// Scans in a row (with its probe `ok`) that missed it.
    pub(crate) missed: i16,
    /// It is gone.
    pub(crate) gone: bool,
    /// It carries [`FOUND_FAILED`].
    pub(crate) found_failed: bool,
}

/// The stored facts of an item that changed, to name what changed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Facts {
    pub(crate) name: String,
    pub(crate) state: State,
    pub(crate) managed: bool,
    pub(crate) attrs: BTreeMap<String, Value>,
    pub(crate) links: Vec<Link>,
    pub(crate) role: Option<Role>,
}

/// What became of a key the scan reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Seen {
    /// Never reported before at this place.
    Found,
    /// Reported before with the same facts.
    Unchanged,
    /// Reported before with other facts.
    Changed,
    /// It was gone and is reported again; `changed` when its facts differ too.
    Back {
        /// The facts differ from the ones it went with.
        changed: bool,
    },
}

/// What becomes of a key the scan did not report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Aging {
    /// The scan says nothing about it (its probe did not run `ok`, or the inventory was cut).
    Keep,
    /// One more scan missed it; it is not gone yet.
    Miss(i16),
    /// It is gone now.
    Gone,
}

/// The comparison of one scan with what is stored.
#[derive(Debug, Default)]
pub(crate) struct Comparison {
    /// For each item of the inventory (same order): what became of it, and its stored id when
    /// it had one.
    pub(crate) seen: Vec<(Seen, Option<String>)>,
    /// For each stored key the inventory does not carry and that was not gone: its id and its
    /// fate.
    pub(crate) missing: Vec<(String, Aging)>,
}

/// Compares `inventory` (validated) with `stored` (by key).
pub(crate) fn compare(inventory: &Inventory, stored: &HashMap<String, Stored>) -> Comparison {
    let mut out = Comparison::default();
    let mut carried = BTreeSet::new();
    for item in &inventory.items {
        carried.insert(item.key.as_str());
        let seen = match stored.get(&item.key) {
            None => (Seen::Found, None),
            Some(old) => {
                let changed = old.fingerprint != item.fingerprint;
                let seen = if old.gone {
                    Seen::Back { changed }
                } else if changed {
                    Seen::Changed
                } else {
                    Seen::Unchanged
                };
                (seen, Some(old.id.clone()))
            }
        };
        out.seen.push(seen);
    }
    let mut missing: Vec<(&String, &Stored)> = stored
        .iter()
        .filter(|(key, old)| !old.gone && !carried.contains(key.as_str()))
        .collect();
    missing.sort_by(|a, b| a.0.cmp(b.0));
    for (_, old) in missing {
        let fate = age(
            &old.probe,
            old.missed,
            &inventory.probes,
            inventory.truncated,
        );
        out.missing.push((old.id.clone(), fate));
    }
    out
}

/// Whether the probe `probe` ran `ok` in a scan with these reports. An item without a probe (a
/// source that does not report probes) is aged by a scan in which no probe failed or timed out:
/// a probe skipped on this host (no container engine here) says nothing about it.
pub(crate) fn ran_ok(probe: &str, reports: &[ProbeReport]) -> bool {
    if probe.is_empty() {
        !reports
            .iter()
            .any(|r| matches!(r.status, ProbeStatus::Failed | ProbeStatus::TimedOut))
    } else {
        reports
            .iter()
            .any(|r| r.id == probe && r.status == ProbeStatus::Ok)
    }
}

/// The fate of a stored key the scan did not carry (see the module's rules).
pub(crate) fn age(probe: &str, missed: i16, reports: &[ProbeReport], truncated: bool) -> Aging {
    if truncated || !ran_ok(probe, reports) {
        return Aging::Keep;
    }
    let missed = missed.saturating_add(1);
    if missed >= GONE_AFTER {
        Aging::Gone
    } else {
        Aging::Miss(missed)
    }
}

/// The names of the top-level facts that differ between `old` and `new`, sorted.
pub(crate) fn changed_facts(old: &Facts, new: &Item) -> Vec<String> {
    let mut names = BTreeSet::new();
    for key in old.attrs.keys().chain(new.attrs.keys()) {
        if old.attrs.get(key) != new.attrs.get(key) {
            names.insert(key.clone());
        }
    }
    if old.name != new.name {
        names.insert("name".to_owned());
    }
    if old.state != new.state {
        names.insert("state".to_owned());
    }
    if old.managed != new.managed {
        names.insert("managed".to_owned());
    }
    let role = |r: &Option<Role>| {
        r.as_ref()
            .map(|r| (r.class.clone(), r.product.clone(), r.version.clone()))
    };
    if role(&old.role) != role(&new.role) {
        names.insert("role".to_owned());
    }
    let links = |l: &[Link]| l.iter().cloned().collect::<BTreeSet<Link>>();
    if links(&old.links) != links(&new.links) {
        names.insert("links".to_owned());
    }
    names.into_iter().collect()
}

/// How a finished scan went: `partial` when a probe failed or timed out, or the place found
/// more than an inventory carries; `ok` otherwise (a skipped probe is normal: what it reads is
/// not at this place).
pub(crate) fn status(inventory: &Inventory) -> &'static str {
    let broken = inventory
        .probes
        .iter()
        .any(|r| matches!(r.status, ProbeStatus::Failed | ProbeStatus::TimedOut));
    if broken || inventory.truncated {
        "partial"
    } else {
        "ok"
    }
}

/// The notes to store for `item`: its own, plus [`FOUND_FAILED`] when it fails and was failing
/// when the platform first looked (`first_look`: this is the place's first scan or the first look
/// of the item's probe at the place; or the item carried the note before).
pub(crate) fn notes_for(item: &Item, first_look: bool, had_found_failed: bool) -> Vec<Note> {
    let mut notes = item.notes.clone();
    if item.state == State::Failed
        && (first_look || had_found_failed)
        && !notes.iter().any(|n| n.code == FOUND_FAILED)
        && notes.len() < ever_one_discovery_api::inventory::MAX_NOTES
    {
        notes.push(Note::new(FOUND_FAILED, Level::Warning));
    }
    notes
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use ever_one_discovery_api::inventory::{Item, ProbeReport, ProbeStatus, Role, rel};
    use ever_one_discovery_api::{Inventory, State};
    use serde_json::json;

    use super::{
        Aging, FOUND_FAILED, Facts, Seen, Stored, age, changed_facts, compare, notes_for, ran_ok,
        status,
    };

    fn report(id: &str, status: ProbeStatus) -> ProbeReport {
        ProbeReport {
            id: id.into(),
            version: 1,
            status,
            items: 0,
            took_ms: 1,
            note: None,
        }
    }

    fn facts_of(item: &Item) -> Facts {
        Facts {
            name: item.name.clone(),
            state: item.state,
            managed: item.managed,
            attrs: item.attrs.clone(),
            links: item.links.clone(),
            role: item.role.clone(),
        }
    }

    fn web() -> Item {
        let mut item = Item::new("container", "web", "web")
            .in_state(State::Running)
            .attr("image", "shop:1")
            .attr("ports", json!([80]))
            .link(rel::PART_OF, "stack:shop");
        item.probe = "engine".into();
        item
    }

    #[test]
    fn the_changed_facts_are_the_attrs_that_differ_and_the_item_level_facts() {
        let old = web();
        let same = changed_facts(&facts_of(&old), &web());
        assert!(same.is_empty(), "control: equal facts name nothing");

        let new = web()
            .attr("image", "shop:2")
            .attr("health", "healthy")
            .in_state(State::Stopped);
        assert_eq!(
            changed_facts(&facts_of(&old), &new),
            vec!["health", "image", "state"]
        );

        let mut dropped = web();
        dropped.attrs.remove("ports");
        dropped.links.clear();
        dropped.role = Some(Role {
            class: "app".into(),
            product: None,
            version: None,
            confidence: 80,
        });
        assert_eq!(
            changed_facts(&facts_of(&old), &dropped),
            vec!["links", "ports", "role"]
        );

        // Only a role's confidence moved: not a change (the fingerprint ignores it too).
        let mut sure = dropped.clone();
        sure.role.as_mut().unwrap().confidence = 99;
        assert_eq!(changed_facts(&facts_of(&dropped), &sure), [] as [String; 0]);
        // Link order is not a change.
        let two = web().link(rel::JOINS, "network:a");
        let mut swapped = two.clone();
        swapped.links.reverse();
        assert_eq!(changed_facts(&facts_of(&two), &swapped), [] as [String; 0]);
    }

    #[test]
    fn a_missing_key_ages_only_when_its_probe_ran_ok() {
        let ok = [
            report("engine", ProbeStatus::Ok),
            report("units", ProbeStatus::Ok),
        ];
        assert_eq!(age("engine", 0, &ok, false), Aging::Miss(1));
        assert_eq!(age("engine", 1, &ok, false), Aging::Gone);
        for status in [
            ProbeStatus::Skipped,
            ProbeStatus::Failed,
            ProbeStatus::TimedOut,
        ] {
            let reports = [report("engine", status), report("units", ProbeStatus::Ok)];
            assert_eq!(age("engine", 1, &reports, false), Aging::Keep, "{status:?}");
        }
        // A probe this scan did not run at all says nothing.
        assert_eq!(
            age("engine", 1, &[report("units", ProbeStatus::Ok)], false),
            Aging::Keep
        );
        // A cut inventory says nothing about what it left out.
        assert_eq!(age("engine", 1, &ok, true), Aging::Keep);
        // Without a probe: aged when no probe failed or timed out (and by a source with no
        // probes); a probe this host always skips does not hold it.
        assert!(ran_ok("", &ok));
        assert!(ran_ok("", &[]));
        assert!(ran_ok(
            "",
            &[
                report("engine", ProbeStatus::Skipped),
                report("units", ProbeStatus::Ok)
            ]
        ));
        for broken in [ProbeStatus::Failed, ProbeStatus::TimedOut] {
            assert!(!ran_ok(
                "",
                &[report("engine", ProbeStatus::Ok), report("x", broken)]
            ));
        }
    }

    #[test]
    fn an_item_a_refiner_made_goes_gone_with_the_probe_its_inputs_came_from() {
        // `compose down`: the containers are gone and so is their stack, which the `stacks`
        // refiner made from them; the engine probe ran ok.
        let mut stack = Item::new("stack", "shop", "shop");
        "engine".clone_into(&mut stack.probe);
        "stacks".clone_into(&mut stack.refined_by);
        let stack = Inventory::assemble(1, 1, vec![], vec![stack])
            .items
            .remove(0);
        let mut stored = HashMap::new();
        stored.insert(
            stack.key.clone(),
            Stored {
                id: "dsi_stack".into(),
                fingerprint: stack.fingerprint.clone(),
                probe: stack.probe.clone(),
                missed: 0,
                gone: false,
                found_failed: false,
            },
        );
        let down = |stored: &HashMap<String, Stored>| {
            let after = Inventory::assemble(
                2,
                1,
                vec![
                    report("engine", ProbeStatus::Ok),
                    report("units", ProbeStatus::Ok),
                ],
                vec![],
            );
            compare(&after, stored).missing
        };
        assert_eq!(
            down(&stored),
            vec![("dsi_stack".to_owned(), Aging::Miss(1))]
        );
        stored.get_mut("stack:shop").unwrap().missed = 1;
        assert_eq!(down(&stored), vec![("dsi_stack".to_owned(), Aging::Gone)]);
        // Control: stamped with the refiner's own id, which has no report, it would never go.
        stored.get_mut("stack:shop").unwrap().probe = "stacks".into();
        assert_eq!(down(&stored), vec![("dsi_stack".to_owned(), Aging::Keep)]);
    }

    #[test]
    fn compare_sorts_each_key_into_found_changed_back_and_missing() {
        let stack = Item::new("stack", "shop", "shop");
        let inventory = Inventory::assemble(
            1,
            1,
            vec![report("engine", ProbeStatus::Ok)],
            vec![web().attr("image", "shop:2"), stack.clone(), {
                let mut db = Item::new("container", "db", "db");
                db.probe = "engine".into();
                db
            }],
        )
        .validate()
        .unwrap();
        let fingerprint = |key: &str| inventory.item(key).unwrap().fingerprint.clone();
        let stored_of = |id: &str, fingerprint: String, gone: bool| Stored {
            id: id.into(),
            fingerprint,
            probe: "engine".into(),
            missed: 0,
            gone,
            found_failed: false,
        };
        let mut stored = HashMap::new();
        stored.insert(
            "container:web".to_owned(),
            stored_of("dsi_web", "old".into(), false),
        );
        stored.insert(
            "stack:shop".to_owned(),
            stored_of("dsi_shop", fingerprint("stack:shop"), false),
        );
        stored.insert(
            "container:db".to_owned(),
            stored_of("dsi_db", fingerprint("container:db"), true),
        );
        stored.insert(
            "container:cache".to_owned(),
            stored_of("dsi_cache", "x".into(), false),
        );
        stored.insert(
            "container:old".to_owned(),
            stored_of("dsi_old", "x".into(), true),
        );

        let c = compare(&inventory, &stored);
        let by_key: Vec<(&str, Seen)> = inventory
            .items
            .iter()
            .zip(&c.seen)
            .map(|(item, (seen, _))| (item.key.as_str(), *seen))
            .collect();
        assert_eq!(
            by_key,
            vec![
                ("container:db", Seen::Back { changed: false }),
                ("container:web", Seen::Changed),
                ("stack:shop", Seen::Unchanged),
            ]
        );
        // The gone `old` stays gone silently; `cache` misses once.
        assert_eq!(c.missing, vec![("dsi_cache".to_owned(), Aging::Miss(1))]);

        let empty = HashMap::new();
        let first = compare(&inventory, &empty);
        assert!(
            first
                .seen
                .iter()
                .all(|(s, id)| *s == Seen::Found && id.is_none())
        );
        assert_eq!(first.missing, [] as [(String, crate::compare::Aging); 0]);
    }

    #[test]
    fn a_scan_is_partial_when_a_probe_broke_or_the_inventory_was_cut() {
        let with = |reports: Vec<ProbeReport>| Inventory::assemble(1, 1, reports, vec![]);
        assert_eq!(status(&with(vec![report("a", ProbeStatus::Ok)])), "ok");
        assert_eq!(
            status(&with(vec![report("a", ProbeStatus::Skipped)])),
            "ok",
            "a skipped probe is normal"
        );
        assert_eq!(
            status(&with(vec![report("a", ProbeStatus::TimedOut)])),
            "partial"
        );
        let mut cut = with(vec![]);
        cut.truncated = true;
        assert_eq!(status(&cut), "partial");
    }

    #[test]
    fn found_failed_marks_what_was_failing_at_the_first_look_and_stays_while_it_fails() {
        let failing = Item::new("unit", "a.service", "a").in_state(State::Failed);
        let has =
            |notes: &[ever_one_discovery_api::Note]| notes.iter().any(|n| n.code == FOUND_FAILED);
        assert!(has(&notes_for(&failing, true, false)));
        assert!(
            !has(&notes_for(&failing, false, false)),
            "control: a later failure is a change, not a first look"
        );
        assert!(
            has(&notes_for(&failing, false, true)),
            "carried while it fails"
        );
        let healthy = Item::new("unit", "a.service", "a").in_state(State::Running);
        assert!(
            !has(&notes_for(&healthy, true, true)),
            "a running item drops it"
        );
    }
}
