//! A shell in memory: a store, a clock, a browser, a small policy. Everything that happens is written
//! down, so the same scenes can be compared between a native build and one for WebAssembly.
//!
//! Most scenes use a table as policy, which is easier to change. The scenes of `documents.rs` use the real
//! document.
#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test and the example use a part of it"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "this is a test"
)]

pub mod documents;
pub mod local;
pub mod scenes;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ever_one_app_gateway_core::{
    AnswerRules, Answered, App, Core, Decision, Entry, Event, Fields, Forward, Handoff, Hash, Head,
    KeptPolicy, KeyTable, Lifetimes, Millis, Need, Open, Part, Peer, Person, Place, Policy,
    Profile, PublicRoute, Reach, Refusals, Reply, Rights, Session, SessionKind, Settings, Step,
    StoreOp, Trouble, Upstream, Who,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const HOME: &str = "apps.example.com";
pub const NOTES: &str = "notes.example.com";
pub const WIKI: &str = "wiki.example.com";
/// When every scene begins: 2026-12-19, 08:00 UTC.
pub const START: Millis = 1_797_667_200_000;
pub const MINUTE: Millis = 60_000;
pub const DAY: Millis = 86_400_000;

/// A policy as a table.
#[derive(Clone, Default)]
pub struct Rules {
    pub apps: Vec<App>,
    /// App, person, roles.
    pub grants: Vec<(&'static str, &'static str, Vec<&'static str>)>,
    /// When the role `admin` of every grant ends.
    pub admin_until: Option<Millis>,
    /// App, and the name that a source has for a group whose people are `user` there.
    pub claims: Vec<(&'static str, &'static str)>,
    /// App, the host of another app that may call it, and until when.
    pub peers: Vec<(&'static str, &'static str, Millis)>,
    pub admins: BTreeSet<&'static str>,
    /// Apps with `adminsMayOpen: false`.
    pub closed_to_admins: BTreeSet<&'static str>,
    pub removed: BTreeSet<&'static str>,
    /// `failClosed`, and the document is too old.
    pub closed: bool,
    /// App, and until when only reads pass.
    pub read_only: BTreeMap<&'static str, Millis>,
    /// Who may enter a public app, but with no role, although they are active.
    pub visitors: BTreeSet<&'static str>,
    pub moved: BTreeMap<&'static str, &'static str>,
    pub gone: BTreeSet<&'static str>,
}

impl Policy for Rules {
    fn place(&self, host: &str, _: Millis) -> Place {
        if let Some(app) = self.apps.iter().find(|app| app.host == host) {
            return Place::App(Arc::new(app.clone()));
        }
        if let Some(to) = self.moved.get(host) {
            return Place::Moved {
                host: (*to).to_owned(),
            };
        }
        if self.gone.contains(host) {
            Place::Gone
        } else {
            Place::Nowhere
        }
    }

    fn is_open(&self, _: Millis) -> bool {
        !self.closed
    }

    fn is_read_only(&self, app: &App, now: Millis) -> bool {
        let until = self.read_only.get(app.id.as_str());
        until.is_some_and(|until| now < *until)
    }

    fn lifetimes(&self) -> Lifetimes {
        Lifetimes::default()
    }

    fn is_active(&self, person: &str) -> bool {
        !self.removed.contains(person)
    }

    fn is_admin(&self, person: &str) -> bool {
        self.admins.contains(person)
    }

    /// The rules of S2 section 5, as far as the scenes need them: an administrator is `admin` in every app
    /// that does not say otherwise.
    fn rights(&self, app: &App, person: &Person, now: Millis) -> Option<Rights> {
        // As the shared policy crate answers: who is not active is like somebody who did not sign in.
        if !self.is_active(&person.id) || self.visitors.contains(person.id.as_str()) {
            return app.everybody.then(|| Rights {
                roles: Vec::new(),
                admin_by_group: false,
            });
        }
        let of = |(a, p, _): &&(&str, &str, Vec<&str>)| *a == app.id && *p == person.id;
        let grant = self.grants.iter().find(of);
        let mut roles: Vec<String> = grant
            .iter()
            .flat_map(|grant| &grant.2)
            .map(|role| (*role).to_owned())
            .collect();
        if self.admin_until.is_some_and(|until| now >= until) {
            roles.retain(|role| role != "admin");
        }
        let stated = |(a, name): &(&str, &str)| {
            *a == app.id && person.stated_groups.iter().any(|group| group == name)
        };
        let stated = self.claims.iter().any(stated);
        if stated && roles.is_empty() {
            roles.push("user".into());
        }
        let by_group =
            self.is_admin(&person.id) && !self.closed_to_admins.contains(app.id.as_str());
        let admin_by_group = by_group && !roles.iter().any(|role| role == "admin");
        if admin_by_group {
            roles.extend(["admin".into(), "user".into()]);
            roles.sort_unstable();
            roles.dedup();
        }
        if app.everybody && roles.is_empty() {
            roles.push("user".into());
        }
        (grant.is_some() || stated || by_group || app.everybody).then_some(Rights {
            roles,
            admin_by_group,
        })
    }

