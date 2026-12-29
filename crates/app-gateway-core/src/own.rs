//! The gateway's own addresses: everything at the home, and `/.ever/` at every app.
//!
//! Apps are sibling hosts of the home, so a browser sends the cookies of the gateway along with a request
//! that a page of an app starts. Therefore a change is taken only from a page of the same host that holds
//! the form token of the session (decision 79). The check stands in front of the table, so a new address
//! cannot forget it.

use ever_app_route as route;
use serde::Deserialize;

use crate::Core;
use crate::floods::Counted;
use crate::flow::{Flow, Go};
use crate::io::{Decision, Head, Reply};
use crate::local;
use crate::pages::{Code, json};
use crate::policy::{App, Policy};
use crate::session::{Session, SessionKind, signed_out};
use crate::text::{Pairs, digest, same};

/// The most a body of one of these addresses may have (decision 3).
const BODY: usize = 65_536;
/// Where a JSON address reads the form token.
const TOKEN_FIELD: &str = "x-ever-form-token";

/// One address. `GET` changes nothing, and everything else comes through [`accept`].
pub(crate) struct Own {
    pub(crate) method: &'static str,
    pub(crate) path: &'static str,
    pub(crate) at: At,
    /// Who may use it.
    pub(crate) needs: Needs,
    /// What its body is.
    pub(crate) body: Body,
    /// What is counted before anything else happens, for an address that can be used to guess or to flood.
    pub(crate) limit: Option<Counted>,
    does: Does,
}

impl Own {
    const fn limited(self, limit: Counted) -> Self {
        Self {
            limit: Some(limit),
            ..self
        }
    }
}

/// The hosts an address is at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum At {
    Home,
    Apps,
    Everywhere,
}

/// What a session must be for an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Needs {
    /// None is needed; one that is there is used.
    Nothing,
    /// An administrator, who signed in within a day and proved it again just now.
    FreshAdmin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Body {
    None,
    Form,
    Json,
}

#[derive(Clone, Copy)]
enum Does {
    Authorize,
    KeySet,
    TakeSession,
    AskSignOut,
    SignOut,
    WithdrawKey,
    ShowPolicy,
    ShowRecovery,
    Access(local::Action),
    Accept,
    Confirm,
    RemovePerson,
    CloseApp,
}

const fn own(
    (method, path): (&'static str, &'static str),
    at: At,
    needs: Needs,
    body: Body,
    does: Does,
) -> Own {
    Own {
        method,
        path,
        at,
        needs,
        body,
        limit: None,
        does,
    }
}

