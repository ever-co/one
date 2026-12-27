//! Scenes with the real policy document: how it is taken, refused, kept and read again (S2 section 5).
//! The documents are written here by hand and not with the shared crate that reads them.

use std::fmt::Write as _;

use ever_one_app_gateway_core::{Bytes, Core, Decision, Event, Offer, Part, Pin, Upstream};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    Ask, DAY, HOME, MINUTE, NOTES, START, WIKI, World, claims, code_of, field, inner, person,
    settings,
};

/// A made-up key. Whoever knows its name can sign with it.
pub fn key(name: &str) -> Map<String, Value> {
    let half = format!("{name:A>43}");
    let key = json!({ "kty": "EC", "crv": "P-256", "x": half, "y": half });
    key.as_object().unwrap().clone()
}

pub fn pin(name: &str, owner: &str) -> Pin {
    Pin {
        key: key(name),
        owner: owner.into(),
    }
}

/// A stand-in for a signature.
pub fn seal(key: &Map<String, Value>, text: &[u8]) -> Vec<u8> {
    let half = Sha256::digest([key["x"].as_str().unwrap().as_bytes(), text].concat());
    [half, half].concat()
}

fn digest(bytes: &[u8]) -> String {
    let mut text = String::from("sha256:");
    for byte in Sha256::digest(bytes) {
        write!(text, "{byte:02x}").unwrap();
    }
    text
}

/// Two apps. `per_ada` is an administrator, `per_ben` may edit the notes.
pub fn document(version: u64) -> Value {
    let app = |id: &str, host: &str, grants: Value| {
        json!({
            "id": id,
            "environment": "production",
            "host": host,
            "route": { "inner": inner(id) },
            "access": {
                "default": "invited",
                "publicRoutes": [{ "path": "/share/*" }],
                "roles": ["admin", "editor", "user"],
            },
            "grants": grants,
        })
    };
    json!({
        "protocol": 1,
        "gateway": "gtw_1",
        "version": version,
        "issuedAt": "2026-12-19T08:00:00Z",
        "staleAfter": "P7D",
        "refuseAfter": "P30D",
        "workspace": "wks_1",
        "owner": "cp_one",
        "apps": [
            app("app_notes", NOTES, json!([{ "subject": "per_ben", "role": "editor" }])),
            app("app_wiki", WIKI, json!([])),
        ],
        "people": [
            { "id": "per_ada", "status": "active", "groups": ["admins", "members"] },
            { "id": "per_ben", "status": "active", "groups": ["members"] },
        ],
        "groups": [{ "id": "grp_writers", "name": "Writers", "claim": "made-up-writers" }],
    })
}

/// A part with its digest.
pub fn part_of(bytes: &[u8]) -> Part {
    Part {
        digest: digest(bytes),
        bytes: Bytes(bytes.into()),
    }
}

/// A head with the signature of one key.
pub fn sealed(head: Vec<u8>, by: &str) -> Offer {
    Offer {
        signature: Bytes(seal(&key(by), &head)),
        next_signature: None,
        head: Bytes(head),
    }
}

/// Signs a document with the key of this name, and has its two parts ready.
pub fn signed(w: &mut World, document: &Value, by: &str, next: Option<&Value>) -> Offer {
    let bytes = serde_json::to_vec(document).unwrap();
    let (first, second) = bytes.split_at(bytes.len() / 2);
    let parts = [first, second].map(part_of);
    let mut head = json!({
        "gateway": document["gateway"],
        "kind": "policy",
        "parts": [parts[0].digest, parts[1].digest],
        "protocol": document["protocol"],
        "size": bytes.len(),
        "version": document["version"],
    });
    if let Some(next) = next {
        head["next"] = next.clone();
    }
    w.parts.extend(parts);
    let mut offer = sealed(serde_json::to_vec(&head).unwrap(), by);
    let next = next.map(|next| seal(next["key"].as_object().unwrap(), &offer.head.0));
    offer.next_signature = next.map(Bytes);
    offer
}

