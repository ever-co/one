//! What happens between two rounds of a document on its way. The scenes show one event after the other.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "this is a test"
)]

mod world;

use ever_one_app_gateway_core::{Core, Decision, Event, Flow, Need, Step, StoreOp};
use serde_json::json;
use world::documents::{begin, document, opens, passes, refusal, signed};
use world::{NOTES, WIKI, World, code_of, local, settings};

/// Offers a document and stops before the step that writes it.
fn until_it_is_written(w: &mut World) -> (Flow, Need) {
    let offer = signed(w, &document(2), "1", None);
    let start = w.core.start(Event::Policy(offer), w.now, [9; 64]);
    until_a_policy_is_written(w, start)
}

fn until_a_policy_is_written(w: &mut World, (mut flow, mut step): (Flow, Step)) -> (Flow, Need) {
    loop {
        let Step::Need(mut needs) = step else {
            panic!("nothing was written: {step:?}")
        };
        let is_put = |need: &Need| {
            matches!(
                need,
                Need::Store {
                    op: StoreOp::PolicyPut { .. },
                    ..
                }
            )
        };
        if needs.iter().any(is_put) {
            return (flow, needs.remove(0));
        }
        let answers = needs.iter().map(|need| w.answer(need)).collect();
        step = w.core.resume(&mut flow, answers);
    }
}

fn end(w: &mut World, mut flow: Flow, need: &Need) -> Decision {
    let answer = w.answer(need);
    match w.core.resume(&mut flow, vec![answer]) {
        Step::Done(decision) => *decision,
        other @ Step::Need(_) => panic!("{other:?}"),
    }
}

/// The store has written it, and before its answer comes the minute timer reads it there. It is taken, and
/// not refused as a document that was there before.
#[test]
fn a_timer_between_the_write_and_its_answer() {
    let mut w = World::new();
    begin(&mut w);
    let (mut flow, need) = until_it_is_written(&mut w);
    let answer = w.answer(&need);
    assert!(matches!(w.event(Event::Timer), Decision::Rest));
    let Step::Done(decision) = w.core.resume(&mut flow, vec![answer]) else {
        panic!("it asks for more")
    };
    assert!(
        matches!(*decision, Decision::PolicyTaken { version: 2, .. }),
        "{decision:?}"
    );
}

/// Two copies take two documents at once: one of them is first, the other hears it and can be asked again.
#[test]
fn another_copy_was_first() {
    let mut w = World::new();
    begin(&mut w);
    let (flow, need) = until_it_is_written(&mut w);
    let mut other = Core::new(settings());
    w.swap(&mut other);
    let mut third = document(3);
    third["apps"] = json!([]);
    let offer = signed(&mut w, &third, "1", None);
    let decision = w.event(Event::Policy(offer));
    assert!(matches!(decision, Decision::PolicyTaken { version: 3, .. }));
    w.swap(&mut other);
    let decision = end(&mut w, flow, &need);
    assert!(
        matches!(
            decision,
            Decision::End {
                code: "gateway_unavailable"
            }
        ),
        "{decision:?}"
    );
    assert_eq!(w.store.policy.as_ref().unwrap().version, 3);
    assert_eq!(w.store.policy.as_ref().unwrap().local.former.len(), 2);
}

/// A document counts only when the store has it: else a new start would bring the old one back.
#[test]
fn the_store_goes_away_before_the_write() {
    let mut w = World::new();
    begin(&mut w);
    let (flow, need) = until_it_is_written(&mut w);
    w.store.away = true;
    let decision = end(&mut w, flow, &need);
    assert!(matches!(decision, Decision::End { .. }), "{decision:?}");
    w.store.away = false;
    assert_eq!(w.store.policy.as_ref().unwrap().version, 1);
    let offer = signed(&mut w, &document(2), "1", None);
    let decision = w.event(Event::Policy(offer));
    assert!(
        matches!(decision, Decision::PolicyTaken { version: 2, .. }),
        "it is still newer than the one in force: {decision:?}"
    );
}