    fn peer(&self, app: &App, host: &str, now: Millis) -> Option<bool> {
        self.apps.iter().find(|other| other.host == host)?;
        let may = |(id, peer, until): &(&str, &str, Millis)| {
            *id == app.id && *peer == host && now < *until
        };
        Some(self.peers.iter().any(may))
    }

    fn has_peer(&self, app: &App, now: Millis) -> bool {
        self.peers
            .iter()
            .any(|(id, _, until)| *id == app.id && now < *until)
    }
}

/// Where an app of these tests is.
pub fn inner(id: &str) -> String {
    format!("{}.inner.test", id.trim_start_matches("app_"))
}

/// Two apps and three people: Ada may open both, Ben only the notes, Cem neither. Ada is an administrator,
/// which opens neither app by itself.
pub fn rules() -> Rules {
    let app = |id: &str, host: &str| App {
        id: id.into(),
        environment: "production".into(),
        host: host.into(),
        to: Upstream::Inner(inner(id)),
        public_routes: vec![
            PublicRoute {
                path: "/share/*".into(),
                ..PublicRoute::default()
            },
            PublicRoute {
                path: "/hooks".into(),
                methods: Some(vec!["POST".into()]),
                token_only: true,
            },
            PublicRoute {
                path: "/comments".into(),
                methods: Some(vec!["GET".into(), "POST".into()]),
                token_only: false,
            },
        ],
        closed_paths: vec!["/events".into()],
        ..App::default()
    };
    Rules {
        apps: vec![app("app_notes", NOTES), app("app_wiki", WIKI)],
        grants: vec![
            ("app_notes", "per_ada", vec!["admin", "user"]),
            ("app_wiki", "per_ada", vec!["user"]),
            ("app_notes", "per_ben", vec!["editor", "user"]),
        ],
        admins: BTreeSet::from(["per_ada"]),
        closed_to_admins: BTreeSet::from(["app_notes", "app_wiki"]),
        ..Rules::default()
    }
}

pub fn person(id: &str) -> Person {
    let name = id.trim_start_matches("per_");
    Person {
        id: id.into(),
        source: "src_1".into(),
        email: Some(format!("{name}@example.com")),
        email_verified: true,
        name: Some(name.to_uppercase()),
        picture: None,
        stated_groups: Vec::new(),
    }
}

/// A request in the making.
#[derive(Clone)]
pub struct Ask(pub Head);

impl Ask {
    /// `GET` of an address such as `https://notes.example.com/a?b`, by a program.
    pub fn get(address: &str) -> Self {
        Self::new("GET", address)
    }

    pub fn post(address: &str) -> Self {
        Self::new("POST", address)
    }

    pub fn new(method: &str, address: &str) -> Self {
        let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
        let (host, target) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let target = if target.is_empty() { "/" } else { target };
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path, Some(query.to_owned())),
            None => (target, None),
        };
        Self(Head {
            method: method.into(),
            host: host.into(),
            path: path.into(),
            query,
            fields: Vec::new(),
            peer: Peer::Address("203.0.113.7".into()),
        })
    }

    pub fn with(mut self, name: &str, value: &str) -> Self {
        self.0.fields.push((name.into(), value.into()));
        self
    }

    /// As a browser opens an address in a tab.
    pub fn page(self) -> Self {
        self.with("Accept", "text/html,*/*;q=0.8")
            .with("Sec-Fetch-Mode", "navigate")
            .with("Sec-Fetch-Dest", "document")
    }

    /// As a page of this origin sends it.
    pub fn from(self, origin: &str) -> Self {
        self.with("Origin", origin)
    }