pub fn offer(w: &mut World, document: &Value) -> Decision {
    let offer = signed(w, document, "1", None);
    w.event(Event::Policy(offer))
}

pub fn take(w: &mut World, document: &Value) {
    let version = document["version"].as_u64().unwrap();
    let decision = offer(w, document);
    assert!(
        matches!(decision, Decision::PolicyTaken { version: taken, .. } if taken == version),
        "{decision:?}"
    );
}

/// A gateway that has taken the first document, and nothing is left of the table.
pub fn begin(w: &mut World) {
    w.start_again();
    take(w, &document(1));
    assert_eq!(std::mem::take(&mut w.store.audit), ["cp_one policy.take"]);
}

pub fn https(host: &str, path: &str) -> String {
    format!("https://{host}{path}")
}

/// What the app's root answers this person: 200 when the request goes on to the app.
pub fn opens(w: &mut World, id: &str, host: &str) -> (u16, String) {
    let ask = w.as_person(id, Ask::get(&https(host, "/")));
    match w.send(ask) {
        Decision::Forward(_) => (200, String::new()),
        Decision::Answer(reply) => code_of(&reply),
        other => panic!("{other:?}"),
    }
}

pub fn refusal(status: u16, code: &str) -> (u16, String) {
    (status, code.into())
}

pub fn passes() -> (u16, String) {
    refusal(200, "")
}

pub fn taken(w: &mut World) {
    w.start_again();
    assert_eq!(
        w.refusal(Ask::get(&https(NOTES, "/share/a"))),
        refusal(503, "policy_refused"),
        "there is no policy yet"
    );
    begin(w);
    assert_eq!(w.store.policy.as_ref().unwrap().version, 1);
    w.passes(Ask::get(&https(NOTES, "/share/a")));
    assert_eq!(opens(w, "per_ben", NOTES), passes());
    assert_eq!(opens(w, "per_ben", WIKI), refusal(403, "no_access"));
    let ask = w.as_person("per_ben", Ask::get(&https(NOTES, "/")));
    let got = w.passes(ask);
    assert_eq!(got.to, Upstream::Inner("notes.inner.test".into()));
    assert_eq!(claims(&got)["roles"], json!(["user", "editor"]));
    assert_eq!(claims(&got)["wks"], "wks_1");

    let mut next = document(2);
    next["apps"][0]["grants"] = json!([]);
    next["apps"][1]["grants"] = json!([{ "subject": "members", "role": "user" }]);
    take(w, &next);
    assert_eq!(opens(w, "per_ben", NOTES), refusal(403, "no_access"));
    assert_eq!(opens(w, "per_ben", WIKI), passes());
    assert!(matches!(w.still_open(&got.open), Decision::End { .. }));
}

/// The reason, the path, and what is wrong.
type Case = (&'static str, Option<&'static str>, fn(&mut Value));

/// Every word of S2 for a refusal. The one in force stays, also in the store.
pub fn refused(w: &mut World) {
    begin(w);
    let kept = w.store.policy.clone();
    let cases: [Case; 7] = [
        ("gateway", None, |d| d["gateway"] = json!("gtw_2")),
        ("protocol", None, |d| d["protocol"] = json!(2)),
        ("version", None, |d| d["version"] = json!(1)),
        ("workspace", None, |d| d["workspace"] = json!("wks_2")),
        ("owner", None, |d| d["owner"] = json!("cp_two")),
        ("field_unknown", Some("/apps/0/madeUp"), |d| {
            d["apps"][0]["madeUp"] = json!(true);
        }),
        ("form", Some("/apps/1/host"), |d| {
            d["apps"][1]["host"] = json!(NOTES);
        }),
    ];
    let expect = |w: &mut World, offer: Offer, reason: &str, path: Option<&str>| {
        let decision = w.event(Event::Policy(offer));
        let Decision::PolicyRefused { reason: r, path: p } = &decision else {
            panic!("{reason}: {decision:?}")
        };
        assert_eq!((*r, p.as_deref()), (reason, path));
        assert_eq!(w.store.policy, kept, "{reason}");
        assert_eq!(opens(w, "per_ben", NOTES), passes(), "{reason}");
    };
    for (reason, path, change) in cases {
        let mut next = document(2);
        change(&mut next);
        let offer = signed(w, &next, "1", None);
        expect(w, offer, reason, path);
    }
    let offer = signed(w, &document(2), "2", None);
    expect(w, offer, "signature", None);
    // Only one half of the document can be had; then that half has other bytes.
    w.parts.clear();
    let offer = signed(w, &document(2), "1", None);
    let mut half = w.parts.pop().unwrap();
    expect(w, offer.clone(), "part_missing", None);
    half.bytes.0.push(b' ');
    w.parts.push(half);
    expect(w, offer, "hash", None);
    assert!(w.store.audit.iter().all(|line| !line.contains("policy")));
}

