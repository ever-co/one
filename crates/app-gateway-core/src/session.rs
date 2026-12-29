//! Sessions, and the way from the home to an app (S2 section 3).
//!
//! A person signs in once, at the home. An app host that sees nobody sends the browser there with a
//! `state`, a hash over the state cookie of this host and the page to come back to. The home answers with
//! a code for one use, bound to the app, the state and that page. So a code is worth nothing in another
//! browser, on another host or for another page, and whatever is wrong gives one and the same answer.

use serde::{Deserialize, Serialize};

use crate::Core;
use crate::flow::{Flow, Go, Stop};
use crate::io::{FieldValue, Head, Millis, Reply, StoreOp, Who};
use crate::pages::{Code, page, redirect};
use crate::policy::{App, Person, Place, Policy, rights_of};
use crate::text::{Hash, Pairs, digest, query_value, same};

/// How long a session read from the store is believed (decision 16).
const KEPT: Millis = 30_000;
/// How often its use is written down.
const SEEN_EVERY: Millis = 300_000;
/// How long a sign-in may take.
const STATE: Millis = 600_000;
/// A state cookie younger than this serves a second tab too.
const STATE_SHARED: Millis = 300_000;
/// How long a code is good for.
const CODE: Millis = 60_000;
const MOST: usize = 10_000;
/// A browser keeps a cookie at most this long. The store decides when a session ends, not the cookie.
const COOKIE_S: u64 = 400 * 86_400;

/// A sign-in of one browser, at the home or at one app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    /// The hash of the cookie's value.
    pub hash: Hash,
    /// Where it counts.
    pub kind: SessionKind,
    /// The same for the home's session and all sessions of apps made from it.
    pub sid: String,
    /// The only host it is good for.
    pub host: String,
    /// Who signed in.
    pub person: Person,
    /// When they proved it. Use does not move this time (decision 43).
    pub signed_in_at: Millis,
    /// When it was last used, to a few minutes.
    pub seen_at: Millis,
    /// When it ends without further use.
    pub ends_at: Millis,
}

/// Where a session counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionKind {
    /// At the home.
    Home,
    /// At one app.
    App,
}

/// What a code from the home to an app is bound to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Handoff {
    /// The hash of the code.
    pub hash: Hash,
    /// The app.
    pub app: String,
    /// Its environment.
    pub environment: String,
    /// The hash over the state cookie, the app's host and the page.
    pub state: Hash,
    /// The page to come back to.
    pub back: String,
    /// The sign-in it comes from.
    pub sid: String,
    /// Who signed in.
    pub person: Person,
    /// When they proved it.
    pub signed_in_at: Millis,
    /// When the code ends.
    pub ends_at: Millis,
}

/// The gateway's cookies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cookie {
    App,
    Home,
    State,
}

impl Core {
    pub(crate) fn session_hash(&self, value: &str) -> Hash {
        digest(
            "session",
            &[self.settings.gateway.as_bytes(), value.as_bytes()],
        )
    }

    fn handoff_hash(&self, code: &str) -> Hash {
        digest(
            "handoff",
            &[self.settings.gateway.as_bytes(), code.as_bytes()],
        )
    }

    /// What binds a state cookie to an app and a page.
    fn state(&self, cookie: &str, host: &str, back: &str) -> Hash {
        let gateway = self.settings.gateway.as_bytes();
        let parts = [gateway, cookie.as_bytes(), host.as_bytes(), back.as_bytes()];
        digest("state", &parts)
    }

    /// The session behind a cookie's value, if it is good here and now and its person may come in.
    pub(crate) fn session_of(
        &mut self,
        flow: &Flow,
        policy: &dyn Policy,
        at: (SessionKind, &str),
        value: Option<&str>,
    ) -> Go<Option<Session>> {
        match value.map(|value| self.session_hash(value)) {
            Some(hash) => self.session_at(flow, policy, at, hash),
            None => Ok(None),
        }
    }

