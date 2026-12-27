//! The store of the server form (spec 088), the same list on both databases: a file of SQLite, and a
//! schema of its own in the PostgreSQL of `DATABASE_URL`.
//!
//! Without `DATABASE_URL` the tests of PostgreSQL fail, unless `EVER_ALLOW_NO_DB` is set: a green run that
//! skipped them would say nothing about the database of every cluster.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "this is a test; the notice of a skip has to reach whoever runs it"
)]

use std::str::FromStr as _;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ever_one_app_gateway_core::{
    Answered, AuditLine, Handoff, Hash, KeptPolicy, Key, KeyState, KeyTable, Millis, Person,
    Refusal, Refusals, Session, SessionKind, StoreOp, Who,
};
use ever_one_app_gateway_server::store::{Store, StoreError};
use ever_one_app_gateway_server::vault::Vault;
use ever_one_crypto::es256::Es256PublicKey;

#[macro_use]
mod common;

use common::{At, Db, fresh};

const NOW: Millis = 1_797_667_200_000;

/// A trace of the core in which the policy changes six times; its parts change too.
const TRACE: &str = include_str!("../../app-gateway-core/fixtures/traces/local-app-closed.jsonl");

both!(
    a_session_comes_back_whole,
    stale_writes_nothing,
    each_who_ends_its_sessions,
    a_sign_out_is_wholly_before_or_after_a_code,
    a_code_is_given_once,
    one_of_twenty_writers_wins,
    a_policy_keeps_its_parts_and_no_old_ones,
    ends_in_the_same_step,
    refusals_are_counted,
    no_step_without_its_audit,
    the_sweep_takes_what_has_ended,
    a_new_start_finds_everything,
    an_unknown_newer_migration_is_no_reason_to_stop,
    a_new_sealing_key_takes_over,
    no_private_key_in_the_store,
    a_locked_store_is_away_within_the_limit,
);

// ---- what the tests write -------------------------------------------------------------------------------

fn hash(mark: &str) -> Hash {
    let digest = ring::digest::digest(&ring::digest::SHA256, mark.as_bytes());
    Hash(digest.as_ref().try_into().expect("32 bytes"))
}

fn person(id: &str) -> Person {
    Person {
        id: id.to_owned(),
        source: "src_made_up".to_owned(),
        email: Some(format!("{id}@example.com")),
        email_verified: true,
        name: Some("Ada Made-Up".to_owned()),
        picture: Some("https://example.com/a.png".to_owned()),
        stated_groups: vec!["made-up-writers".to_owned(), "made-up-readers".to_owned()],
    }
}

fn session(mark: &str, kind: SessionKind, sid: &str, who: &str) -> Session {
    Session {
        hash: hash(mark),
        kind,
        sid: sid.to_owned(),
        host: match kind {
            SessionKind::Home => "home.example.com".to_owned(),
            SessionKind::App => "notes.example.com".to_owned(),
        },
        person: person(who),
        signed_in_at: NOW - 3_000,
        seen_at: NOW - 2_000,
        ends_at: NOW + 3_600_000,
    }
}

fn line(action: &'static str) -> AuditLine {
    AuditLine {
        at: NOW,
        request: "req_made_up".to_owned(),
        who: "per_ada".to_owned(),
        app: Some("app_notes".to_owned()),
        action,
        target: Some("per_ben".to_owned()),
        change: Some("lch_made_up".to_owned()),
        admin_by_group: true,
    }
}

fn handoff(mark: &str, ends_at: Millis) -> Handoff {
    Handoff {
        hash: hash(mark),
        app: "app_notes".to_owned(),
        environment: "production".to_owned(),
        state: hash("the state cookie"),
        back: "/notes/1?view=all".to_owned(),
        sid: "sid_ada".to_owned(),
        person: person("per_ada"),
        signed_in_at: NOW - 3_000,
        ends_at,
    }
}

fn key(id: &str, state: KeyState, since: Millis) -> Key {
    Key {
        id: id.to_owned(),
        x: format!("x of {id}"),
        y: format!("y of {id}"),
        sealed: format!("sealed {id}").into_bytes(),
        state,
        since,
    }
}

/// The policies of the trace, in their order: revisions 1 to 6. The third names one part twice, the fourth
/// has none of the parts before.
fn policies() -> Vec<KeptPolicy> {
    let mut all = Vec::new();
    for line in TRACE.lines().filter(|line| line.contains("\"policyPut\"")) {
        let line: serde_json::Value = serde_json::from_str(line).expect("a line of the trace");
        for need in line["needs"].as_array().into_iter().flatten() {
            if let Some(policy) = need.pointer("/store/op/policyPut/policy") {
                all.push(serde_json::from_value(policy.clone()).expect("a kept policy"));
            }
        }
    }
    all
}

fn put(session: &Session) -> StoreOp {
    StoreOp::SessionPut {
        session: Box::new(session.clone()),
        replaces: None,
    }
}