/// The store has the document, so nobody has to send it again. After a change of the key the old one counts
/// for what it has signed, and for nothing new.
pub fn after_a_restart(w: &mut World) {
    begin(w);
    let next = json!({ "key": key("2"), "owner": "cp_two" });
    let mut moved = document(2);
    moved["owner"] = json!("cp_two");
    let mut offer = signed(w, &moved, "1", Some(&next));
    let right = offer.next_signature.replace(Bytes(vec![0; 64]));
    let decision = w.event(Event::Policy(offer.clone()));
    assert!(
        matches!(
            decision,
            Decision::PolicyRefused {
                reason: "signature",
                ..
            }
        ),
        "the new key has to sign too: {decision:?}"
    );
    offer.next_signature = right;
    let decision = w.event(Event::Policy(offer));
    assert!(matches!(decision, Decision::PolicyTaken { version: 2, .. }));

    w.start_again();
    w.parts.clear();
    let share = https(NOTES, "/share/a");
    assert_eq!(
        w.refusal(Ask::get(&share)),
        refusal(503, "policy_refused"),
        "before its first minute timer"
    );
    assert!(matches!(w.event(Event::Timer), Decision::Rest));
    w.passes(Ask::get(&share));

    let mut later = document(3);
    later["owner"] = json!("cp_two");
    let old = signed(w, &later, "1", None);
    let decision = w.event(Event::Policy(old));
    assert!(matches!(
        decision,
        Decision::PolicyRefused {
            reason: "signature",
            ..
        }
    ));
    let new = signed(w, &later, "2", None);
    let decision = w.event(Event::Policy(new));
    assert!(matches!(decision, Decision::PolicyTaken { version: 3, .. }));
}

/// Two copies of the program over one store. What one takes counts in the other within a minute, and the
/// store alone says which document is the newest.
pub fn two_copies(w: &mut World) {
    begin(w);
    let mut first = Core::new(settings());
    w.swap(&mut first);
    assert!(matches!(w.event(Event::Timer), Decision::Rest));
    let mut next = document(2);
    next["apps"][0]["grants"] = json!([]);
    take(w, &next);
    w.swap(&mut first);
    assert_eq!(opens(w, "per_ben", NOTES), passes(), "it has not heard yet");
    w.now += MINUTE;
    assert!(matches!(w.event(Event::Timer), Decision::Rest));
    assert_eq!(opens(w, "per_ben", NOTES), refusal(403, "no_access"));

    // The other one takes a third, and this one is offered the second again: it asks the store first.
    w.swap(&mut first);
    let mut third = document(3);
    third["people"][1]["status"] = json!("paused");
    take(w, &third);
    w.swap(&mut first);
    let decision = offer(w, &next);
    assert!(matches!(
        decision,
        Decision::PolicyRefused {
            reason: "version",
            ..
        }
    ));
    w.now += MINUTE;
    assert!(matches!(w.event(Event::Timer), Decision::Rest));
    assert_eq!(opens(w, "per_ben", NOTES), refusal(401, "sign_in_required"));

    // Ben comes back, and within one minute the other one shuts him out and lets him in again. This one
    // hears only of the end, and has just read his session.
    take(w, &document(4));
    assert_eq!(opens(w, "per_ben", NOTES), passes());
    w.swap(&mut first);
    assert!(matches!(w.event(Event::Timer), Decision::Rest));
    for version in [5, 6] {
        let mut next = document(version);
        next["people"][1]["status"] = json!(if version == 5 { "paused" } else { "active" });
        take(w, &next);
    }
    w.swap(&mut first);
    assert!(matches!(w.event(Event::Timer), Decision::Rest));
    let nobody = refusal(401, "sign_in_required");
    assert_eq!(w.refusal(bens_old()), nobody, "his session has ended");
}

