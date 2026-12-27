//! Scenes about what the gateway decides itself: changes that an administrator makes here, and the yes to
//! what a document opens (S2 section 5, rules 5 and 6).

use ever_one_app_gateway_core::{Core, Decision, Event, Reach, SessionKind, Settings};
use serde_json::{Value, json};

use super::documents::{begin, document, https, offer, opens, passes, refusal, signed, take};
use super::{Ask, DAY, HOME, MINUTE, NOTES, START, WIKI, World, settings};

const ACCEPT: &str = "policy/accept";
const CONFIRM: &str = "policy/confirm";
const REMOVE: &str = "people/remove";
const CLOSE: &str = "apps/close";

/// Ada has just signed in at the home.
fn ada(w: &mut World) {
    let value = format!("ada-{}", w.now);
    w.put_session(SessionKind::Home, HOME, "per_ada", &value);
    let cookie = (HOME.into(), "__Host-ever_home".into());
    w.jar.insert(cookie, value);
}

/// What a page of the home sends for whoever is signed in there.
fn change(w: &mut World, path: &str, body: &Value) -> Ask {
    sent(w, path, body.to_string().into_bytes())
}

fn sent(w: &mut World, path: &str, body: Vec<u8>) -> Ask {
    let token = w.form_token(HOME);
    w.body = body;
    let ask = Ask::post(&https(HOME, &format!("/.ever/admin/v1/{path}")));
    let ask = ask
        .from("https://apps.example.com")
        .with("Content-Type", "application/json");
    w.in_browser(ask.with("X-Ever-Form-Token", &token))
}

/// The same, and the answer: its status and its JSON.
fn send(w: &mut World, path: &str, body: &Value) -> (u16, Value) {
    let ask = change(w, path, body);
    let reply = w.reply(ask);
    (reply.status, serde_json::from_str(&reply.body).unwrap())
}

fn does(w: &mut World, path: &str, body: &Value) {
    ada(w);
    let (status, said) = send(w, path, body);
    assert_eq!(status, 200, "{path}: {said}");
}

/// It is refused, and nothing in the store is other than before.
fn may_not(w: &mut World, path: &str, body: &Value, status: u16) {
    ada(w);
    let before = (w.store.policy.clone(), w.store.audit.clone());
    let (got, said) = send(w, path, body);
    assert_eq!(got, status, "{path}: {said}");
    assert_eq!((w.store.policy.clone(), w.store.audit.clone()), before);
}