    pub(crate) fn session_at(
        &mut self,
        flow: &Flow,
        policy: &dyn Policy,
        (kind, host): (SessionKind, &str),
        hash: Hash,
    ) -> Go<Option<Session>> {
        let now = flow.now;
        let kept = self.sessions.get(&hash);
        let kept = kept.filter(|(_, read)| now.saturating_sub(*read) < KEPT);
        let mut session = if let Some((session, _)) = kept {
            session.clone()
        } else if let Some(session) = flow.session(hash)? {
            self.remember(session.clone(), now);
            session.clone()
        } else {
            self.sessions.remove(&hash);
            return Ok(None);
        };
        let good = session.kind == kind
            && session.host == host
            && now < session.ends_at
            && policy.is_active(&session.person.id);
        if !good {
            return Ok(None);
        }
        if now.saturating_sub(session.seen_at) >= SEEN_EVERY {
            let ends_at = now.saturating_add(idle(policy, kind));
            let seen = StoreOp::SessionSeen {
                hash,
                at: now,
                ends_at,
            };
            match flow.write(seen, Vec::new()) {
                Err(stop @ Stop::Need(_)) => return Err(stop),
                Ok(true) => {
                    (session.seen_at, session.ends_at) = (now, ends_at);
                    self.remember(session.clone(), now);
                }
                // It ended at another copy of the program, and this one had not heard of it.
                Ok(false) => {
                    self.forget(&Who::One(hash));
                    return Ok(None);
                }
                // Nobody is turned away because their last use could not be written down.
                Err(_) => {}
            }
        }
        Ok(Some(session))
    }

    fn remember(&mut self, session: Session, now: Millis) {
        if self.sessions.len() >= MOST {
            self.sessions
                .retain(|_, (_, read)| now.saturating_sub(*read) < KEPT);
            if self.sessions.len() >= MOST {
                self.sessions.clear();
            }
        }
        self.sessions.insert(session.hash, (session, now));
    }

    /// Forgets sessions that ended, and the tokens made for them.
    pub(crate) fn forget(&mut self, who: &Who) {
        let ends = |session: &Session| match who {
            Who::One(hash) => session.hash == *hash,
            Who::SignIn(sid) => session.sid == *sid,
            Who::Person(id) => session.person.id == *id,
        };
        self.sessions.retain(|_, (session, _)| !ends(session));
        let sessions = &self.sessions;
        self.tokens
            .retain(|of, _| of.session.is_none_or(|hash| sessions.contains_key(&hash)));
    }

    /// Sends a browser that nobody is signed in with to the home.
    pub(crate) fn to_the_home(
        &self,
        flow: &Flow,
        head: &Head,
        app: &App,
        path: &str,
        state: Option<&str>,
    ) -> Reply {
        let query = head.query.as_ref().map(|query| format!("?{query}"));
        let back = format!("{path}{}", query.unwrap_or_default());
        let back = ever_app_route::normalize_return_path(&back).unwrap_or_else(|| "/".into());
        let shared =
            state.filter(|state| age(state, flow.now).is_some_and(|age| age < STATE_SHARED));
        let cookie = shared.map_or_else(
            || format!("{}.{}", flow.now, flow.random("state")),
            Into::into,
        );
        let to = format!(
            "{}/authorize?app={}&return={}&state={}",
            self.origin(&self.settings.home),
            query_value(&app.host),
            query_value(&back),
            self.state(&cookie, &app.host, &back),
        );
        let mut reply = redirect(flow, 302, &to);
        reply
            .fields
            .push(self.set_cookie(Cookie::State, &cookie, STATE.div_euclid(1000)));
        reply
    }