/// Every address of the gateway itself.
pub(crate) const ADDRESSES: [Own; 19] = [
    own(
        ("GET", "/.ever/admin/v1/access"),
        At::Home,
        Needs::FreshAdmin,
        Body::None,
        Does::Access(local::Action::Summary),
    ),
    own(
        ("POST", "/.ever/admin/v1/access/list"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::Access(local::Action::List),
    ),
    own(
        ("POST", "/.ever/admin/v1/apps/grants"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::Access(local::Action::Grants),
    ),
    own(
        ("POST", "/.ever/admin/v1/access/check"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::Access(local::Action::Check),
    ),
    own(
        ("POST", "/.ever/admin/v1/people/pause"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::Access(local::Action::Pause),
    ),
    own(
        ("POST", "/.ever/admin/v1/people/resume"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::Access(local::Action::Resume),
    ),
    own(
        ("POST", "/.ever/admin/v1/people/end_sessions"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::Access(local::Action::EndSessions),
    ),
    own(
        ("GET", "/authorize"),
        At::Home,
        Needs::Nothing,
        Body::None,
        Does::Authorize,
    ),
    own(
        ("GET", "/.well-known/ever-apps/jwks.json"),
        At::Home,
        Needs::Nothing,
        Body::None,
        Does::KeySet,
    ),
    own(
        ("GET", "/.ever/session"),
        At::Apps,
        Needs::Nothing,
        Body::None,
        Does::TakeSession,
    )
    .limited(Counted::Handoff),
    own(
        ("GET", "/.ever/sign-out"),
        At::Everywhere,
        Needs::Nothing,
        Body::None,
        Does::AskSignOut,
    ),
    own(
        ("POST", "/.ever/sign-out"),
        At::Everywhere,
        Needs::Nothing,
        Body::Form,
        Does::SignOut,
    ),
    own(
        ("POST", "/.ever/admin/v1/keys/withdraw"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::WithdrawKey,
    ),
    own(
        ("GET", "/.ever/admin/v1/policy"),
        At::Home,
        Needs::FreshAdmin,
        Body::None,
        Does::ShowPolicy,
    ),
    own(
        ("GET", "/.ever/admin/v1/recovery"),
        At::Home,
        Needs::FreshAdmin,
        Body::None,
        Does::ShowRecovery,
    ),
    own(
        ("POST", "/.ever/admin/v1/policy/accept"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::Accept,
    ),
    own(
        ("POST", "/.ever/admin/v1/policy/confirm"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::Confirm,
    ),
    own(
        ("POST", "/.ever/admin/v1/people/remove"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::RemovePerson,
    ),
    own(
        ("POST", "/.ever/admin/v1/apps/close"),
        At::Home,
        Needs::FreshAdmin,
        Body::Json,
        Does::CloseApp,
    ),
];

/// Where the gateway's own actions are (decision 66).
const ACTIONS: &str = "/.ever/admin/v1/";

/// The gateway's own actions (decision 66), by method and path: what an administrator does at the gateway
/// itself. The `OpenAPI` file of the server form describes each of them (A-H67-40).
#[must_use]
pub fn local_actions() -> Vec<(&'static str, &'static str)> {
    let actions = ADDRESSES.iter().filter(|own| own.path.starts_with(ACTIONS));
    actions.map(|own| (own.method, own.path)).collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WithdrawKey {
    id: String,
}

impl Core {
    /// A request to the home (`app` is nothing) or to `/.ever/` of an app.
    pub(crate) fn own(
        &mut self,
        flow: &Flow,
        head: &Head,
        policy: &dyn Policy,
        app: Option<&App>,
        path: &str,
    ) -> Go<Decision> {
        let host = app.map_or_else(|| self.settings.home.clone(), |app| app.host.clone());
        // Before anything is looked up: a page of another host learns nothing here, not even whether
        // an address exists.
        let from_here = head
            .one("sec-fetch-site")
            .is_none_or(|site| site == "same-origin");
        let own = self.origin(&host);
        route::check_own_page(&head.method, head.one("origin"), &own, from_here)
            .map_err(|_| Code::OriginRefused)?;
        let looks = head.method == "HEAD";
        let method = if looks { "GET" } else { &head.method };
        let here = |at: At| match at {
            At::Home => app.is_none(),
            At::Apps => app.is_some(),
            At::Everywhere => true,
        };
        let found = ADDRESSES
            .iter()
            .find(|own| own.method == method && own.path == path && here(own.at));
        // These two write into the store: somebody who only looks must not use up a code.
        let found = found
            .filter(|own| !(looks && matches!(own.does, Does::Authorize | Does::TakeSession)))
            .filter(|_| !head.upgrade())
            .ok_or(Code::NotFound)?;
        if found.needs == Needs::FreshAdmin && head.all("authorization").next().is_some() {
            return Err(Code::NoAccess.into());
        }
        if let Some(limit) = found.limit {
            self.count(flow, head, limit)?;
        }

        let cookies: Vec<&str> = head.all("cookie").map(Option::unwrap_or_default).collect();
        let cookies = route::split_cookies(&cookies, self.settings.profile.cookies());
        let cookies = cookies.map_err(|_| Code::BadCookie)?;
        let (kind, cookie) = if app.is_some() {
            (SessionKind::App, cookies.app)
        } else {
            (SessionKind::Home, cookies.home)
        };
        let token = cookie.map(|cookie| self.form_token(cookie));
        let body = if found.body == Body::None {
            Vec::new()
        } else {
            accept(flow, head, found.body, token.as_deref())?
        };
        let session = self.session_of(flow, policy, (kind, &host), cookie)?;
        let session = allowed(found.needs, session, policy, flow)?;

        let session = session.as_ref();
        let reply = match found.does {
            Does::Authorize => self.authorize(flow, head, policy, session)?,
            Does::KeySet => self.key_set(flow)?,
            Does::TakeSession => {
                let app = app.ok_or(Code::NotFound)?;
                self.take_session(flow, head, policy, app, (cookies.state, cookies.app))?
            }
            Does::AskSignOut => match token.filter(|_| session.is_some()) {
                Some(token) => self.sign_out_page(flow, app, &token),
                None => signed_out(flow),
            },
            Does::SignOut => {
                let form = str::from_utf8(&body).ok().and_then(Pairs::parse);
                let everywhere = form.is_some_and(|form| form.one("everywhere") == Some("yes"));
                self.sign_out(flow, app, session, everywhere)?
            }
            Does::WithdrawKey => self.withdraw(flow, who(session)?, &body)?,
            Does::ShowPolicy => local::shown(flow)?,
            Does::ShowRecovery => crate::recovery::notices(flow)?,
            Does::Access(action) => {
                let mut reply = self.administer(flow, action, who(session)?, &body)?;
                if matches!(action, local::Action::Summary)
                    && let Some(token) = token
                {
                    reply
                        .fields
                        .push(("X-Ever-Form-Token".into(), token.into()));
                }
                reply
            }
            Does::Accept => self.accept_openings(flow, who(session)?, &body)?,
            Does::Confirm => self.set_confirm(flow, who(session)?, &body)?,
            Does::RemovePerson => self.remove_person(flow, who(session)?, &body)?,
            Does::CloseApp => self.close_app(flow, who(session)?, &body)?,
        };
        Ok(Decision::Answer(reply))
    }

    /// Only a page that was made for this session can know it: it comes from the cookie's value, which no
    /// page can read and the store does not hold.
    pub(crate) fn form_token(&self, cookie: &str) -> String {
        let parts = [self.settings.gateway.as_bytes(), cookie.as_bytes()];
        digest("form", &parts).to_string()
    }

    fn withdraw(&mut self, flow: &Flow, who: &str, body: &[u8]) -> Go<Reply> {
        let asked: WithdrawKey = serde_json::from_slice(body).map_err(|_| Code::BadRequest)?;
        self.withdraw_key(flow, who, &asked.id)?
            .ok_or(Code::NotFound)?;
        let done = serde_json::json!({ "withdrawn": asked.id });
        Ok(json(200, &flow.request_id(), &done))
    }
}

/// Who does this.
fn who(session: Option<&Session>) -> Go<&str> {
    let session = session.ok_or(Code::SignInRequired)?;
    Ok(&session.person.id)
}

/// The second half of the check of decision 79, for every change: the kind of the body and the form
/// token of this browser's session. Returns the body.
fn accept(flow: &Flow, head: &Head, body: Body, token: Option<&str>) -> Go<Vec<u8>> {
    let kind = head.one("content-type").unwrap_or_default();
    let kind = kind.split(';').next().unwrap_or_default().trim();
    let wanted = match body {
        Body::Json => "application/json",
        Body::Form | Body::None => "application/x-www-form-urlencoded",
    };
    let token = token.ok_or(Code::OriginRefused)?;
    let holds = |given: Option<&str>| given.is_some_and(|g| same(g.as_bytes(), token.as_bytes()));
    if !kind.eq_ignore_ascii_case(wanted) {
        return Err(Code::OriginRefused.into());
    }
    if body == Body::Json && !holds(head.one(TOKEN_FIELD)) {
        return Err(Code::OriginRefused.into());
    }
    let bytes = flow.body(BODY)?;
    if body == Body::Form {
        let form = str::from_utf8(bytes).ok().and_then(Pairs::parse);
        if !holds(form.as_ref().and_then(|form| form.one("token"))) {
            return Err(Code::OriginRefused.into());
        }
    }
    Ok(bytes.to_vec())
}

/// The session, if it is enough for what is asked.
fn allowed(
    needs: Needs,
    session: Option<Session>,
    policy: &dyn Policy,
    flow: &Flow,
) -> Go<Option<Session>> {
    if needs == Needs::Nothing {
        return Ok(session);
    }
    let session = session.ok_or(Code::SignInRequired)?;
    if !policy.is_admin(&session.person.id)
        && (session.person.source != "local-admin"
            || !flow.write(crate::StoreOp::LocalAdmin { hash: session.hash }, vec![])?)
    {
        return Err(Code::NoAccess.into());
    }
    let lifetimes = policy.lifetimes();
    let since = flow.now.saturating_sub(session.signed_in_at);
    if since >= lifetimes.admin.min(lifetimes.fresh) {
        return Err(Code::SignInRequired.into());
    }
    Ok(Some(session))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{Answered, Event, Need, StoreOp};
    use crate::policy::Person;
    use crate::testing::{APP, HOME, answer, core, head, run};

    const NOW: u64 = 1_797_667_200_000;

    /// A home session, or one of the app, with the cookie's value `c`.
    fn session(core: &Core, host: &str, person: &str, signed_in_at: u64) -> Answered {
        let kind = if host == HOME {
            SessionKind::Home
        } else {
            SessionKind::App
        };
        Answered::Session(Some(Box::new(Session {
            hash: core.session_hash("c"),
            kind,
            sid: "ses_1".into(),
            host: host.into(),
            person: Person {
                id: person.into(),
                ..Person::default()
            },
            signed_in_at,
            seen_at: NOW,
            ends_at: NOW + 1,
        })))
    }

    fn is_read(need: &Need) -> bool {
        match need {
            Need::Store { op, .. } => matches!(op, StoreOp::SessionGet { .. } | StoreOp::KeysGet),
            Need::Body { .. } => true,
            Need::Sign { .. } | Need::MakeKey | Need::Verify { .. } | Need::Parts { .. } => false,
        }
    }

    /// Made from the table too: an address with a limit counts every request once and before the store is
    /// asked, whatever cookies come with it.
    #[test]
    fn what_has_a_limit_is_counted_once_and_first() {
        let mut checked = 0;
        for own in &ADDRESSES {
            let Some(limit) = own.limit else { continue };
            let host = if own.at == At::Home { HOME } else { APP };
            let here = format!("https://{host}");
            for name in ["theme", "__Host-ever_app", "__Host-ever_home"] {
                let mut core = core();
                let mut ask = |n: u32| {
                    let cookie = format!("{name}=x{n}");
                    let fields = [
                        ("Cookie", cookie.as_str()),
                        ("Origin", &here),
                        ("Sec-Fetch-Site", "same-origin"),
                    ];
                    let mut head = head(own.method, host, own.path, &fields);
                    head.query = Some(format!("code=c{n}&state=s{n}"));
                    let (asked, end) = run(&mut core, Event::Request(head), NOW, answer);
                    let Decision::Answer(reply) = end else {
                        panic!("{}: {end:?}", own.path)
                    };
                    (reply.status == 429, asked.len())
                };
                for n in 0..limit.a_minute() {
                    assert!(!ask(n).0, "{} with {name}, number {n}", own.path);
                }
                assert_eq!(
                    ask(limit.a_minute()),
                    (true, 0),
                    "{} with {name}: stopped, and nobody was asked",
                    own.path
                );
                checked += 1;
            }
        }
        assert!(checked > 0);
    }

    /// A-H67-51, made from the table: a new address is checked by this test without another line.
    #[test]
    fn no_address_that_changes_something_works_without_its_own_page() {
        let changing = ADDRESSES.iter().filter(|own| own.method != "GET");
        let mut checked = 0;
        for own in changing {
            for host in [HOME, APP] {
                if own.at == At::Home && host == APP || own.at == At::Apps && host == HOME {
                    continue;
                }
                assert_ne!(
                    own.body,
                    Body::None,
                    "{}: a change has a body with its token",
                    own.path
                );
                let cookie = if host == HOME {
                    "__Host-ever_home=c"
                } else {
                    "__Host-ever_app=c"
                };
                let here = format!("https://{host}");
                let token = core().form_token("c");
                let kind = if own.body == Body::Json {
                    "application/json"
                } else {
                    "application/x-www-form-urlencoded"
                };
                let right = [
                    ("Cookie", cookie),
                    ("Origin", here.as_str()),
                    ("Sec-Fetch-Site", "same-origin"),
                    ("Content-Type", kind),
                    ("X-Ever-Form-Token", token.as_str()),
                ];
                let other = if host == HOME {
                    "https://notes.example.com"
                } else {
                    "https://wiki.example.com"
                };
                // Each time one thing is wrong, and everything else is as it should be.
                let wrong = [
                    ("Cookie", "theme=dark"),
                    ("Origin", other),
                    ("Origin", "null"),
                    ("Sec-Fetch-Site", "same-site"),
                    ("Content-Type", "text/plain"),
                    ("token", "another"),
                ];
                for (name, value) in wrong {
                    let fields: Vec<_> = right
                        .iter()
                        .map(|(n, v)| (*n, if *n == name { value } else { *v }))
                        .collect();
                    let mut fields = fields;
                    let given = if name == "token" {
                        value
                    } else {
                        token.as_str()
                    };
                    if let Some(last) = fields.last_mut() {
                        last.1 = given;
                    }
                    let mut core = core();
                    let known = session(&core, host, "per_ada", NOW);
                    let body = format!("token={given}").into_bytes();
                    let event = Event::Request(head(own.method, host, own.path, &fields));
                    let (asked, end) = run(&mut core, event, NOW, |need| match need {
                        Need::Store {
                            op: StoreOp::SessionGet { .. },
                            ..
                        } => known.clone(),
                        Need::Body { .. } => Answered::Body(Some(body.clone())),
                        need => answer(need),
                    });
                    let at = format!("{} {host}{} with {name}: {value}", own.method, own.path);
                    let Decision::Answer(reply) = end else {
                        panic!("{at}")
                    };
                    assert_eq!(reply.status, 403, "{at}");
                    assert!(
                        reply.body.contains("origin_refused"),
                        "{at}: {}",
                        reply.body
                    );
                    assert!(asked.iter().all(is_read), "{at}: {asked:?}");
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 78, "thirteen places, six wrong things each");
    }

    /// Decision 43: an address for administrators looks at when they proved who they are.
    #[test]
    fn an_address_for_administrators_wants_a_fresh_one() {
        let own = ADDRESSES
            .iter()
            .find(|own| matches!(own.does, Does::WithdrawKey))
            .unwrap();
        let cases = [
            ("per_ada", NOW - 599_999, 400),
            ("per_ada", NOW - 600_000, 401),
            ("per_ben", NOW, 403),
            ("per_gone", NOW, 401),
        ];
        for (person, proved, status) in cases {
            let mut core = core();
            let token = core.form_token("c");
            let fields = [
                ("Cookie", "__Host-ever_home=c"),
                ("Origin", "https://apps.example.com"),
                ("Content-Type", "application/json"),
                ("X-Ever-Form-Token", token.as_str()),
            ];
            let known = session(&core, HOME, person, proved);
            let event = Event::Request(head(own.method, HOME, own.path, &fields));
            let (_, end) = run(&mut core, event, NOW, |need| match need {
                Need::Store {
                    op: StoreOp::SessionGet { .. },
                    ..
                } => known.clone(),
                need => answer(need),
            });
            let Decision::Answer(reply) = end else {
                panic!("{person}")
            };
            assert_eq!(
                reply.status, status,
                "{person}: past the check the empty body is the mistake"
            );
        }
    }
}