/// The session that Ben has had at the notes.
fn bens_old() -> Ask {
    let ask = Ask::get(&https(NOTES, "/"));
    ask.with("Cookie", &format!("__Host-ever_app={NOTES}-per_ben"))
}

/// Every word but `active`, also one that nobody knows, and a person who is not in the document any more.
pub fn people(w: &mut World) {
    begin(w);
    let mut version = 1;
    for status in ["paused", "removed", "made-up"] {
        assert_eq!(opens(w, "per_ben", NOTES), passes());
        version += 1;
        let mut without = document(version);
        without["people"][1]["status"] = json!(status);
        take(w, &without);
        let theirs = |w: &World| {
            let sessions = w.store.sessions.values();
            sessions.filter(|s| s.person.id == "per_ben").count()
        };
        assert_eq!(theirs(w), 0, "{status}: ended in the store");
        let nobody = refusal(401, "sign_in_required");
        assert_eq!(w.refusal(bens_old()), nobody, "{status}");
        version += 1;
        take(w, &document(version));
        assert_eq!(
            w.refusal(bens_old()),
            nobody,
            "{status}: it does not come back"
        );
    }
    // The second person of the list is gone as a whole.
    assert_eq!(opens(w, "per_ben", NOTES), passes());
    let mut without = document(version + 1);
    without["people"].as_array_mut().unwrap().pop();
    take(w, &without);
    assert!(w.store.sessions.values().all(|s| s.person.id != "per_ben"));
}

/// Decision 32: the old host of an app that moved, and of one that is gone.
pub fn old_hosts(w: &mut World) {
    const PAPERS: &str = "papers.example.com";
    begin(w);
    let mut next = document(2);
    next["apps"][0]["host"] = json!(PAPERS);
    next["apps"].as_array_mut().unwrap().remove(1);
    take(w, &next);
    let page = https(NOTES, "/a?b=c");
    let wiki = https(WIKI, "/");
    let reply = w.reply(Ask::get(&page));
    assert_eq!(reply.status, 308);
    let to = field(&reply.fields, "Location").unwrap();
    assert_eq!(to, https(PAPERS, "/a?b=c"));
    assert_eq!(w.refusal(Ask::get(&wiki)), refusal(410, "app_gone"));
    let kept = &w.store.policy.as_ref().unwrap().local.former;
    assert_eq!(kept.len(), 2);
    assert_eq!(
        kept[1].app.host, WIKI,
        "its last entry is kept (decision 36)"
    );

    // Still so after the next document and a new start, and not a day longer.
    w.now += 29 * DAY;
    next["version"] = json!(3);
    take(w, &next);
    w.start_again();
    w.event(Event::Timer);
    assert_eq!(w.reply(Ask::get(&page)).status, 308);
    assert_eq!(w.refusal(Ask::get(&wiki)), refusal(410, "app_gone"));
    w.now += DAY;
    for address in [&page, &wiki] {
        assert_eq!(w.refusal(Ask::get(address)), refusal(404, "app_not_found"));
    }
    next["version"] = json!(4);
    take(w, &next);
    assert_eq!(w.store.policy.as_ref().unwrap().local.former, []);

    // An app that is marked as removed, left out later, and then comes back to its host.
    next["version"] = json!(5);
    next["apps"][0]["state"] = json!("removed");
    take(w, &next);
    let papers = https(PAPERS, "/share/a");
    assert_eq!(w.refusal(Ask::get(&papers)), refusal(410, "app_gone"));
    next["version"] = json!(6);
    let app = next["apps"].as_array_mut().unwrap().remove(0);
    take(w, &next);
    assert_eq!(w.refusal(Ask::get(&papers)), refusal(410, "app_gone"));
    let kept = &w.store.policy.as_ref().unwrap().local.former;
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].app.state, None, "as it was before it was removed");
    next["version"] = json!(7);
    next["apps"] = json!([app]);
    next["apps"][0]["state"] = json!("ready");
    take(w, &next);
    w.passes(Ask::get(&papers));
    assert_eq!(w.store.policy.as_ref().unwrap().local.former, []);
}