    pub fn socket(self) -> Self {
        self.with("Connection", "Upgrade")
            .with("Upgrade", "websocket")
    }

    pub fn peer(mut self, peer: Peer) -> Self {
        self.0.peer = peer;
        self
    }
}

/// What the store holds.
#[derive(Default)]
pub struct Store {
    pub sessions: BTreeMap<Hash, Session>,
    pub handoffs: BTreeMap<Hash, Handoff>,
    pub keys: KeyTable,
    pub policy: Option<KeptPolicy>,
    pub refusals: Option<Refusals>,
    pub audit: Vec<String>,
    /// Nothing answers.
    pub away: bool,
    /// What another copy of the program writes just before the next policy of this one.
    pub meanwhile: Option<KeptPolicy>,
    /// What another copy of the program writes just before the next key table of this one.
    pub keys_meanwhile: Option<KeyTable>,
}

/// Signs, and makes keys: a stand-in here, the real thing in the tests of the token.
pub trait Signer {
    fn make(&mut self) -> (String, String, Vec<u8>);
    fn sign(&self, key: &str, text: &str) -> Vec<u8>;
}

/// Not a signature: enough to see which key was asked for which text.
#[derive(Default)]
pub struct Stamp(u8);

impl Signer for Stamp {
    fn make(&mut self) -> (String, String, Vec<u8>) {
        self.0 += 1;
        (format!("x{}", self.0), format!("y{}", self.0), vec![self.0])
    }

    fn sign(&self, key: &str, text: &str) -> Vec<u8> {
        let half = Sha256::digest(format!("{key}.{text}"));
        [half, half].concat()
    }
}

pub struct World {
    pub core: Core,
    pub now: Millis,
    pub store: Store,
    /// The browser's cookies: host, name, value.
    pub jar: BTreeMap<(String, String), String>,
    pub signer: Box<dyn Signer>,
    /// The most rounds any event took.
    pub most_rounds: u8,
    /// What a page of the gateway is sent.
    pub body: Vec<u8>,
    /// The parts of documents that can be had.
    pub parts: Vec<Part>,
    rules: Rules,
    random: u8,
    record: Vec<String>,
}

pub fn settings() -> Settings {
    Settings {
        gateway: "gtw_1".into(),
        workspace: "wks_1".into(),
        pin: documents::pin("1", "cp_one"),
        home: HOME.into(),
        profile: Profile::Web,
        entry: Entry::default(),
        reach: Reach::Edge,
    }
}

impl World {
    pub fn new() -> Self {
        Self::with(settings(), Box::new(Stamp::default()))
    }

    /// A gateway as it is after its start: with a policy, and with its first key.
    pub fn with(settings: Settings, signer: Box<dyn Signer>) -> Self {
        let mut world = Self {
            core: Core::new(settings),
            now: START,
            store: Store::default(),
            jar: BTreeMap::new(),
            signer,
            most_rounds: 0,
            body: Vec::new(),
            parts: Vec::new(),
            rules: rules(),
            random: 0,
            record: Vec::new(),
        };
        world.change(|_| {});
        world.event(Event::Timer);
        // The line about the first key is in the record; a scene counts from here.
        let first = std::mem::take(&mut world.store.audit);
        let key = &world.store.keys.keys[0].id;
        assert_eq!(first, [format!("gateway key.change {key}")]);
        world
    }

    /// The program starts again, perhaps with other settings. Only the store is still there.
    pub fn restart(&mut self, settings: Settings) {
        self.core = Core::new(settings);
        self.core.set_policy(Some(Arc::new(self.rules.clone())));
    }

    /// The same without the table of these tests: the policy can only come from a document.
    pub fn start_again(&mut self) {
        self.core = Core::new(settings());
    }

    /// A second copy of the program over the same store.
    pub fn swap(&mut self, other: &mut Core) {
        std::mem::swap(&mut self.core, other);
    }

    /// A new policy takes effect.
    pub fn change(&mut self, change: impl FnOnce(&mut Rules)) {
        change(&mut self.rules);
        self.core.set_policy(Some(Arc::new(self.rules.clone())));
    }

    pub fn record(&self) -> String {
        let mut text = self.record.join("\n");
        text.push('\n');
        text
    }