fn put_policy(was: u64, policy: &KeptPolicy, ends: &[&str]) -> StoreOp {
    StoreOp::PolicyPut {
        was,
        policy: Box::new(policy.clone()),
        ends: ends.iter().map(|&id| id.to_owned()).collect(),
    }
}

#[track_caller]
fn done(answer: &Answered) {
    assert!(matches!(answer, Answered::Done), "{answer:?}");
}

#[track_caller]
fn stale(answer: &Answered) {
    assert!(matches!(answer, Answered::Stale), "{answer:?}");
}

async fn get(store: &Store, hash: Hash) -> Option<Session> {
    match store.step(&StoreOp::SessionGet { hash }, &[]).await {
        Answered::Session(session) => session.map(|session| *session),
        other => panic!("{other:?}"),
    }
}

async fn keys(store: &Store) -> KeyTable {
    match store.step(&StoreOp::KeysGet, &[]).await {
        Answered::Keys(table) => table,
        other => panic!("{other:?}"),
    }
}

async fn policy(store: &Store, newer_than: u64) -> Option<KeptPolicy> {
    match store.step(&StoreOp::PolicyGet { newer_than }, &[]).await {
        Answered::Policy(policy) => policy.map(|policy| *policy),
        other => panic!("{other:?}"),
    }
}

async fn refusals(store: &Store) -> Option<Refusals> {
    match store.step(&StoreOp::PolicyRefusals, &[]).await {
        Answered::Refusals(refusals) => refusals,
        other => panic!("{other:?}"),
    }
}

// ---- the list ---------------------------------------------------------------------------------------------

async fn a_session_comes_back_whole(db: Db) {
    let store = &db.store;
    let home = session("home value", SessionKind::Home, "sid_ada", "per_ada");
    let app = session("app value", SessionKind::App, "sid_ada", "per_ada");
    done(&store.step(&put(&home), &[line("session.sign_in")]).await);
    done(&store.step(&put(&app), &[line("app.open")]).await);
    assert_eq!(get(store, home.hash).await, Some(home.clone()));
    assert_eq!(get(store, app.hash).await, Some(app.clone()));

    let seen = StoreOp::SessionSeen {
        hash: app.hash,
        at: NOW + 60_000,
        ends_at: NOW + 7_200_000,
    };
    done(&store.step(&seen, &[]).await);
    let after = get(store, app.hash).await.expect("still there");
    assert_eq!(
        (after.seen_at, after.ends_at),
        (NOW + 60_000, NOW + 7_200_000)
    );
    assert_eq!(
        after.signed_in_at, app.signed_in_at,
        "use does not move the sign-in"
    );

    // A browser that signs in again gets a new value, and the old one is worth nothing from then on.
    let again = session("home value 2", SessionKind::Home, "sid_ada_2", "per_ada");
    let renew = StoreOp::SessionPut {
        session: Box::new(again.clone()),
        replaces: Some(home.hash),
    };
    done(&store.step(&renew, &[line("session.sign_in")]).await);
    assert_eq!(get(store, home.hash).await, None);
    assert_eq!(get(store, again.hash).await, Some(again));
    assert_eq!(db.count("gtw_audit").await, 3);
    db.done().await;
}

async fn stale_writes_nothing(db: Db) {
    let store = &db.store;
    let gone = StoreOp::SessionSeen {
        hash: hash("ended elsewhere"),
        at: NOW,
        ends_at: NOW + 1,
    };
    stale(&store.step(&gone, &[line("session.seen")]).await);
    // A code on its way, and the person signed out meanwhile.
    let app = session("app value", SessionKind::App, "sid_gone", "per_ada");
    stale(&store.step(&put(&app), &[line("app.open")]).await);
    assert_eq!(get(store, app.hash).await, None);
    // An app session does not count as the home of another.
    let other = session("other app", SessionKind::App, "sid_gone", "per_ada");
    done(
        &store
            .step(
                &put(&session("home", SessionKind::Home, "sid_here", "per_ada")),
                &[],
            )
            .await,
    );
    stale(&store.step(&put(&other), &[line("app.open")]).await);

    let keys = StoreOp::KeysPut {
        was: 4,
        keys: vec![key("k1", KeyState::Signing, NOW)],
    };
    stale(&store.step(&keys, &[line("key.rotate")]).await);
    let all = policies();
    stale(
        &store
            .step(&put_policy(1, &all[0], &[]), &[line("policy.take")])
            .await,
    );
    done(&store.step(&put_policy(0, &all[0], &[]), &[]).await);
    stale(
        &store
            .step(&put_policy(0, &all[1], &[]), &[line("policy.take")])
            .await,
    );
    assert_eq!(policy(store, 0).await, Some(all[0].clone()));

    assert_eq!(
        db.count("gtw_audit").await,
        0,
        "a step that was not done has no line"
    );
    assert_eq!(db.count("gtw_sessions").await, 1);
    db.done().await;
}