/// The old host is given to no other app for 30 days (S2 section 6), whatever the document says.
pub fn held_hosts(w: &mut World) {
    const PAPERS: &str = "papers.example.com";
    begin(w);
    let ask = w.as_person("per_ben", Ask::get(&https(NOTES, "/")));
    let before = w.passes(ask);
    // The notes move, and the wiki gets their host in the same document.
    let mut next = document(2);
    next["apps"][0]["host"] = json!(PAPERS);
    next["apps"][0]["grants"] = json!([
        { "subject": "per_ada", "role": "user" },
        { "subject": "app:app_wiki", "role": "user" },
    ]);
    next["apps"][1]["host"] = json!(NOTES);
    let decision = offer(w, &next);
    let Decision::PolicyTaken {
        version: 2, held, ..
    } = decision
    else {
        panic!("{decision:?}")
    };
    assert_eq!(held, [NOTES], "the rest of the document counts");
    let page = https(NOTES, "/share/a");
    let reply = w.reply(Ask::get(&page));
    assert_eq!(reply.status, 308);
    let to = field(&reply.fields, "Location").unwrap();
    assert_eq!(to, https(PAPERS, "/share/a"));
    let wiki = w.refusal(Ask::get(&https(WIKI, "/share/a")));
    assert_eq!(wiki, refusal(403, "app_closed"), "else it led to the notes");
    assert!(matches!(w.still_open(&before.open), Decision::End { .. }));
    // An open page of the notes still has the old origin. It is not the wiki, which may call the notes.
    let call = |w: &mut World| {
        let ask = w.as_person("per_ada", Ask::post(&https(PAPERS, "/data")));
        w.send(ask.from("https://notes.example.com"))
    };
    let Decision::Answer(reply) = call(w) else {
        panic!("the old page is taken for the wiki")
    };
    assert_eq!(code_of(&reply), refusal(403, "origin_refused"));

    // The wiki is gone before it ever had the host: its entry is kept, and the host is still the notes'.
    next["version"] = json!(3);
    let wiki = next["apps"].as_array_mut().unwrap().remove(1);
    w.now += DAY;
    take(w, &next);
    let kept = &w.store.policy.as_ref().unwrap().local.former;
    let kept: Vec<_> = kept
        .iter()
        .map(|f| (&*f.app.id, &*f.app.host, f.had_host))
        .collect();
    assert_eq!(
        kept,
        [
            ("app_notes", NOTES, true),
            ("app_wiki", WIKI, true),
            ("app_wiki", NOTES, false),
        ]
    );
    assert_eq!(w.reply(Ask::get(&page)).status, 308);

    // Once more, and on the 30th day the host is free without another document.
    next["version"] = json!(4);
    next["apps"].as_array_mut().unwrap().push(wiki);
    take(w, &next);
    w.now = START + 30 * DAY - 1;
    assert_eq!(w.reply(Ask::get(&page)).status, 308);
    w.now += 1;
    let got = w.passes(Ask::get(&page));
    assert_eq!(got.to, Upstream::Inner("wiki.inner.test".into()));
    // Ada signs in again: a month is longer than her session.
    w.store.sessions.clear();
    let decision = call(w);
    assert!(matches!(decision, Decision::Forward(_)), "{decision:?}");
}