    /// `GET /authorize` at the home: a signed-in person with a right at the app gets a code for it.
    pub(crate) fn authorize(
        &self,
        flow: &Flow,
        head: &Head,
        policy: &dyn Policy,
        session: Option<&Session>,
    ) -> Go<Reply> {
        let query = head.query.as_deref().and_then(Pairs::parse);
        let query = query.ok_or(Code::SignInFailed)?;
        let asked = |name| query.one(name).ok_or(Code::SignInFailed);
        let state = Hash::parse(asked("state")?).ok_or(Code::SignInFailed)?;
        let back = ever_app_route::normalize_return_path(asked("return")?);
        let back = back.ok_or(Code::SignInFailed)?;
        let host = ever_app_route::normalize_host(asked("app")?).ok_or(Code::AppNotFound)?;
        let app = match policy.place(&host, flow.now) {
            Place::App(app) => app,
            Place::Closed(_) => return Err(Code::AppClosed.into()),
            _ => return Err(Code::AppNotFound.into()),
        };
        if !policy.is_open(flow.now) {
            return Err(Code::PolicyRefused.into());
        }
        let Some(session) = session else {
            // The sources put their ways in here (decision 38).
            let none = "<p>No way to sign in is set up here yet.</p>";
            return Ok(page(503, &flow.request_id(), "Sign in", none));
        };
        if rights_of(policy, &app, &session.person, flow.now).is_none() {
            return Err(Code::NoAccess.into());
        }
        let code = flow.random("handoff").to_string();
        let handoff = Handoff {
            hash: self.handoff_hash(&code),
            app: app.id.clone(),
            environment: app.environment.clone(),
            state,
            back,
            sid: session.sid.clone(),
            person: session.person.clone(),
            signed_in_at: session.signed_in_at,
            ends_at: flow.now.saturating_add(CODE),
        };
        let handoff = Box::new(handoff);
        flow.write(StoreOp::HandoffPut { handoff }, Vec::new())?;
        let at = self.origin(&app.host);
        let to = format!("{at}/.ever/session?code={code}&state={state}");
        Ok(redirect(flow, 302, &to))
    }

    /// `GET /.ever/session` at an app: the code becomes a session.
    ///
    /// The state cookie stays until it ends, for another tab on its way; the code is gone after one use.
    pub(crate) fn take_session(
        &mut self,
        flow: &Flow,
        head: &Head,
        policy: &dyn Policy,
        app: &App,
        cookies: (Option<&str>, Option<&str>),
    ) -> Go<Reply> {
        let (state, old) = cookies;
        let query = head.query.as_deref().and_then(Pairs::parse);
        let query = query.ok_or(Code::SignInFailed)?;
        let asked = |name| query.one(name).ok_or(Code::SignInFailed);
        let code = asked("code")?;
        let returned = Hash::parse(asked("state")?).ok_or(Code::SignInFailed)?;
        let state = state.filter(|state| age(state, flow.now).is_some_and(|age| age < STATE));
        let state = state.ok_or(Code::SignInFailed)?;
        let handoff = flow.handoff(self.handoff_hash(code))?;
        let handoff = handoff.ok_or(Code::SignInFailed)?;
        let expected = self.state(state, &app.host, &handoff.back);
        let good = same(&expected.0, &handoff.state.0)
            && same(&expected.0, &returned.0)
            && handoff.app == app.id
            && handoff.environment == app.environment
            && flow.now < handoff.ends_at;
        if !good {
            return Err(Code::SignInFailed.into());
        }
        let person = &handoff.person;
        let rights = rights_of(policy, app, person, flow.now);
        let rights = rights.filter(|_| policy.is_active(&person.id));
        let rights = rights.ok_or(Code::NoAccess)?;
        let value = flow.random("session").to_string();
        let session = Session {
            hash: self.session_hash(&value),
            kind: SessionKind::App,
            sid: handoff.sid.clone(),
            host: app.host.clone(),
            person: person.clone(),
            signed_in_at: handoff.signed_in_at,
            seen_at: flow.now,
            ends_at: flow.now.saturating_add(idle(policy, SessionKind::App)),
        };
        let mut audit = flow.audit(&person.id, Some(&app.id), "app.open");
        audit.admin_by_group = rights.admin_by_group;
        if !self.put_session(flow, session, old, audit)? {
            return Err(Code::SignInFailed.into());
        }
        let mut reply = redirect(flow, 302, &handoff.back);
        reply
            .fields
            .push(self.set_cookie(Cookie::App, &value, COOKIE_S));
        Ok(reply)
    }