async fn each_who_ends_its_sessions(db: Db) {
    let store = &db.store;
    let all = [
        session("ada home a", SessionKind::Home, "sid_a", "per_ada"),
        session("ada app a1", SessionKind::App, "sid_a", "per_ada"),
        session("ada app a2", SessionKind::App, "sid_a", "per_ada"),
        session("ada home b", SessionKind::Home, "sid_b", "per_ada"),
        session("ada app b", SessionKind::App, "sid_b", "per_ada"),
        session("ben home c", SessionKind::Home, "sid_c", "per_ben"),
        session("ben app c", SessionKind::App, "sid_c", "per_ben"),
    ];
    for one in &all {
        done(&store.step(&put(one), &[]).await);
    }
    let left = async |store: &Store| {
        let mut left = Vec::new();
        for (number, one) in all.iter().enumerate() {
            if get(store, one.hash).await.is_some() {
                left.push(number);
            }
        }
        left
    };
    let end = |who| StoreOp::SessionsEnd { who };

    done(
        &store
            .step(&end(Who::One(all[1].hash)), &[line("app.sign_out")])
            .await,
    );
    assert_eq!(left(store).await, [0, 2, 3, 4, 5, 6]);
    done(
        &store
            .step(
                &end(Who::SignIn("sid_a".to_owned())),
                &[line("session.sign_out")],
            )
            .await,
    );
    assert_eq!(left(store).await, [3, 4, 5, 6]);
    done(
        &store
            .step(
                &end(Who::Person("per_ada".to_owned())),
                &[line("person.remove")],
            )
            .await,
    );
    assert_eq!(left(store).await, [5, 6]);
    // Nobody left to end is no fault.
    done(
        &store
            .step(&end(Who::Person("per_ada".to_owned())), &[])
            .await,
    );
    assert_eq!(db.count("gtw_audit").await, 3);
    db.done().await;
}

/// A sign-out and the session of an app that is written at the same moment: whichever comes first, nothing
/// of the sign-in is left. In PostgreSQL this holds only because the sign-out holds the home's session in a
/// statement of its own before it deletes; a single `DELETE` would not see the app's session that was
/// written meanwhile.
async fn a_sign_out_is_wholly_before_or_after_a_code(db: Db) {
    let rounds = if db.postgres_here() { 300 } else { 60 };
    let (mut first, mut second) = (0, 0);
    // A longer step of the app leaves more time for the sign-out to come between.
    let lines = vec![line("app.open"); 6];
    for round in 0..rounds {
        let sid = format!("sid_{round}");
        let home = session(&format!("home {round}"), SessionKind::Home, &sid, "per_ada");
        done(&db.store.step(&put(&home), &[]).await);
        let app = session(&format!("app {round}"), SessionKind::App, &sid, "per_ada");
        let (store, open) = (db.store.clone(), put(&app));
        let lines = lines.clone();
        let opens = tokio::spawn(async move { store.step(&open, &lines).await });
        let end = StoreOp::SessionsEnd {
            who: Who::SignIn(sid),
        };
        let ends = db.store.step(&end, &[line("session.sign_out")]).await;
        done(&ends);
        match opens.await.expect("the step") {
            Answered::Done => first += 1,
            Answered::Stale => second += 1,
            other => panic!("{other:?}"),
        }
        assert_eq!(get(&db.store, app.hash).await, None, "round {round}");
        assert_eq!(get(&db.store, home.hash).await, None, "round {round}");
    }
    eprintln!("the app's session came first {first} times, the sign-out {second} times");
    db.done().await;
}

async fn a_code_is_given_once(db: Db) {
    let code = handoff("the code", NOW + 60_000);
    let put = StoreOp::HandoffPut {
        handoff: Box::new(code.clone()),
    };
    done(&db.store.step(&put, &[]).await);
    let mut takers = Vec::new();
    for _ in 0..20 {
        let store = db.store.clone();
        let take = StoreOp::HandoffTake { hash: code.hash };
        takers.push(tokio::spawn(async move { store.step(&take, &[]).await }));
    }
    let (mut given, mut taken, mut away) = (Vec::new(), 0, 0);
    for taker in takers {
        match taker.await.expect("the step") {
            Answered::Handoff(Some(handoff)) => given.push(*handoff),
            Answered::Handoff(None) => taken += 1,
            // A step past the store's time limit on a loaded computer: the code is not given.
            Answered::Away => away += 1,
            other => panic!("{other:?}"),
        }
    }
    assert!(given.len() <= 1, "the code was given {} times", given.len());
    if given.is_empty() {
        // Never giving it is the safe side; without an `Away` it is a fault.
        assert!(
            away > 0,
            "nobody got the code, and no step was away ({taken} already taken)"
        );
        let left = db.count("gtw_once").await;
        eprintln!("loaded: the code went to nobody ({away} away, {taken} taken, {left} left)");
        // `Away` is any failed step, not only a slow one: the take is proven to work alone, so that
        // a broken take cannot pass here as a loaded computer.
        let alone = if left > 0 {
            // The code is still there: a take alone gives it.
            let take = StoreOp::HandoffTake { hash: code.hash };
            (db.store.step(&take, &[]).await, code)
        } else {
            // A taker that was away took it and lost the answer: a second code goes in and out.
            let second = handoff("the second code", NOW + 60_000);
            let put = StoreOp::HandoffPut {
                handoff: Box::new(second.clone()),
            };
            done(&db.store.step(&put, &[]).await);
            let take = StoreOp::HandoffTake { hash: second.hash };
            (db.store.step(&take, &[]).await, second)
        };
        match alone {
            (Answered::Handoff(Some(handoff)), code) => assert_eq!(*handoff, code),
            (other, _) => panic!("a take alone did not give the code: {other:?}"),
        }
    } else {
        assert_eq!(given, [code]);
        assert_eq!(db.count("gtw_once").await, 0);
        if away > 0 {
            eprintln!("{away} of the takers were away on a loaded computer");
        }
    }
    db.done().await;
}