    pub fn event(&mut self, event: Event) -> Decision {
        self.random = self.random.wrapping_add(1);
        self.record
            .push(json!({ "event": event, "at": self.now }).to_string());
        let (mut flow, mut step) = self.core.start(event, self.now, [self.random; 64]);
        let mut rounds = 0;
        loop {
            let needs = match step {
                Step::Done(decision) => {
                    self.record
                        .push(json!({ "decision": decision }).to_string());
                    self.most_rounds = self.most_rounds.max(rounds);
                    return *decision;
                }
                Step::Need(needs) => needs,
            };
            self.record.push(json!({ "needs": needs }).to_string());
            let answers: Vec<Answered> = needs.iter().map(|need| self.answer(need)).collect();
            for answer in &answers {
                self.record
                    .push(json!({ "told": told(answer) }).to_string());
            }
            rounds += 1;
            assert!(rounds <= 9, "the core asks without end");
            step = self.core.resume(&mut flow, answers);
        }
    }

    pub fn answer(&mut self, need: &Need) -> Answered {
        match need {
            Need::Store { .. } if self.store.away => Answered::Away,
            Need::Store { op, audit } => {
                let answer = self.store.step(op);
                let written = !matches!(answer, Answered::Stale);
                for line in audit.iter().filter(|_| written) {
                    let mut text = format!("{} {}", line.who, line.action);
                    if line.admin_by_group {
                        text += " as admin by group";
                    }
                    for more in [&line.target, &line.change].into_iter().flatten() {
                        text = format!("{text} {more}");
                    }
                    self.store.audit.push(text);
                }
                answer
            }
            Need::Sign { key, text } => Answered::Signature(self.signer.sign(key, text)),
            Need::MakeKey => {
                let (x, y, sealed) = self.signer.make();
                Answered::Key { x, y, sealed }
            }
            Need::Verify {
                key,
                signature,
                text,
            } => Answered::Verified(signature.0 == documents::seal(key, &text.0)),
            Need::Parts { digests } => {
                let wanted = self.parts.iter();
                let wanted = wanted.filter(|part| digests.contains(&part.digest));
                Answered::Parts(wanted.cloned().collect())
            }
            Need::Body { limit } => {
                let body = self.body.clone();
                Answered::Body((body.len() <= *limit).then_some(body))
            }
        }
    }

    /// Without a line in the record.
    pub fn quiet(&mut self, ask: Ask) -> Decision {
        let decision = self.send(ask);
        self.record.clear();
        decision
    }

    pub fn send(&mut self, ask: Ask) -> Decision {
        self.event(Event::Request(ask.0))
    }

    /// The gateway must answer this itself.
    pub fn reply(&mut self, ask: Ask) -> Reply {
        match self.send(ask) {
            Decision::Answer(reply) => reply,
            other => panic!("the gateway should answer itself: {other:?}"),
        }
    }

    /// The status and the code of a refusal.
    pub fn refusal(&mut self, ask: Ask) -> (u16, String) {
        code_of(&self.reply(ask))
    }

    /// The app must get this.
    pub fn passes(&mut self, ask: Ask) -> Forward {
        match self.send(ask) {
            Decision::Forward(forward) | Decision::Upgrade(forward) => forward,
            other => panic!("the app should get this: {other:?}"),
        }
    }

    /// What the browser gets of an app's answer.
    pub fn answered(&mut self, rules: &AnswerRules, said: &Fields) -> Fields {
        let answer = self.core.answer(rules, said);
        self.record
            .push(json!({ "app": said, "browser": answer }).to_string());
        answer
    }

    /// What the browser gets when there is none.
    pub fn trouble(&mut self, rules: &AnswerRules, what: Trouble) -> Reply {
        let reply = self.core.trouble(rules, what);
        self.record
            .push(json!({ "trouble": what, "browser": reply }).to_string());
        reply
    }

    pub fn still_open(&mut self, open: &Open) -> Decision {
        self.event(Event::StillOpen(open.clone()))
    }

    /// A person is signed in at the home, as if a source had recognised them. The browser gets the
    /// cookie.
    pub fn signed_in_at_home(&mut self, id: &str) {
        let value = format!("home-{id}");
        self.put_session(SessionKind::Home, HOME, id, &value);
        self.jar
            .insert((HOME.into(), "__Host-ever_home".into()), value);
    }

    /// The form token of the browser's session at a host, as its sign-out page shows it.
    pub fn form_token(&mut self, host: &str) -> String {
        let ask = Ask::get(&format!("https://{host}/.ever/sign-out"));
        let page = self.reply(self.in_browser(ask.page())).body;
        let (_, rest) = page.split_once("name=\"token\" value=\"").unwrap();
        rest.split_once('"').unwrap().0.to_owned()
    }