    /// The home session of a person whom a source has just recognised.
    pub(crate) fn signed_in(
        &mut self,
        flow: &Flow,
        policy: &dyn Policy,
        person: &Person,
        old: Option<&str>,
    ) -> Go<Reply> {
        if !policy.is_active(&person.id) {
            return Err(Code::SignInFailed.into());
        }
        let value = flow.random("session").to_string();
        let session = Session {
            hash: self.session_hash(&value),
            kind: SessionKind::Home,
            sid: format!("ses_{}", flow.random("sid")),
            host: self.settings.home.clone(),
            person: person.clone(),
            signed_in_at: flow.now,
            seen_at: flow.now,
            ends_at: flow.now.saturating_add(idle(policy, SessionKind::Home)),
        };
        let audit = flow.audit(&person.id, None, "sign_in");
        if !self.put_session(flow, session, old, audit)? {
            return Err(Code::SignInFailed.into());
        }
        let mut reply = redirect(flow, 302, "/");
        reply
            .fields
            .push(self.set_cookie(Cookie::Home, &value, COOKIE_S));
        Ok(reply)
    }

    /// Writes a new session in place of the one this browser had. `false`: the sign-in it comes from has
    /// ended meanwhile.
    fn put_session(
        &mut self,
        flow: &Flow,
        session: Session,
        old: Option<&str>,
        audit: crate::io::AuditLine,
    ) -> Go<bool> {
        let op = match &flow.event {
            crate::Event::Recover(head) => StoreOp::RecoveryUse {
                session: Box::new(session.clone()),
                hash: self.recovery_hash(flow, head)?,
                revision: flow.known,
            },
            crate::Event::Claim { .. } => StoreOp::FirstClaim {
                claim: Box::new(crate::claim::hashes(flow)?),
                session: Box::new(session.clone()),
                revision: flow.known,
            },
            _ => StoreOp::SessionPut {
                session: Box::new(session.clone()),
                replaces: old.map(|old| self.session_hash(old)),
            },
        };
        let mut lines = vec![audit];
        if matches!(flow.event, crate::Event::Claim { .. }) {
            lines.push(flow.audit(&session.person.id, None, "admin.claim"));
        } else if matches!(flow.event, crate::Event::Recover(_)) {
            lines.push(flow.audit(&session.person.id, None, "admin.recover.code"));
        }
        let written = flow.write(op, lines)?;
        if written {
            if matches!(flow.event, crate::Event::Recover(_)) {
                self.forget(&Who::Person(session.person.id.clone()));
            }
            self.remember(session, flow.now);
        }
        Ok(written)
    }

    /// `GET /.ever/sign-out`: the question, with the form that does it. `at` is the app, or nothing at the
    /// home.
    pub(crate) fn sign_out_page(&self, flow: &Flow, at: Option<&App>, token: &str) -> Reply {
        let form = |button: &str, more: &str| {
            format!(
                "<form method=\"post\" action=\"/.ever/sign-out\">\
                 <input type=\"hidden\" name=\"token\" value=\"{token}\">{more}\
                 <p><button>{button}</button></p></form>"
            )
        };
        let inside = if at.is_some() {
            format!(
                "{}<p><a href=\"{}/.ever/sign-out\">Sign out of all apps</a></p>",
                form("Sign out of this app", ""),
                self.origin(&self.settings.home),
            )
        } else {
            let all = "<input type=\"hidden\" name=\"everywhere\" value=\"yes\">";
            format!(
                "{}{}",
                form("Sign out in this browser", ""),
                form("Sign out on all my devices", all),
            )
        };
        page(200, &flow.request_id(), "Sign out", &inside)
    }

    /// `POST /.ever/sign-out`: at an app its session ends; at the home everything that came from this
    /// sign-in, or everything of this person.
    pub(crate) fn sign_out(
        &mut self,
        flow: &Flow,
        at: Option<&App>,
        session: Option<&Session>,
        everywhere: bool,
    ) -> Go<Reply> {
        if let Some(session) = session {
            let (who, action) = match (at, everywhere) {
                (Some(_), _) => (Who::One(session.hash), "app.sign_out"),
                (None, false) => (Who::SignIn(session.sid.clone()), "sign_out"),
                (None, true) => (
                    Who::Person(session.person.id.clone()),
                    "sign_out.everywhere",
                ),
            };
            let audit = flow.audit(&session.person.id, at.map(|app| app.id.as_str()), action);
            flow.write(StoreOp::SessionsEnd { who: who.clone() }, vec![audit])?;
            self.forget(&who);
        }
        let mut reply = signed_out(flow);
        let cookie = if at.is_some() {
            Cookie::App
        } else {
            Cookie::Home
        };
        reply.fields.push(self.set_cookie(cookie, "", 0));
        Ok(reply)
    }