/// Two apps change places in one document. Neither gets the other's host, and nobody is sent in a circle.
pub fn swapped_hosts(w: &mut World) {
    begin(w);
    let mut next = document(2);
    next["apps"][0]["host"] = json!(WIKI);
    next["apps"][1]["host"] = json!(NOTES);
    take(w, &next);
    for host in [NOTES, WIKI] {
        let share = https(host, "/share/a");
        assert_eq!(w.refusal(Ask::get(&share)), refusal(403, "app_closed"));
    }
    // The other environment of an app is not another app.
    let mut version = 3;
    let mut at = |w: &mut World, environment: &str| {
        let mut next = document(version);
        version += 1;
        next["apps"][0]["environment"] = json!(environment);
        take(w, &next);
        w.passes(Ask::get(&https(NOTES, "/share/a")));
    };
    at(w, "production");
    at(w, "staging");
}

/// An app whose new host is still kept for another one. At its old host it is closed, whoever asks: a
/// sign-in would lead to the new host, and there is nothing yet.
pub fn no_host_yet(w: &mut World) {
    const PAPERS: &str = "papers.example.com";
    begin(w);
    let mut next = document(2);
    next["apps"][0]["host"] = json!(PAPERS);
    take(w, &next);
    w.now += DAY;
    w.signed_in_at_home("per_ada");
    let (_, decision) = w.browse(&https(WIKI, "/"));
    let Decision::Forward(before) = decision else {
        panic!("{decision:?}")
    };
    next["version"] = json!(3);
    next["apps"][1]["host"] = json!(NOTES);
    take(w, &next);

    for path in ["/", "/share/a"] {
        let at = https(WIKI, path);
        let a_program = w.refusal(Ask::get(&at));
        assert_eq!(a_program, refusal(403, "app_closed"));
        let with_a_session = w.in_browser(Ask::get(&at).page());
        for ask in [Ask::get(&at).page(), with_a_session] {
            let reply = w.reply(ask);
            assert_eq!(reply.status, 403, "{path}: {reply:?}");
            assert!(reply.body.contains("This app is closed for now."));
        }
    }
    let (way, _) = w.browse(&https(WIKI, "/"));
    assert_eq!(way.len(), 1, "nobody is sent anywhere: {way:?}");
    assert!(matches!(
        w.still_open(&before.open),
        Decision::End { code: "app_closed" }
    ));
    // Its own pages are those of the host that is asked, so people can still sign out there.
    let token = w.form_token(WIKI);
    w.body = format!("token={token}").into_bytes();
    let ask = Ask::post(&https(WIKI, "/.ever/sign-out")).from(&https(WIKI, ""));
    let ask = w.in_browser(ask.with("Content-Type", "application/x-www-form-urlencoded"));
    let there = |w: &World| {
        let mut all = w.store.sessions.values();
        all.any(|session| session.host == WIKI)
    };
    assert!(there(w));
    assert_eq!(w.reply(ask).status, 200);
    assert!(!there(w));

    // The new host is free now, and for one more day the old one leads there.
    w.now = START + 30 * DAY;
    w.passes(Ask::get(&https(NOTES, "/share/a")));
    assert_eq!(w.reply(Ask::get(&https(WIKI, "/"))).status, 308);
}