    /// A session at an app, without the way through the home. Returns the request with its cookie.
    pub fn as_person(&mut self, id: &str, ask: Ask) -> Ask {
        let host = ask.0.host.clone();
        let value = format!("{host}-{id}");
        self.put_session(SessionKind::App, &host, id, &value);
        ask.with("Cookie", &format!("__Host-ever_app={value}"))
    }

    fn put_session(&mut self, kind: SessionKind, host: &str, id: &str, value: &str) {
        let hash = session_hash(value);
        let now = self.now;
        self.store.sessions.entry(hash).or_insert(Session {
            hash,
            kind,
            sid: format!("ses_{id}"),
            host: host.into(),
            person: person(id),
            signed_in_at: now,
            seen_at: now,
            ends_at: now + 7 * DAY,
        });
    }

    /// Opens an address in the browser's tab: with its cookies, and through every redirect. Returns the
    /// addresses it went through and where it ended.
    pub fn browse(&mut self, address: &str) -> (Vec<String>, Decision) {
        let mut at = address.to_owned();
        let mut way = vec![at.clone()];
        for _ in 0..10 {
            let ask = self.in_browser(Ask::get(&at).page());
            let host = ask.0.host.clone();
            let decision = self.send(ask);
            let Decision::Answer(reply) = &decision else {
                return (way, decision);
            };
            self.keep_cookies(&host, reply);
            let Some(to) = field(&reply.fields, "Location") else {
                return (way, decision);
            };
            at = if to.starts_with('/') {
                format!("https://{host}{to}")
            } else {
                to
            };
            way.push(at.clone());
        }
        panic!("redirects without end: {way:?}");
    }

    /// Adds the browser's cookies for the host of `ask`.
    pub fn in_browser(&self, ask: Ask) -> Ask {
        let host = &ask.0.host;
        let cookies: Vec<String> = self
            .jar
            .iter()
            .filter(|((at, _), _)| at == host)
            .map(|((_, name), value)| format!("{name}={value}"))
            .collect();
        if cookies.is_empty() {
            ask
        } else {
            ask.with("Cookie", &cookies.join("; "))
        }
    }

    pub fn keep_cookies(&mut self, host: &str, reply: &Reply) {
        for (name, value) in &reply.fields {
            if name != "Set-Cookie" {
                continue;
            }
            let text = value.text().unwrap();
            let (pair, attributes) = text.split_once("; ").unwrap();
            let (name, value) = pair.split_once('=').unwrap();
            let at = (host.to_owned(), name.to_owned());
            if attributes.contains("Max-Age=0;") {
                self.jar.remove(&at);
            } else {
                self.jar.insert(at, value.to_owned());
            }
        }
    }
}