async fn one_of_twenty_writers_wins(db: Db) {
    // Keys.
    let table = |n: u64| {
        vec![
            key(&format!("old {n}"), KeyState::Retired, NOW - 1),
            key(&format!("new {n}"), KeyState::Signing, NOW),
        ]
    };
    let mut writers = Vec::new();
    for n in 0..20 {
        let store = db.store.clone();
        let op = StoreOp::KeysPut {
            was: 0,
            keys: table(n),
        };
        writers.push(tokio::spawn(async move {
            (n, store.step(&op, &[line("key.rotate")]).await)
        }));
    }
    let mut won = Vec::new();
    for writer in writers {
        match writer.await.expect("the step") {
            (n, Answered::Done) => won.push(n),
            (_, Answered::Stale) => {}
            (_, other) => panic!("{other:?}"),
        }
    }
    let [n] = won[..] else { panic!("{won:?} won") };
    let expected = KeyTable {
        revision: 1,
        keys: table(n),
    };
    assert_eq!(keys(&db.store).await, expected);

    // The policy, the first one and one after it.
    let all = policies();
    for (was, next) in [(0, &all[0]), (1, &all[1])] {
        let mut writers = Vec::new();
        for _ in 0..20 {
            let (store, op) = (db.store.clone(), put_policy(was, next, &[]));
            writers.push(tokio::spawn(async move {
                store.step(&op, &[line("policy.take")]).await
            }));
        }
        let mut won = 0;
        for writer in writers {
            match writer.await.expect("the step") {
                Answered::Done => won += 1,
                Answered::Stale => {}
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(won, 1, "after revision {was}");
        assert_eq!(policy(&db.store, was).await.as_ref(), Some(next));
    }
    assert_eq!(db.count("gtw_audit").await, 3, "one line for each that won");
    db.done().await;
}

async fn a_policy_keeps_its_parts_and_no_old_ones(db: Db) {
    let store = &db.store;
    let all = policies();
    assert!(
        all.len() >= 4,
        "the trace has changed: {} policies",
        all.len()
    );
    assert_eq!(policy(store, 0).await, None);
    done(&store.step(&put_policy(0, &all[0], &[]), &[]).await);
    assert_eq!(policy(store, 0).await.as_ref(), Some(&all[0]));
    assert_eq!(policy(store, all[0].revision).await, None, "nothing newer");

    // One part twice, and one that was not there.
    let twice = &all[2];
    let digests: Vec<&str> = twice.parts.iter().map(|part| &*part.digest).collect();
    assert_eq!(digests[0], digests[1], "the trace has changed");
    done(
        &store
            .step(&put_policy(all[0].revision, twice, &[]), &[])
            .await,
    );
    assert_eq!(policy(store, 0).await.as_ref(), Some(twice));
    assert_eq!(
        db.count("gtw_policy_parts").await,
        2,
        "the part named twice is there once"
    );

    // None of the parts before.
    let other = &all[3];
    assert!(
        other
            .parts
            .iter()
            .all(|part| !digests.contains(&&*part.digest))
    );
    done(
        &store
            .step(&put_policy(twice.revision, other, &[]), &[])
            .await,
    );
    assert_eq!(
        policy(store, twice.revision - 1).await.as_ref(),
        Some(other)
    );
    let parts = i64::try_from(other.parts.len()).expect("a few");
    assert_eq!(
        db.count("gtw_policy_parts").await,
        parts,
        "no old part is kept"
    );
    db.done().await;
}

async fn ends_in_the_same_step(db: Db) {
    let store = &db.store;
    let all = [
        session("ada home", SessionKind::Home, "sid_a", "per_ada"),
        session("ada app", SessionKind::App, "sid_a", "per_ada"),
        session("ada home 2", SessionKind::Home, "sid_a2", "per_ada"),
        session("ben home", SessionKind::Home, "sid_b", "per_ben"),
        session("ben app", SessionKind::App, "sid_b", "per_ben"),
        session("cy home", SessionKind::Home, "sid_c", "per_cy"),
    ];
    for one in &all {
        done(&store.step(&put(one), &[]).await);
    }
    let policies = policies();
    done(&store.step(&put_policy(0, &policies[0], &[]), &[]).await);
    // A policy that is not taken ends nobody.
    stale(
        &store
            .step(&put_policy(0, &policies[1], &["per_ada"]), &[])
            .await,
    );
    assert_eq!(db.count("gtw_sessions").await, 6);

    let ends = ["per_cy", "per_ada", "per_nobody"];
    done(
        &store
            .step(&put_policy(1, &policies[1], &ends), &[line("policy.take")])
            .await,
    );
    for (number, one) in all.iter().enumerate() {
        let there = get(store, one.hash).await.is_some();
        assert_eq!(there, one.person.id == "per_ben", "session {number}");
    }
    db.done().await;
}

async fn refusals_are_counted(db: Db) {
    let store = &db.store;
    assert_eq!(refusals(store).await, None);
    let refusal = |after: u64, at: Millis, path: Option<&str>| StoreOp::PolicyRefused {
        last: Refusal {
            after,
            reason: "signature_wrong".to_owned(),
            path: path.map(str::to_owned),
            at,
        },
    };
    for at in 1..=3 {
        done(
            &store
                .step(&refusal(4, NOW + at, Some("/apps/3/route")), &[])
                .await,
        );
    }
    let expected = Refusals {
        last: Refusal {
            after: 4,
            reason: "signature_wrong".to_owned(),
            path: Some("/apps/3/route".to_owned()),
            at: NOW + 3,
        },
        count: 3,
    };
    assert_eq!(refusals(store).await, Some(expected));
    // After another document was taken, the count begins again.
    done(&store.step(&refusal(5, NOW + 4, None), &[]).await);
    let last = refusals(store).await.expect("one");
    assert_eq!((last.count, last.last.after, last.last.path), (1, 5, None));
    db.done().await;
}

/// A-H67-36: what cannot be written to the audit is not done.
async fn no_step_without_its_audit(db: Db) {
    let store = &db.store;
    let all = policies();
    let home = session("home", SessionKind::Home, "sid_a", "per_ada");
    let code = handoff("the code", NOW + 60_000);
    let code_put = StoreOp::HandoffPut {
        handoff: Box::new(code.clone()),
    };
    done(&store.step(&put(&home), &[]).await);
    done(&store.step(&code_put, &[]).await);
    done(&store.step(&put_policy(0, &all[0], &[]), &[]).await);

    if db.postgres_here() {
        db.sql("ALTER TABLE gtw_audit ADD CONSTRAINT refused CHECK (at < 0) NOT VALID")
            .await;
    } else {
        db.sql("CREATE TRIGGER refused BEFORE INSERT ON gtw_audit BEGIN SELECT RAISE(ABORT, 'refused'); END")
            .await;
    }
    let app = session("app", SessionKind::App, "sid_a", "per_ada");
    let away = |answer: Answered| assert!(matches!(answer, Answered::Away), "{answer:?}");
    away(store.step(&put(&app), &[line("app.open")]).await);
    let end = StoreOp::SessionsEnd {
        who: Who::Person("per_ada".to_owned()),
    };
    away(store.step(&end, &[line("person.remove")]).await);
    away(
        store
            .step(
                &put_policy(1, &all[1], &["per_ada"]),
                &[line("policy.take")],
            )
            .await,
    );
    let take = StoreOp::HandoffTake { hash: code.hash };
    away(store.step(&take, &[line("app.open")]).await);
    let keys = StoreOp::KeysPut {
        was: 0,
        keys: vec![key("k1", KeyState::Signing, NOW)],
    };
    away(store.step(&keys, &[line("key.rotate")]).await);

    assert_eq!(get(store, app.hash).await, None);
    assert_eq!(get(store, home.hash).await, Some(home));
    assert_eq!(policy(store, 0).await.as_ref(), Some(&all[0]));
    assert_eq!(self::keys(store).await, KeyTable::default());
    // Without a line to write, a step goes on as before.
    match store.step(&take, &[]).await {
        Answered::Handoff(Some(handoff)) => assert_eq!(*handoff, code),
        other => panic!("{other:?}"),
    }
    db.done().await;
}

async fn the_sweep_takes_what_has_ended(db: Db) {
    let store = &db.store;
    let mut ended = session("ended", SessionKind::Home, "sid_a", "per_ada");
    ended.ends_at = NOW - 1;
    let mut ends_now = session("ends now", SessionKind::Home, "sid_b", "per_ada");
    ends_now.ends_at = NOW;
    let mut later = session("later", SessionKind::Home, "sid_c", "per_ada");
    later.ends_at = NOW + 1;
    for one in [&ended, &ends_now, &later] {
        done(&store.step(&put(one), &[]).await);
    }
    for code in [handoff("old code", NOW - 1), handoff("new code", NOW + 1)] {
        let put = StoreOp::HandoffPut {
            handoff: Box::new(code),
        };
        done(&store.step(&put, &[]).await);
    }
    assert_eq!(store.sweep(NOW).await.expect("a sweep"), 3);
    assert_eq!(get(store, later.hash).await, Some(later));
    assert_eq!(db.count("gtw_sessions").await, 1);
    assert_eq!(db.count("gtw_once").await, 1);
    assert_eq!(store.sweep(NOW).await.expect("a sweep"), 0);
    db.done().await;
}

async fn a_new_start_finds_everything(db: Db) {
    let all = policies();
    let home = session("home", SessionKind::Home, "sid_a", "per_ada");
    let table = vec![key("k1", KeyState::Signing, NOW)];
    done(&db.store.step(&put(&home), &[line("session.sign_in")]).await);
    let put_keys = StoreOp::KeysPut {
        was: 0,
        keys: table.clone(),
    };
    done(&db.store.step(&put_keys, &[]).await);
    done(&db.store.step(&put_policy(0, &all[0], &[]), &[]).await);
    db.store.close().await;

    let again = db.again().await;
    assert_eq!(get(&again, home.hash).await, Some(home));
    let expected = KeyTable {
        revision: 1,
        keys: table,
    };
    assert_eq!(keys(&again).await, expected);
    assert_eq!(policy(&again, 0).await.as_ref(), Some(&all[0]));
    again.close().await;
    // A third start, while nothing changed in between.
    let third = db.again().await;
    assert_eq!(policy(&third, 0).await.as_ref(), Some(&all[0]));
    third.close().await;
    db.done().await;
}

/// Decision 18: the release before goes on working when a newer one has added tables.
async fn an_unknown_newer_migration_is_no_reason_to_stop(db: Db) {
    let checksum = if db.postgres_here() {
        "'\\x00'::bytea"
    } else {
        "x'00'"
    };
    db.sql(&format!(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (99991231000000, 'a newer release', TRUE, {checksum}, 1)"
    ))
    .await;
    db.store.close().await;
    let again = db.again().await;
    let home = session("home", SessionKind::Home, "sid_a", "per_ada");
    done(&again.step(&put(&home), &[line("session.sign_in")]).await);
    assert_eq!(get(&again, home.hash).await, Some(home));
    again.close().await;
    db.done().await;
}

/// A store that took longer than the limit would show here first: every test above waits for it.
#[tokio::test]
async fn a_closed_store_is_away_at_once() {
    let db = Db::sqlite().await;
    db.store.close().await;
    let began = Instant::now();
    let answer = db.store.step(&StoreOp::KeysGet, &[]).await;
    assert!(matches!(answer, Answered::Away), "{answer:?}");
    assert!(began.elapsed() < Duration::from_secs(1));
    db.done().await;
}

// ---- sealed values, and a store that is in the way -----------------------------------------------------

fn key_file(lines: &[(&str, u8)]) -> String {
    let line =
        |&(name, byte): &(&str, u8)| format!("{name} {}\n", URL_SAFE_NO_PAD.encode([byte; 32]));
    lines.iter().map(line).collect()
}

fn public_of(key: &Key) -> Es256PublicKey {
    let jwk = serde_json::json!({ "kty": "EC", "crv": "P-256", "x": key.x, "y": key.y });
    Es256PublicKey::from_jwk(&jwk).expect("a public key")
}

fn made_key(vault: &Vault, since: Millis, state: KeyState) -> Key {
    let (x, y, sealed) = vault.make_key().expect("a new key");
    let mut key = Key {
        id: String::new(),
        x,
        y,
        sealed,
        state,
        since,
    };
    key.id = public_of(&key).thumbprint();
    key
}

/// A-H67-37: after a new sealing key every value is sealed with it, and the old line of the file can go.
/// Another copy changes the keys while they are sealed again (PostgreSQL, where a reader does not wait for a
/// writer): nothing is written, and the error says to run it again, not that a row is damaged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keys_changed_while_sealing_again_say_so() {
    let Some(db) = Db::postgres().await else {
        return;
    };
    let old = Vault::read("gtw_1", &key_file(&[("k1", 1)])).expect("a file of keys");
    let put = StoreOp::KeysPut {
        was: 0,
        keys: vec![made_key(&old, NOW, KeyState::Signing)],
    };
    done(&db.store.step(&put, &[]).await);
    let At::Schema { address, schema } = &db.at else {
        panic!("PostgreSQL")
    };
    let mut other = common::postgres_connection(address, schema).await;
    sqlx::query("BEGIN")
        .execute(&mut other)
        .await
        .expect(common::SQL);
    let bump = "UPDATE gtw_meta SET number = number + 1 WHERE name = 'keys'";
    sqlx::query(bump)
        .execute(&mut other)
        .await
        .expect(common::SQL);

    let store = db.store.clone();
    let both = Vault::read("gtw_1", &key_file(&[("k2", 2), ("k1", 1)])).expect("a file of keys");
    let pending = tokio::spawn(async move { store.seal_again(&both).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    sqlx::query("COMMIT")
        .execute(&mut other)
        .await
        .expect(common::SQL);
    let answer = pending.await.expect("the task");
    assert!(matches!(answer, Err(StoreError::Changed)), "{answer:?}");
    assert_eq!(keys(&db.store).await.revision, 2, "only the other change");

    let both = Vault::read("gtw_1", &key_file(&[("k2", 2), ("k1", 1)])).expect("a file of keys");
    assert_eq!(db.store.seal_again(&both).await.expect("run again"), 1);
    db.done().await;
}

async fn a_new_sealing_key_takes_over(db: Db) {
    let store = &db.store;
    let old = Vault::read("gtw_1", &key_file(&[("k1", 1)])).expect("a file of keys");
    let made = vec![
        made_key(&old, NOW, KeyState::Signing),
        made_key(&old, NOW + 1, KeyState::Published),
    ];
    let put = StoreOp::KeysPut {
        was: 0,
        keys: made.clone(),
    };
    done(&store.step(&put, &[]).await);
    let both = Vault::read("gtw_1", &key_file(&[("k2", 2), ("k1", 1)])).expect("a file of keys");
    assert_eq!(store.seal_again(&both).await.expect("sealed again"), 2);
    assert_eq!(store.seal_again(&both).await.expect("nothing to do"), 0);
    let table = keys(store).await;
    assert_eq!(table.revision, 2, "sealing again is a change of the table");
    // A copy of the program that still has the table of before cannot write the old sealed values back.
    let back = StoreOp::KeysPut {
        was: 1,
        keys: made.clone(),
    };
    stale(&store.step(&back, &[]).await);

    let new = Vault::read("gtw_1", &key_file(&[("k2", 2)])).expect("a file of keys");
    assert_eq!(table.keys.len(), 2);
    for (key, before) in table.keys.iter().zip(&made) {
        assert_eq!(
            (&key.id, &key.x, key.state),
            (&before.id, &before.x, before.state)
        );
        assert_ne!(key.sealed, before.sealed);
        let signer = new.signer(key).expect("it opens without the old key");
        let signature = signer.sign(b"a text").expect("a signature");
        assert!(public_of(key).verifies(b"a text", &signature));
        assert!(
            old.signer(key).is_err(),
            "the old key alone opens nothing any more"
        );
    }
    db.done().await;
}

/// A-H67-37: the private part of a signing key is in no table, in no form.
async fn no_private_key_in_the_store(db: Db) {
    use std::fmt::Write as _;
    let vault = Vault::read("gtw_1", &key_file(&[("k1", 1)])).expect("a file of keys");
    let key = made_key(&vault, NOW, KeyState::Signing);
    let put = StoreOp::KeysPut {
        was: 0,
        keys: vec![key.clone()],
    };
    done(&db.store.step(&put, &[line("key.rotate")]).await);
    let sealed = std::str::from_utf8(&key.sealed).expect("text");
    let document = vault
        .open(&format!("keys/{}", key.id), sealed)
        .expect("it opens");
    // PKCS #8 of P-256: the private scalar follows `02 01 01 04 20`.
    let at = document
        .windows(5)
        .position(|five| five == [2, 1, 1, 4, 32]);
    let at = at.expect("a private key of P-256") + 5;
    let scalar = document.get(at..at + 32).expect("32 bytes");
    db.store.close().await;
    let everything = db.everything().await;
    let id = key.id.as_bytes();
    let there = everything.windows(id.len()).any(|here| here == id);
    assert!(there, "the key itself is in what was read");
    for secret in [scalar, &document[..]] {
        let hex = secret.iter().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        for form in [
            secret.to_vec(),
            hex.clone().into_bytes(),
            hex.to_uppercase().into_bytes(),
            STANDARD.encode(secret).into_bytes(),
            URL_SAFE_NO_PAD.encode(secret).into_bytes(),
        ] {
            let found = everything
                .windows(form.len())
                .any(|here| here == form.as_slice());
            assert!(!found, "a form of the private key is in the store");
        }
    }
    db.done().await;
}

/// A-H67-38: a store that is locked answers `Away` within the limit of a step, and works again afterwards.
async fn a_locked_store_is_away_within_the_limit(db: Db) {
    let store = &db.store;
    let home = session("home", SessionKind::Home, "sid_a", "per_ada");
    done(&store.step(&put(&home), &[]).await);
    let held = db.hold().await;

    let began = Instant::now();
    let app = session("app", SessionKind::App, "sid_a", "per_ada");
    let (open, lines) = (put(&app), [line("app.open")]);
    let answer = store.step(&open, &lines);
    let answer = tokio::time::timeout(Duration::from_secs(10), answer).await;
    let answer = answer.expect("an answer, and not a wait without end");
    assert!(matches!(answer, Answered::Away), "{answer:?}");
    let took = began.elapsed();
    assert!(took < Duration::from_millis(6_500), "{took:?}");
    if db.postgres_here() {
        // A table that is locked holds up the questions too.
        let began = Instant::now();
        let answer = store.step(&StoreOp::KeysGet, &[]).await;
        assert!(matches!(answer, Answered::Away), "{answer:?}");
        assert!(began.elapsed() < Duration::from_millis(6_500));
    } else {
        // A writer holds up writers only.
        assert_eq!(get(store, home.hash).await, Some(home.clone()));
    }

    held.release().await;
    let mut answer = Answered::Away;
    for _ in 0..3 {
        answer = store.step(&put(&app), &[line("app.open")]).await;
        if !matches!(answer, Answered::Away) {
            break;
        }
    }
    done(&answer);
    assert_eq!(get(store, app.hash).await, Some(app));
    db.done().await;
}

/// A-H67-38: a database that stops answering in the middle. Between the store and PostgreSQL stands a
/// connection of this test that can hold back every byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_store_is_away_within_the_limit() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let Ok(address) = std::env::var("DATABASE_URL") else {
        assert!(
            std::env::var("EVER_ALLOW_NO_DB").is_ok(),
            "DATABASE_URL is not set"
        );
        return;
    };
    let options = sqlx::postgres::PgConnectOptions::from_str(&address).expect("DATABASE_URL");
    let target = format!("{}:{}", options.get_host(), options.get_port());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let port = listener.local_addr().expect("a port").port();
    let stalled = Arc::new(AtomicBool::new(false));

    let held = Arc::clone(&stalled);
    let between = tokio::spawn(async move {
        while let Ok((inside, _)) = listener.accept().await {
            let Ok(outside) = tokio::net::TcpStream::connect(&target).await else {
                continue;
            };
            let (from_in, to_in) = inside.into_split();
            let (from_out, to_out) = outside.into_split();
            tokio::spawn(pump(from_in, to_out, Arc::clone(&held)));
            tokio::spawn(pump(from_out, to_in, Arc::clone(&held)));
        }
    });

    // The same address, through the test.
    let (user, rest) = address.split_once('@').expect("an address with a user");
    let path = rest.find('/').map_or("", |at| &rest[at..]);
    let through = format!("{user}@127.0.0.1:{port}{path}");
    let schema = format!("gtw_{}", fresh());
    let store = Store::postgres(&through, &schema)
        .await
        .expect("the store opens");
    let home = session("home", SessionKind::Home, "sid_a", "per_ada");
    done(&store.step(&put(&home), &[]).await);

    stalled.store(true, Ordering::SeqCst);
    let began = Instant::now();
    let look = StoreOp::SessionGet { hash: home.hash };
    let answer = store.step(&look, &[]);
    let answer = tokio::time::timeout(Duration::from_secs(10), answer).await;
    let answer = answer.expect("an answer, and not a wait without end");
    assert!(matches!(answer, Answered::Away), "{answer:?}");
    let took = began.elapsed();
    assert!(took < Duration::from_millis(6_500), "{took:?}");

    stalled.store(false, Ordering::SeqCst);
    let mut found = None;
    for _ in 0..3 {
        if let Answered::Session(session) = store
            .step(&StoreOp::SessionGet { hash: home.hash }, &[])
            .await
        {
            found = session.map(|session| *session);
            break;
        }
    }
    assert_eq!(found, Some(home));

    // The database stops answering in the middle of a step, after its connection was had: only the limit
    // of the step itself ends the wait then.
    let app = session("app", SessionKind::App, "sid_a", "per_ada");
    let (open, lines) = (put(&app), vec![line("app.open"); 4_000]);
    let other = store.clone();
    let pending = tokio::spawn(async move { other.step(&open, &lines).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !pending.is_finished(),
        "the step was over too soon to be held up"
    );
    stalled.store(true, Ordering::SeqCst);
    let began = Instant::now();
    let answer = tokio::time::timeout(Duration::from_secs(10), pending).await;
    let answer = answer.expect("an answer, and not a wait without end");
    let answer = answer.expect("the step");
    assert!(matches!(answer, Answered::Away), "{answer:?}");
    let took = began.elapsed();
    assert!(took < Duration::from_millis(6_500), "{took:?}");
    stalled.store(false, Ordering::SeqCst);
    let mut written = None;
    for _ in 0..3 {
        if let Answered::Session(session) = store
            .step(&StoreOp::SessionGet { hash: app.hash }, &[])
            .await
        {
            written = Some(session.is_some());
            break;
        }
    }
    assert_eq!(
        written,
        Some(false),
        "a step that was not answered was not done"
    );

    store.close().await;
    between.abort();
    let db = Db {
        store,
        at: At::Schema { address, schema },
    };
    db.done().await;
}

/// Passes bytes on, and holds them back while `stalled`.
async fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    stalled: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut buffer = vec![0_u8; 16_384];
    while let Ok(read) = from.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        while stalled.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if to.write_all(&buffer[..read]).await.is_err() {
            break;
        }
    }
}