/// What the administrators are shown.
fn shown(w: &mut World) -> Value {
    ada(w);
    let ask = w.in_browser(Ask::get(&https(HOME, "/.ever/admin/v1/policy")));
    let reply = w.reply(ask);
    assert_eq!(reply.status, 200, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

/// The kinds of a list that is shown.
fn kinds(list: &Value) -> Vec<&str> {
    let list = list.as_array().unwrap().iter();
    list.map(|one| one["what"]["kind"].as_str().unwrap())
        .collect()
}

/// The entry of this kind that waits.
fn waits(w: &mut World, kind: &str) -> Value {
    let shown = shown(w);
    let mut list = shown["waiting"].as_array().unwrap().iter();
    let found = list.find(|one| one["what"]["kind"] == kind);
    found.unwrap_or_else(|| panic!("{kind}: {shown}"))["what"].clone()
}

fn minute(w: &mut World) {
    w.now += MINUTE;
    assert!(matches!(w.event(Event::Timer), Decision::Rest));
}

/// The wiki for everybody who signed in, Ben as an administrator, and Ben no longer in the notes.
fn wider(version: u64) -> Value {
    let mut next = document(version);
    next["apps"][0]["grants"] = json!([]);
    next["apps"][0]["access"]["adminsMayOpen"] = json!(false);
    next["apps"][1]["access"]["default"] = json!("signed-in");
    next["people"][1]["groups"] = json!(["admins", "members"]);
    next
}

/// For a test between two rounds: [`wider`] waits.
pub fn something_waits(w: &mut World) {
    begin(w);
    does(w, CONFIRM, &json!({ "on": true }));
    take(w, &wider(2));
}

/// A document after that says the same again.
pub fn takes_the_next(w: &mut World, version: u64) {
    take(w, &wider(version));
}

/// For the fuzz test: Ada sends these bytes, whatever they are.
pub fn sends(w: &mut World, path: &str, body: Vec<u8>) -> u16 {
    ada(w);
    let ask = sent(w, path, body);
    w.reply(ask).status
}

/// Ada says yes to everything that waits.
pub fn yes_to_all(w: &mut World) -> Ask {
    let shown = shown(w);
    let waiting = shown["waiting"].as_array().unwrap().iter();
    let all: Vec<_> = waiting.map(|one| one["what"].clone()).collect();
    change(w, ACCEPT, &json!({ "accept": all }))
}

/// A-H67-30: without the setting a document counts as a whole, and what it opens is shown for 30 days.
pub fn openings_are_shown(w: &mut World) {
    begin(w);
    let before = shown(w);
    assert_eq!(before["opened"], json!([]), "the first one opens nothing");
    assert_eq!(before["version"], 1);
    assert_eq!(before["confirm"], false);
    take(w, &wider(2));
    assert_eq!(opens(w, "per_ben", WIKI), passes());
    let after = shown(w);
    assert_eq!(kinds(&after["opened"]), ["new_admin", "wider_default"]);
    assert_eq!(after["opened"][1]["what"]["app"], "app_wiki");
    assert_eq!(after["opened"][1]["what"]["value"], "signed-in");
    assert_eq!(after["opened"][1].get("who"), None, "nobody was asked");
    assert_eq!(after["waiting"], json!([]));

    w.now += 29 * DAY;
    take(w, &wider(3));
    let later = shown(w);
    assert_eq!(
        later["opened"], after["opened"],
        "the same, since the same day"
    );
    w.now += DAY;
    take(w, &wider(4));
    assert_eq!(shown(w)["opened"], json!([]));

    // Closed and opened again on two days: shown once, since the last time.
    for version in [5, 7] {
        w.now += DAY;
        take(w, &document(version));
        take(w, &wider(version + 1));
    }
    let twice = shown(w);
    let opened = twice["opened"].as_array().unwrap().iter();
    let mut opened = opened.filter(|one| one["what"]["kind"] == "wider_default");
    assert_eq!(opened.next().unwrap()["since"], w.now);
    assert_eq!(opened.next(), None);
}

/// With the setting, what closes counts at once and what opens waits for a yes to exactly this.
pub fn confirm(w: &mut World) {
    begin(w);
    does(w, CONFIRM, &json!({ "on": true }));
    assert_eq!(opens(w, "per_ben", NOTES), passes());
    let decision = offer(w, &wider(2));
    let Decision::PolicyTaken { waiting: 2, .. } = decision else {
        panic!("{decision:?}")
    };
    let nothing = refusal(403, "no_access");
    assert_eq!(opens(w, "per_ben", NOTES), nothing, "this closes");
    assert_eq!(opens(w, "per_ben", WIKI), nothing, "this opens");

    let default = waits(w, "wider_default");
    let mut other = default.clone();
    other["value"] = json!("public");
    let twice = json!([default, default]);
    for wrong in [json!([]), json!([other]), json!([default, other]), twice] {
        may_not(w, ACCEPT, &json!({ "accept": wrong }), 400);
    }
    w.store.audit.clear();
    does(w, ACCEPT, &json!({ "accept": [default] }));
    assert_eq!(w.store.audit, ["per_ada policy.accept app_wiki"]);
    assert_eq!(opens(w, "per_ben", WIKI), passes());
    let after = shown(w);
    assert_eq!(kinds(&after["waiting"]), ["new_admin"]);
    assert_eq!(kinds(&after["opened"]), ["wider_default"]);
    assert_eq!(after["opened"][0]["who"], "per_ada");
    may_not(w, ACCEPT, &json!({ "accept": [default] }), 400);

    // After a new start, and in another copy of the program, the same waits.
    w.start_again();
    minute(w);
    assert_eq!(opens(w, "per_ben", WIKI), passes());
    assert_eq!(opens(w, "per_ben", NOTES), nothing);
    assert_eq!(kinds(&shown(w)["waiting"]), ["new_admin"]);
}

/// A yes can be given for seven days. Every later document that says the same is the same thing.
pub fn waits_seven_days(w: &mut World) {
    begin(w);
    does(w, CONFIRM, &json!({ "on": true }));
    take(w, &wider(2));
    let since = shown(w)["waiting"][0]["since"].clone();
    assert_eq!(since, w.now);
    let admin = waits(w, "new_admin");
    w.now += 7 * DAY - 1;
    take(w, &wider(3));
    let still = shown(w);
    assert_eq!(still["waiting"][0]["since"], since);
    assert_eq!(still["waiting"][0]["until"], w.now + 1);
    does(w, ACCEPT, &json!({ "accept": [admin] }));
    let default = waits(w, "wider_default");
    w.now += 1;
    let late = json!({ "accept": [default] });
    may_not(w, ACCEPT, &late, 400);
    take(w, &wider(4));
    may_not(w, ACCEPT, &late, 400);
    assert_eq!(opens(w, "per_ben", WIKI), passes(), "as an administrator");

    // The control plane takes it back and asks again.
    let mut without = wider(5);
    without["apps"][1]["access"]["default"] = json!("invited");
    take(w, &without);
    assert_eq!(shown(w)["waiting"], json!([]));
    take(w, &wider(6));
    does(w, ACCEPT, &late);
    assert_eq!(shown(w)["waiting"], json!([]));
}

/// Whoever switches the setting off opens what waits, so it is done only by name.
pub fn confirm_off(w: &mut World) {
    begin(w);
    does(w, CONFIRM, &json!({ "on": true }));
    take(w, &wider(2));
    let all = [waits(w, "new_admin"), waits(w, "wider_default")];
    may_not(w, CONFIRM, &json!({ "on": false }), 400);
    may_not(w, CONFIRM, &json!({ "on": false, "accept": [all[0]] }), 400);
    // Nor with one that does not wait.
    let mut other = all[1].clone();
    other["value"] = json!("public");
    let more = json!([all[0], all[1], other]);
    may_not(w, CONFIRM, &json!({ "on": false, "accept": more }), 400);
    // Nor with one of them twice: each has one line in the audit.
    let twice = json!([all[0], all[1], all[1]]);
    may_not(w, CONFIRM, &json!({ "on": false, "accept": twice }), 400);
    // Switching it on opens nothing, so a request that names something is not understood.
    may_not(w, CONFIRM, &json!({ "on": true, "accept": all }), 400);
    assert_eq!(shown(w)["waiting"].as_array().unwrap().len(), 2);
    w.store.audit.clear();
    does(w, CONFIRM, &json!({ "on": false, "accept": all }));
    let lines = [
        "per_ada policy.confirm.off",
        "per_ada policy.accept per_ben",
        "per_ada policy.accept app_wiki",
    ];
    assert_eq!(w.store.audit, lines, "what was opened has its own");
    let after = shown(w);
    assert_eq!(after["confirm"], false);
    assert_eq!(after["waiting"], json!([]));
    assert_eq!(after["opened"][0]["who"], "per_ada");
    assert_eq!(opens(w, "per_ben", WIKI), passes());
}

/// A change that lost against one made at the same moment, at another copy of the program, writes nothing
/// and says so (S2 section 6): it was decided on what was shown before.
pub fn changed_meanwhile(w: &mut World) {
    begin(w);
    let mut other = w.store.policy.clone().unwrap();
    other.revision += 1;
    w.store.meanwhile = Some(other.clone());
    ada(w);
    let audit = w.store.audit.clone();
    let (status, said) = send(w, REMOVE, &json!({ "person": "per_ben" }));
    assert_eq!(status, 409, "{said}");
    assert_eq!(said["error"]["code"], "changed_meanwhile");
    assert_eq!(said["error"]["help"], "Look again, and decide once more.");
    assert_eq!(w.store.policy, Some(other), "only the other one is written");
    assert_eq!(w.store.audit, audit, "and no line of this one");
    // Looked at again, the same change goes through.
    w.store.audit.clear();
    does(w, REMOVE, &json!({ "person": "per_ben" }));
    let change = last_change(w);
    assert_eq!(
        w.store.audit,
        [format!("per_ada person.remove per_ben {change}")]
    );
}

/// `localSeen` for the last change that was made here.
fn seen(w: &World, version: u64) -> Value {
    let kept = w.store.policy.as_ref().unwrap();
    let last = &kept.local.changes.last().unwrap().change;
    let mut next = document(version);
    next["localSeen"] = json!({ "number": last.number, "id": last.id });
    next
}

fn last_change(w: &World) -> String {
    let kept = w.store.policy.as_ref().unwrap();
    kept.local.changes.last().unwrap().change.id.clone()
}

/// S2 section 9, `local-remove-then-old-document`: who was removed here is out at once, and stays out until
/// somebody here says yes.
pub fn person_removed(w: &mut World) {
    begin(w);
    assert_eq!(opens(w, "per_ben", NOTES), passes());
    does(w, REMOVE, &json!({ "person": "per_ben" }));
    let first = last_change(w);
    let line = format!("per_ada person.remove per_ben {first}");
    assert_eq!(*w.store.audit.last().unwrap(), line);
    assert!(w.store.sessions.values().all(|s| s.person.id != "per_ben"));
    let out = refusal(401, "sign_in_required");
    assert_eq!(opens(w, "per_ben", NOTES), out);
    let list = shown(w)["changes"].clone();
    assert_eq!(list[0]["who"], "per_ada");
    assert_eq!(list[0]["change"]["number"], 1);
    assert_eq!(list[0]["change"]["takes"], json!({ "person": "per_ben" }));

    // The control plane has not heard of it.
    take(w, &document(2));
    assert_eq!(opens(w, "per_ben", NOTES), out);
    assert_eq!(shown(w)["waiting"], json!([]));
    // It has, and the person is gone there too.
    let mut heard = seen(w, 3);
    heard["people"].as_array_mut().unwrap().pop();
    take(w, &heard);
    assert_eq!(opens(w, "per_ben", NOTES), out);
    // It wants to give Ben back. That waits here, also without the setting.
    let again = seen(w, 4);
    take(w, &again);
    assert_eq!(opens(w, "per_ben", NOTES), out);
    let back = waits(w, "person_back");
    assert_eq!(back["person"], "per_ben");
    // A no: he is removed once more.
    does(w, REMOVE, &json!({ "person": "per_ben" }));
    assert_eq!(shown(w)["waiting"], json!([]));
    may_not(w, ACCEPT, &json!({ "accept": [back] }), 400);
    // And a yes.
    let again = seen(w, 5);
    take(w, &again);
    let back = waits(w, "person_back");
    let second = last_change(w);
    assert_ne!(second, first);
    does(w, ACCEPT, &json!({ "accept": [back] }));
    let line = format!("per_ada policy.accept per_ben {second}");
    assert_eq!(*w.store.audit.last().unwrap(), line);
    assert_eq!(opens(w, "per_ben", NOTES), passes());
    let after = shown(w);
    assert_eq!(kinds(&after["opened"]), ["person_back"]);
    assert_eq!(after["changes"].as_array().unwrap().len(), 2);
    let mut later = again;
    later["version"] = json!(6);
    take(w, &later);
    assert_eq!(opens(w, "per_ben", NOTES), passes());
}

/// Whom one may remove: also somebody whom the document does not name, and never oneself.
pub fn whom_to_remove(w: &mut World) {
    begin(w);
    let mut open = document(2);
    open["apps"][1]["access"]["default"] = json!("signed-in");
    take(w, &open);
    assert_eq!(opens(w, "per_cem", WIKI), passes(), "nobody has named Cem");
    does(w, REMOVE, &json!({ "person": "per_cem" }));
    assert_eq!(opens(w, "per_cem", WIKI), refusal(401, "sign_in_required"));
    for wrong in ["per_ada", "", "per ben", &"x".repeat(129)] {
        may_not(w, REMOVE, &json!({ "person": wrong }), 400);
    }
    ada(w);
    let (_, said) = send(w, REMOVE, &json!({ "person": "per_ada" }));
    assert_eq!(said["error"]["help"], "Ask another administrator to do it.");
    may_not(w, REMOVE, &json!({ "person": "per_ben", "why": "" }), 400);
}

/// The same for an app.
pub fn app_closed(w: &mut World) {
    begin(w);
    let notes = json!({ "app": "app_notes", "environment": "production" });
    may_not(
        w,
        CLOSE,
        &json!({ "app": "app_notes", "environment": "preview" }),
        404,
    );
    does(w, CLOSE, &notes);
    let line = format!("per_ada app.close app_notes {}", last_change(w));
    assert_eq!(*w.store.audit.last().unwrap(), line);
    let share = https(NOTES, "/share/a");
    let closed = refusal(403, "app_closed");
    assert_eq!(w.refusal(Ask::get(&share)), closed);
    take(w, &document(2));
    assert_eq!(w.refusal(Ask::get(&share)), closed);
    let again = seen(w, 3);
    take(w, &again);
    assert_eq!(w.refusal(Ask::get(&share)), closed);
    let back = waits(w, "app_back");
    does(w, ACCEPT, &json!({ "accept": [back] }));
    w.passes(Ask::get(&share));

    let mut gone = document(4);
    gone["apps"][0]["state"] = json!("removed");
    take(w, &gone);
    may_not(w, CLOSE, &notes, 404);
}

/// A-H67-64: the store began anew, so its numbers start again. A document that names an older change has
/// taken in none of the new ones.
pub fn store_began_anew(w: &mut World) {
    let anew = |version| {
        let mut next = document(version);
        next["localSeen"] = json!({ "number": 17, "id": "lch_made_up" });
        next
    };
    w.start_again();
    let decision = offer(w, &anew(1));
    let unknown = |decision: &Decision| {
        matches!(
            decision,
            Decision::PolicyTaken {
                changes_unknown: true,
                ..
            }
        )
    };
    assert!(unknown(&decision), "{decision:?}");
    assert_eq!(opens(w, "per_ben", NOTES), passes());
    does(w, REMOVE, &json!({ "person": "per_ben" }));
    let decision = offer(w, &anew(2));
    assert!(unknown(&decision), "{decision:?}");
    let out = refusal(401, "sign_in_required");
    assert_eq!(opens(w, "per_ben", NOTES), out);
    let now = shown(w);
    assert_eq!(now["changesUnknown"], true);
    assert_eq!(now["changes"][0]["change"]["number"], 1);
    assert_eq!(now["waiting"], json!([]), "it knows nothing to give back");

    let heard = seen(w, 3);
    take(w, &heard);
    assert_eq!(shown(w)["changesUnknown"], false);
    assert_eq!(opens(w, "per_ben", NOTES), out);
}

/// What was refused since the last document that was taken. The audit list has no line of it.
pub fn refusals(w: &mut World) {
    begin(w);
    assert_eq!(shown(w)["refused"], Value::Null);
    for count in 1..=2 {
        w.now += MINUTE;
        let mut wrong = document(2);
        wrong["apps"][0]["madeUp"] = json!(true);
        let decision = offer(w, &wrong);
        assert!(matches!(decision, Decision::PolicyRefused { .. }));
        let last = json!({
            "after": 1, "reason": "field_unknown", "path": "/apps/0/madeUp", "at": w.now,
        });
        let refused = shown(w)["refused"].clone();
        assert_eq!(refused, json!({ "last": last, "count": count }));
    }
    let offer = signed(w, &document(2), "2", None);
    w.event(Event::Policy(offer));
    let refused = shown(w)["refused"].clone();
    assert_eq!(refused["last"]["reason"], "signature");
    assert_eq!(refused["count"], 3);
    assert_eq!(w.store.audit, Vec::<String>::new());

    // A change made here is no new document.
    does(w, REMOVE, &json!({ "person": "per_ben" }));
    assert_eq!(shown(w)["refused"]["count"], 3);
    take(w, &document(2));
    assert_eq!(shown(w)["refused"], Value::Null);
}

/// The page is for administrators who proved it just now.
pub fn who_may(w: &mut World) {
    begin(w);
    let policy = https(HOME, "/.ever/admin/v1/policy");
    let ask = Ask::get(&policy);
    assert_eq!(w.refusal(ask.clone()), refusal(401, "sign_in_required"));
    w.signed_in_at_home("per_ben");
    let by_ben = w.in_browser(ask.clone());
    assert_eq!(w.refusal(by_ben), refusal(403, "no_access"));
    let (status, _) = send(w, REMOVE, &json!({ "person": "per_ada" }));
    assert_eq!(status, 403);
    ada(w);
    let by_ada = w.in_browser(ask);
    assert_eq!(w.reply(by_ada.clone()).status, 200);
    w.now += 10 * MINUTE;
    assert_eq!(w.refusal(by_ada), refusal(401, "sign_in_required"));
    let at_an_app = https(NOTES, "/.ever/admin/v1/policy");
    assert_eq!(w.refusal(Ask::get(&at_an_app)), refusal(404, "not_found"));

    // Ben is one only when somebody has said yes.
    does(w, CONFIRM, &json!({ "on": true }));
    take(w, &wider(2));
    w.signed_in_at_home("per_ben");
    let (status, _) = send(w, REMOVE, &json!({ "person": "per_cem" }));
    assert_eq!(status, 403);
}

/// The way to an app belongs to nobody else for 30 days, like its host (decision 36).
pub fn shared_route(w: &mut World) {
    const THIRD: &str = "third.example.com";
    begin(w);
    does(w, CONFIRM, &json!({ "on": true }));
    // The wiki moves to another place and comes back, which it may at any time. Then it leaves for good.
    let mut moved = document(2);
    moved["apps"][1]["route"] = json!({ "inner": "papers.inner.test" });
    take(w, &moved);
    take(w, &document(3));
    assert_eq!(opens(w, "per_ada", WIKI), passes());
    moved["version"] = json!(4);
    take(w, &moved);

    // A day later a third app wants the old place.
    let mut next = moved;
    let mut third = document(2)["apps"][1].clone();
    third["id"] = json!("app_third");
    third["host"] = json!(THIRD);
    next["apps"].as_array_mut().unwrap().push(third);
    next["version"] = json!(5);
    w.now += DAY;
    take(w, &next);
    let closed = refusal(403, "app_closed");
    assert_eq!(opens(w, "per_ada", THIRD), closed);
    assert_eq!(opens(w, "per_ada", WIKI), passes());
    let shared = waits(w, "route_shared");
    assert_eq!(shared["app"], "app_third");
    assert_eq!(shared["value"], "app_wiki production");
    w.start_again();
    minute(w);
    assert_eq!(opens(w, "per_ada", THIRD), closed);

    w.now += 29 * DAY - MINUTE - 1;
    w.store.sessions.clear();
    next["version"] = json!(6);
    take(w, &next);
    assert_eq!(opens(w, "per_ada", THIRD), closed);
    w.now += 1;
    next["version"] = json!(7);
    take(w, &next);
    assert_eq!(opens(w, "per_ada", THIRD), passes());
    assert!(!kinds(&shown(w)["waiting"]).contains(&"route_shared"));
}

/// An app that was removed and comes back is compared with what it was. Else two documents could open what
/// one cannot.
pub fn app_comes_back(w: &mut World) {
    begin(w);
    does(w, CONFIRM, &json!({ "on": true }));
    let mut without = document(2);
    without["apps"].as_array_mut().unwrap().remove(1);
    take(w, &without);
    w.now += 10 * DAY;
    let mut back = document(3);
    back["apps"][1]["access"]["default"] = json!("members");
    take(w, &back);
    assert_eq!(opens(w, "per_ben", WIKI), refusal(403, "no_access"));
    assert_eq!(waits(w, "wider_default")["app"], "app_wiki");
}

/// S2 section 5: a gateway takes only routes that it can serve.
pub fn routes(w: &mut World) {
    let all = [
        (vec![Reach::Edge], json!({ "binding": "NOTES_1" })),
        (vec![Reach::Edge], json!({ "inner": "notes.inner.test" })),
        (
            vec![Reach::Cluster],
            json!({ "service": "http://notes.default:8080" }),
        ),
        (vec![Reach::Machine, Reach::Node], json!({ "port": 20_001 })),
    ];
    let at = |reach: Reach, route: &Value| {
        let mut next = document(1);
        next["apps"].as_array_mut().unwrap().pop();
        next["apps"][0]["route"] = route.clone();
        let core = Core::new(Settings {
            reach,
            ..settings()
        });
        (core, next)
    };
    for reach in [Reach::Edge, Reach::Cluster, Reach::Machine, Reach::Node] {
        for (right, route) in &all {
            w.store.policy = None;
            let (core, next) = at(reach, route);
            w.core = core;
            let decision = offer(w, &next);
            let is_right = match &decision {
                Decision::PolicyTaken { .. } => true,
                Decision::PolicyRefused {
                    reason: "form",
                    path,
                } => {
                    assert_eq!(path.as_deref(), Some("/apps/0/route"));
                    false
                }
                other => panic!("{other:?}"),
            };
            assert_eq!(is_right, right.contains(&reach), "{reach:?}: {route}");
        }
    }
    // One spelling for each, so two routes are the same if their text is.
    for address in [
        "http://notes:8080",
        "http://notes.default",
        "http://notes.default:8080/",
        "http://Notes.default:8080",
        "http://notes.10:8080",
        "http://notes.0x1f:8080",
        "https://notes.default:8080",
    ] {
        w.store.policy = None;
        let (core, next) = at(Reach::Cluster, &json!({ "service": address }));
        w.core = core;
        let decision = offer(w, &next);
        assert!(
            matches!(decision, Decision::PolicyRefused { reason: "form", .. }),
            "{address}: {decision:?}"
        );
    }
    assert_eq!(w.now, START);
}