/// The store has a document that this copy of the program cannot read. It goes on with the one before, and
/// says so every minute until it has a readable one.
pub fn unreadable(w: &mut World) {
    let says = |w: &mut World, counts: Option<u64>| {
        w.now += MINUTE;
        let decision = w.event(Event::Timer);
        let Decision::PolicyUnreadable {
            version, in_force, ..
        } = decision
        else {
            panic!("{decision:?}")
        };
        assert_eq!((version, in_force), (2, counts));
    };
    begin(w);
    let mut kept = w.store.policy.clone().unwrap();
    (kept.revision, kept.version) = (2, 2);
    kept.parts.clear();
    w.store.policy = Some(kept);
    for _ in 0..3 {
        says(w, Some(1));
    }
    assert_eq!(opens(w, "per_ben", NOTES), passes());
    w.store.away = true;
    says(w, Some(1));
    w.store.away = false;

    // A copy that starts now has none.
    let mut other = Core::new(settings());
    w.swap(&mut other);
    says(w, None);
    says(w, None);
    assert_eq!(opens(w, "per_ben", NOTES), refusal(503, "policy_refused"));
    take(w, &document(3));
    assert!(matches!(w.event(Event::Timer), Decision::Rest));
    w.swap(&mut other);
    assert!(matches!(w.event(Event::Timer), Decision::Rest));
    assert_eq!(opens(w, "per_ben", NOTES), passes());
}

/// Rule 4: people keep working with an old document, unless the workspace wants that apps close.
pub fn too_old(w: &mut World) {
    begin(w);
    w.now = START + 400 * DAY;
    w.event(Event::Timer);
    assert_eq!(opens(w, "per_ben", NOTES), passes());

    let mut strict = document(2);
    strict["signIn"] = json!({ "failClosed": true });
    w.now = START + 30 * DAY - MINUTE;
    take(w, &strict);
    let ask = w.as_person("per_ben", Ask::get(&https(NOTES, "/stream")));
    let stream = w.passes(ask);
    w.now += MINUTE;
    let closed = refusal(503, "policy_refused");
    assert_eq!(opens(w, "per_ben", NOTES), closed);
    assert_eq!(w.refusal(Ask::get(&https(NOTES, "/share/a"))), closed);
    assert!(matches!(
        w.still_open(&stream.open),
        Decision::End {
            code: "policy_refused"
        }
    ));
    w.signed_in_at_home("per_ada");
    let ask = w.in_browser(Ask::get(&https(HOME, "/.ever/sign-out")).page());
    assert_eq!(w.reply(ask).status, 200, "the home stays open");
    let state = "A".repeat(43);
    let way = format!("/authorize?app={NOTES}&return=/&state={state}");
    let ask = w.in_browser(Ask::get(&https(HOME, &way)));
    assert_eq!(w.refusal(ask), closed, "and makes no codes for apps");
}