    fn set_cookie(&self, which: Cookie, value: &str, seconds: u64) -> (String, FieldValue) {
        let (name, secure) = self.settings.profile.cookie(which);
        let text = format!(
            "{name}={value}; Path=/; Max-Age={seconds}; HttpOnly; SameSite=Lax{}",
            if secure { "; Secure" } else { "" }
        );
        ("Set-Cookie".into(), text.into())
    }
}

pub(crate) fn signed_out(flow: &Flow) -> Reply {
    let done = "<p>You can close this page.</p>";
    page(200, &flow.request_id(), "You are signed out", done)
}

fn idle(policy: &dyn Policy, kind: SessionKind) -> Millis {
    let lifetimes = policy.lifetimes();
    match kind {
        SessionKind::Home => lifetimes.home,
        SessionKind::App => lifetimes.app,
    }
}

/// How old a state cookie is. It begins with the time it was made at; one that says it was made later
/// than now was not made here.
fn age(state: &str, now: Millis) -> Option<Millis> {
    let (made, _) = state.split_once('.')?;
    now.checked_sub(made.parse().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{Event, Need};
    use crate::testing::{HOME, OneApp, core, run_rules};

    const NOW: Millis = 1_797_667_200_000;

    /// A sign-in always makes a new value and ends what this browser had before, so nobody can plant a
    /// session that becomes somebody else's.
    #[test]
    fn a_sign_in_replaces_the_session_of_this_browser() {
        let mut core = core();
        let mut flow = Flow::new(Event::Timer, NOW, [7; 64], None);
        let person = Person {
            id: "per_ada".into(),
            ..Person::default()
        };
        let (asked, end) = run_rules(&mut flow, |flow| {
            core.signed_in(flow, &OneApp, &person, Some("planted"))
        });
        let Ok(reply) = end else {
            panic!("a person who may come in")
        };
        let [
            Need::Store {
                op: StoreOp::SessionPut { session, replaces },
                audit,
            },
        ] = &asked[..]
        else {
            panic!("{asked:?}")
        };
        assert_eq!(*replaces, Some(core.session_hash("planted")));
        assert_eq!(
            (session.kind, session.host.as_str()),
            (SessionKind::Home, HOME)
        );
        assert_eq!(
            (session.signed_in_at, session.ends_at),
            (NOW, NOW + 30 * 86_400_000)
        );
        assert_eq!(
            (audit[0].who.as_str(), audit[0].action),
            ("per_ada", "sign_in")
        );
        let cookie = reply
            .fields
            .iter()
            .find(|(name, _)| name == "Set-Cookie")
            .unwrap()
            .1
            .text()
            .unwrap();
        let value = cookie
            .strip_prefix("__Host-ever_home=")
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert_ne!(value, "planted");
        assert_eq!(
            core.session_hash(value),
            session.hash,
            "the store has the hash only"
        );
        assert!(
            cookie.ends_with("; Path=/; Max-Age=34560000; HttpOnly; SameSite=Lax; Secure"),
            "{cookie}"
        );

        let gone = Person {
            id: "per_gone".into(),
            ..Person::default()
        };
        let (asked, end) = run_rules(&mut flow, |flow| core.signed_in(flow, &OneApp, &gone, None));
        assert!(asked.is_empty() && matches!(end, Err(Stop::Refuse(Code::SignInFailed))));
    }

    #[test]
    fn a_state_cookie_has_the_age_it_says_unless_it_is_from_tomorrow() {
        assert_eq!(age("1000.abc", 1500), Some(500));
        for wrong in [
            "2000.abc",
            "abc",
            "",
            ".abc",
            "-1.abc",
            "99999999999999999999999.a",
        ] {
            assert_eq!(age(wrong, 1500), None, "{wrong}");
        }
    }
}