/// The store keeps a document that this program cannot read, for example after a step back to an older
/// one. It says so, keeps no open door, and takes the next good one, which has to be newer than that.
#[test]
fn the_document_of_the_store_cannot_be_read() {
    let mut w = World::new();
    begin(&mut w);
    let kept = w.store.policy.as_mut().unwrap();
    kept.parts[0].bytes.0[0] = b'[';
    w.start_again();
    let decision = w.event(Event::Timer);
    assert!(
        matches!(
            decision,
            Decision::PolicyUnreadable {
                version: 1,
                in_force: None,
                reason: "hash",
                ..
            }
        ),
        "{decision:?}"
    );
    let ask = world::Ask::get("https://notes.example.com/share/a");
    assert_eq!(w.refusal(ask), (503, "policy_refused".into()));
    for (version, taken) in [(1, false), (2, true)] {
        let offer = signed(&mut w, &document(version), "1", None);
        let decision = w.event(Event::Policy(offer));
        let is_taken = matches!(decision, Decision::PolicyTaken { .. });
        assert_eq!(is_taken, taken, "{version}: {decision:?}");
    }
    let ask = world::Ask::get("https://notes.example.com/share/a");
    w.passes(ask);
}

/// What counts stands in the store without a signature. Somebody who can write there opens nothing with it.
#[test]
fn the_store_says_more_than_was_signed() {
    for confirm in [false, true] {
        let mut w = World::new();
        begin(&mut w);
        let mut more = document(1);
        more["people"][1]["groups"] = json!(["admins", "members"]);
        more["apps"][1]["access"]["default"] = json!("public");
        more["apps"][1]["grants"] = json!([{ "subject": "per_ben", "role": "admin" }]);
        let kept = w.store.policy.as_mut().unwrap();
        kept.in_force = serde_json::from_value(more).unwrap();
        kept.local.confirm = confirm;
        w.start_again();
        assert!(matches!(w.event(Event::Timer), Decision::Rest));
        assert_eq!(
            opens(&mut w, "per_ben", WIKI),
            refusal(403, "no_access"),
            "confirm: {confirm}"
        );
        assert_eq!(opens(&mut w, "per_ada", WIKI), passes());
    }
}

/// Gives a yes to all that waits, and stops before the step that writes it.
fn yes_until_it_is_written(w: &mut World) -> (Flow, Need) {
    let ask = local::yes_to_all(w);
    let start = w.core.start(Event::Request(ask.0), w.now, [9; 64]);
    until_a_policy_is_written(w, start)
}

/// A yes counts for what somebody saw. Another copy takes a document between the reading and the writing, so
/// nothing is opened, the answer says that it changed meanwhile (S2 section 6), and the yes can be given again.
#[test]
fn a_document_between_a_yes_and_its_writing() {
    let mut w = World::new();
    local::something_waits(&mut w);
    let (flow, need) = yes_until_it_is_written(&mut w);
    let mut other = Core::new(settings());
    w.swap(&mut other);
    local::takes_the_next(&mut w, 3);
    w.swap(&mut other);
    let Decision::Answer(reply) = end(&mut w, flow, &need) else {
        panic!("it is a request")
    };
    assert_eq!(code_of(&reply), refusal(409, "changed_meanwhile"));
    assert_eq!(opens(&mut w, "per_ben", WIKI), refusal(403, "no_access"));
    let ask = local::yes_to_all(&mut w);
    assert_eq!(w.reply(ask).status, 200);
    assert_eq!(opens(&mut w, "per_ben", WIKI), passes());
}

/// The store came back from a copy while the program ran on. Nothing is built on it before a new start, and
/// what the program knows goes on counting.
#[test]
fn the_store_came_back_older() {
    let mut w = World::new();
    begin(&mut w);
    let older = w.store.policy.clone();
    let mut next = document(2);
    next["apps"][0]["grants"] = json!([]);
    let offer = signed(&mut w, &next, "1", None);
    assert!(matches!(
        w.event(Event::Policy(offer)),
        Decision::PolicyTaken { .. }
    ));
    for store in [older, None] {
        w.store.policy = store;
        assert!(matches!(w.event(Event::Timer), Decision::Rest));
        let offer = signed(&mut w, &document(3), "1", None);
        let decision = w.event(Event::Policy(offer));
        assert!(
            matches!(
                decision,
                Decision::End {
                    code: "gateway_unavailable"
                }
            ),
            "{decision:?}"
        );
        assert_eq!(opens(&mut w, "per_ben", NOTES), refusal(403, "no_access"));
    }
}