/// Every kind of subject (S2 section 5, rule 0), through the whole way of a request.
pub fn subjects(w: &mut World) {
    begin(w);
    let mut version = 1;
    let mut with = |w: &mut World, grants: Value| {
        version += 1;
        let mut next = document(version);
        next["apps"][0]["grants"] = grants;
        take(w, &next);
        w.now += MINUTE;
    };
    let source = person("per_cem").source;
    let no = || refusal(403, "no_access");
    with(w, json!([{ "subject": "per_cem", "role": "user" }]));
    assert_eq!(opens(w, "per_cem", NOTES), passes());
    assert_eq!(opens(w, "per_ben", NOTES), no());
    with(w, json!([{ "subject": "members", "role": "user" }]));
    assert_eq!(opens(w, "per_ben", NOTES), passes());
    assert_eq!(opens(w, "per_cem", NOTES), no());
    with(w, json!([{ "subject": "admins", "role": "user" }]));
    assert_eq!(opens(w, "per_ada", NOTES), passes());
    assert_eq!(opens(w, "per_ben", NOTES), no());

    let of_source = format!("source:{source}");
    with(w, json!([{ "subject": of_source, "role": "user" }]));
    assert_eq!(opens(w, "per_cem", NOTES), passes());
    let mut at = |w: &mut World, domain: &str| {
        with(
            w,
            json!([{ "subject": of_source, "role": "user", "mailDomain": domain }]),
        );
    };
    at(w, "example.com");
    assert_eq!(opens(w, "per_cem", NOTES), passes());
    at(w, "example.org");
    assert_eq!(opens(w, "per_cem", NOTES), no());
    at(w, "example.com");
    for session in w.store.sessions.values_mut() {
        session.person.email_verified = false;
    }
    w.now += MINUTE;
    assert_eq!(
        opens(w, "per_cem", NOTES),
        no(),
        "nobody has checked the address"
    );

    let until = "2026-12-19T12:00:00Z";
    let minutes = (w.now - START) / MINUTE;
    assert!(minutes < 240);
    with(
        w,
        json!([{ "subject": "grp_writers", "role": "editor", "until": until }]),
    );
    assert_eq!(opens(w, "per_cem", NOTES), no());
    for session in w.store.sessions.values_mut() {
        let names = vec!["made-up-writers".into()];
        session.person.state_groups(names, true);
    }
    w.now += MINUTE;
    assert_eq!(opens(w, "per_cem", NOTES), passes());
    w.now = START + 240 * MINUTE;
    assert_eq!(opens(w, "per_cem", NOTES), no(), "the grant has ended");

    // Another app may call this one, and only where it runs itself.
    let call = || Ask::post(&https(NOTES, "/data")).from("https://wiki.example.com");
    let ask = w.as_person("per_ada", call());
    assert_eq!(w.refusal(ask), refusal(403, "cross_app_denied"));
    with(w, json!([{ "subject": "app:app_wiki", "role": "user" }]));
    let ask = w.as_person("per_ada", call());
    w.passes(ask);
}

/// What a request needs of an entry arrives as it was written.
pub fn entries(w: &mut World) {
    begin(w);
    let mut next = document(2);
    next["apps"][0]["signIn"] =
        json!({ "mode": "headers", "headers": { "user": "X-Made-Up-User" } });
    next["apps"][0]["closedPaths"] = json!(["/metrics"]);
    next["apps"][0]["mode"] = json!("readOnly");
    next["apps"][0]["until"] = json!("2026-12-19T09:00:00Z");
    next["apps"][1]["state"] = json!("paused");
    next["apps"][1]["signIn"] = json!({ "mode": "identity" });
    take(w, &next);
    let ask = w.as_person("per_ben", Ask::get(&https(NOTES, "/")));
    let got = w.passes(ask);
    assert_eq!(
        field(&got.fields, "X-Made-Up-User").as_deref(),
        Some("per_ben")
    );
    let ask = w.as_person("per_ben", Ask::get(&https(NOTES, "/metrics")));
    assert_eq!(w.refusal(ask), refusal(404, "not_found"));
    let post = |w: &mut World| {
        let ask = w.as_person("per_ben", Ask::post(&https(NOTES, "/")));
        ask.from("https://notes.example.com")
    };
    let ask = post(w);
    assert_eq!(w.refusal(ask), refusal(503, "app_read_only"));
    w.now = START + 60 * MINUTE;
    let ask = post(w);
    w.passes(ask);
    assert_eq!(opens(w, "per_ada", WIKI), refusal(403, "app_closed"));
    // The names of fields count in the mode `headers` alone.
    next["version"] = json!(3);
    next["apps"][0]["signIn"]["mode"] = json!("identity");
    // A public path without a list of methods may be read. An empty list is something else: nobody may.
    next["apps"][0]["access"]["publicRoutes"] =
        json!([{ "path": "/share/*" }, { "path": "/nothing", "methods": [] }]);
    take(w, &next);
    let ask = w.as_person("per_ben", Ask::get(&https(NOTES, "/")));
    assert_eq!(field(&w.passes(ask).fields, "X-Made-Up-User"), None);
    w.passes(Ask::get(&https(NOTES, "/share/a")));
    let nobody = refusal(401, "sign_in_required");
    assert_eq!(w.refusal(Ask::get(&https(NOTES, "/nothing"))), nobody);
}