impl Store {
    fn step(&mut self, op: &StoreOp) -> Answered {
        match op {
            StoreOp::SessionGet { hash } => {
                // Ended ones too: to judge that is the core's part.
                Answered::Session(self.sessions.get(hash).cloned().map(Box::new))
            }
            StoreOp::SessionPut { session, replaces } => {
                let home = |s: &Session| s.kind == SessionKind::Home && s.sid == session.sid;
                if session.kind == SessionKind::App && !self.sessions.values().any(home) {
                    return Answered::Stale;
                }
                if let Some(old) = replaces {
                    self.sessions.remove(old);
                }
                self.sessions.insert(session.hash, (**session).clone());
                Answered::Done
            }
            StoreOp::SessionSeen { hash, at, ends_at } => {
                let Some(session) = self.sessions.get_mut(hash) else {
                    return Answered::Stale;
                };
                (session.seen_at, session.ends_at) = (*at, *ends_at);
                Answered::Done
            }
            StoreOp::SessionsEnd { who } => {
                self.sessions.retain(|_, session| match who {
                    Who::One(hash) => session.hash != *hash,
                    Who::SignIn(sid) => session.sid != *sid,
                    Who::Person(id) => session.person.id != *id,
                });
                Answered::Done
            }
            StoreOp::HandoffPut { handoff } => {
                self.handoffs.insert(handoff.hash, (**handoff).clone());
                Answered::Done
            }
            StoreOp::RecoveryNotices => Answered::RecoveryNotices(Vec::new()),
            StoreOp::RecoveryLookup { .. } => Answered::Recovery(None),
            StoreOp::RecoveryUse { .. }
            | StoreOp::FirstClaim { .. }
            | StoreOp::LocalAdmin { .. }
            | StoreOp::ProbeUse { .. } => Answered::Stale,
            StoreOp::ProbeAudit => Answered::Done,
            StoreOp::HandoffTake { hash } => {
                Answered::Handoff(self.handoffs.remove(hash).map(Box::new))
            }
            StoreOp::KeysGet => Answered::Keys(self.keys.clone()),
            StoreOp::KeysPut { was, keys } => {
                if let Some(other) = self.keys_meanwhile.take() {
                    self.keys = other;
                }
                if self.keys.revision != *was {
                    return Answered::Stale;
                }
                self.keys = KeyTable {
                    revision: was + 1,
                    keys: keys.clone(),
                };
                Answered::Done
            }
            StoreOp::PolicyGet { newer_than } => {
                let kept = self.policy.clone();
                let newer = kept.filter(|kept| kept.revision > *newer_than);
                Answered::Policy(newer.map(Box::new))
            }
            StoreOp::PolicyPut { was, policy, ends } => {
                if let Some(other) = self.meanwhile.take() {
                    self.policy = Some(other);
                }
                if self.policy.as_ref().map_or(0, |kept| kept.revision) != *was {
                    return Answered::Stale;
                }
                self.policy = Some((**policy).clone());
                let sessions = &mut self.sessions;
                sessions.retain(|_, session| !ends.contains(&session.person.id));
                Answered::Done
            }
            StoreOp::PolicyRefused { last } => {
                let before = self.refusals.take();
                let before = before.filter(|one| one.last.after == last.after);
                self.refusals = Some(Refusals {
                    last: last.clone(),
                    count: before.map_or(0, |one| one.count) + 1,
                });
                Answered::Done
            }
            StoreOp::PolicyRefusals => Answered::Refusals(self.refusals.clone()),
        }
    }
}

/// The hash under which the gateway of these tests keeps a session. Written out, so a change of the
/// form shows here: it would sign everybody out.
pub fn session_hash(value: &str) -> Hash {
    let mut hasher = Sha256::new();
    for part in ["session", "gtw_1", value] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    Hash(hasher.finalize().into())
}

/// The value of a field that stands there once.
pub fn field(fields: &Fields, name: &str) -> Option<String> {
    let mut found = fields.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name));
    let (_, value) = found.next()?;
    assert!(found.next().is_none(), "{name} stands there twice");
    Some(value.text()?.to_owned())
}

/// The claims of the identity token an app got.
pub fn claims(forward: &Forward) -> Value {
    let token = field(&forward.fields, "X-Ever-Identity").expect("an identity");
    part(&token, 1)
}

/// The status and the code of a refusal.
pub fn code_of(reply: &Reply) -> (u16, String) {
    let body: Value = serde_json::from_str(&reply.body).unwrap_or_default();
    let code = body["error"]["code"].as_str();
    (reply.status, code.unwrap_or("a page").to_owned())
}

/// One part of a token, read.
pub fn part(token: &str, at: usize) -> Value {
    use base64::Engine as _;
    let text = token.split('.').nth(at).unwrap();
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn told(answer: &Answered) -> Value {
    match answer {
        Answered::Done => json!("done"),
        Answered::Stale => json!("stale"),
        Answered::Protected => json!("protected"),
        Answered::Away => json!("away"),
        Answered::Recovery(person) => json!({ "recovery": person.is_some() }),
        Answered::RecoveryLimited => json!("recovery limited"),
        Answered::RecoveryNotices(rows) => json!({ "notices": rows.len() }),
        Answered::Session(found) => json!({ "session": found }),
        Answered::Handoff(found) => json!({ "handoff": found }),
        Answered::Keys(table) => json!({ "keys": table }),
        Answered::Signature(_) => json!("a signature"),
        Answered::Key { x, y, .. } => json!({ "key": [x, y] }),
        Answered::Policy(kept) => json!({ "policy": kept.as_ref().map(|kept| kept.revision) }),
        Answered::Refusals(found) => json!({ "refusals": found }),
        Answered::Verified(good) => json!({ "verified": good }),
        Answered::Parts(parts) => json!({ "parts": parts.len() }),
        Answered::Body(body) => json!({ "body": body.as_ref().map(Vec::len) }),
    }
}
