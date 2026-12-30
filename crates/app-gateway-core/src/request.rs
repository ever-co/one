//! The life of a request to an app (S2 section 2), in the order of its steps.

use std::net::IpAddr;
use std::sync::Arc;

use ever_app_route as route;
use route::{Authorization, PathKind, Preflight, RouteDecision};

use crate::flow::{Flow, Go, Stop};
use crate::io::{AnswerRules, Decision, Fields, Forward, Head, Millis, Open, Reply, Trouble};
use crate::pages::{Code, redirect, refuse};
use crate::policy::{App, AppState, Place, Policy, Upstream, rights_of};
use crate::session::{Session, SessionKind};
use crate::{Core, Reach};

/// Fields that steer a hosting platform itself.
const PLATFORM: [&str; 4] = [
    "x-ever-probe-id",
    "cloudflare-workers-version-overrides",
    "cloudflare-workers-version-key",
    "cf-worker",
];

/// Decides a path by the app's rules.
pub(crate) fn route_path(app: &App, path: &str, method: &str) -> Result<RouteDecision, Code> {
    let methods: Vec<Option<Vec<&str>>> = app
        .public_routes
        .iter()
        .map(|route| {
            let methods = route.methods.as_ref()?;
            Some(methods.iter().map(String::as_str).collect())
        })
        .collect();
    let public: Vec<route::PublicRoute<'_>> = app
        .public_routes
        .iter()
        .zip(&methods)
        .map(|(route, methods)| route::PublicRoute {
            path: &route.path,
            methods: methods.as_deref(),
            token_only: route.token_only,
        })
        .collect();
    let closed: Vec<&str> = app.closed_paths.iter().map(String::as_str).collect();
    let rules = route::PathRules {
        public_routes: &public,
        closed_paths: &closed,
    };
    route::route_path(path, method, &rules).map_err(|_| Code::BadPath)
}

const fn answered_by(app: &App) -> route::AnsweredBy {
    if app.answers_preflight {
        route::AnsweredBy::App
    } else {
        route::AnsweredBy::Gateway
    }
}

const fn origin_code(refusal: route::OriginRefusal) -> Code {
    match refusal {
        route::OriginRefusal::CrossAppDenied => Code::CrossAppDenied,
        route::OriginRefusal::OriginRefused => Code::OriginRefused,
    }
}

impl Core {
    /// Runs `then` with the app's rules about other origins.
    fn with_origins<T>(
        &self,
        (policy, app, now): (&dyn Policy, &App, Millis),
        then: impl FnOnce(&route::OriginRules<'_>) -> T,
    ) -> T {
        let own = self.origin(&app.host);
        let listed: Vec<&str> = app.foreign_origins.iter().map(String::as_str).collect();
        let peer = |host: &str| policy.peer(app, host, now);
        then(&route::OriginRules {
            own: &own,
            peer: &peer,
            granted: policy.has_peer(app, now),
            listed: &listed,
        })
    }

    /// Whether a page of this origin may send the app something that can change it.
    fn lets_in(
        &self,
        origin: &str,
        at: (&dyn Policy, &App, Millis),
    ) -> Result<(), route::OriginRefusal> {
        let asked = route::OriginRequest {
            method: "GET",
            upgrade: true,
            origin: Some(origin),
            fetch_site: None,
            bearer: false,
        };
        self.with_origins(at, |rules| route::check_origin(&asked, rules))
    }

    /// The address the request comes from: the peer, or what the entry that was named at installation
    /// added last (decision 80).
    pub(crate) fn caller(&self, head: &Head) -> Option<IpAddr> {
        let entry = &self.settings.entry;
        let ranges: Vec<&str> = entry.ranges.iter().map(String::as_str).collect();
        let entry = route::TrustedEntry {
            ranges: &ranges,
            local_socket: entry.local_socket,
        };
        let forwarded: Vec<&str> = head
            .all("x-forwarded-for")
            .map(Option::unwrap_or_default)
            .collect();
        route::caller_address(head.peer.as_route(), &forwarded, &entry)
    }

    /// A request to any host. Nothing of it but the host is read before the host is known.
    pub(crate) fn request(&mut self, flow: &Flow, head: &Head) -> Go<Decision> {
        let policy = flow.policy.clone().ok_or(Code::PolicyRefused)?;
        let host = route::normalize_host(&head.host).ok_or(Code::AppNotFound)?;
        if host == self.settings.home {
            let path = route::normalize_path(&head.path).map_err(|_| Code::BadPath)?;
            return self.own(flow, head, policy.as_ref(), None, &path);
        }
        match policy.place(&host, flow.now) {
            Place::App(app) if app.state != AppState::Removed => {
                let decided = route_path(&app, &head.path, &head.method)?;
                if decided.kind == PathKind::Gateway {
                    return self.own(flow, head, policy.as_ref(), Some(&app), &decided.path);
                }
                self.app_request(flow, head, &policy, &app, decided)
            }
            // Nobody is asked to sign in for an app that has no host of its own now.
            Place::Closed(app) => {
                let decided = route_path(&app, &head.path, &head.method)?;
                if decided.kind == PathKind::Gateway {
                    return self.own(flow, head, policy.as_ref(), Some(&app), &decided.path);
                }
                Err(Code::AppClosed.into())
            }
            Place::Moved { host } => {
                let path = route::normalize_path(&head.path).map_err(|_| Code::BadPath)?;
                let query = head.query.as_ref().map(|query| format!("?{query}"));
                let to = format!("{}{path}{}", self.origin(&host), query.unwrap_or_default());
                Ok(Decision::Answer(redirect(flow, 308, &to)))
            }
            Place::App(_) | Place::Gone => Err(Code::AppGone.into()),
            Place::Nowhere => Err(Code::AppNotFound.into()),
        }
    }

    /// Only the signed order path can issue a service identity. Its companion
    /// anonymous request must pass through the same gate as a visitor.
    pub(crate) fn probe_request(
        &mut self,
        flow: &Flow,
        head: &Head,
        policy: &Arc<dyn Policy>,
        app: &Arc<App>,
        decided: RouteDecision,
        signed_in: bool,
    ) -> Go<Decision> {
        if signed_in {
            self.forward(
                flow,
                head,
                policy,
                app,
                decided,
                Passed {
                    who: None,
                    preview: None,
                    cookie: None,
                },
            )
        } else {
            self.app_request(flow, head, policy, app, decided)
        }
    }

    fn app_request(
        &mut self,
        flow: &Flow,
        head: &Head,
        policy: &Arc<dyn Policy>,
        app: &Arc<App>,
        decided: RouteDecision,
    ) -> Go<Decision> {
        match self.pass(flow, head, policy.as_ref(), app, &decided) {
            Ok(passed) => self.forward(flow, head, policy, app, decided, passed),
            // What the gateway says itself about an app can be read by the origins that may call it.
            Err(Stop::Refuse(code)) => {
                let origin = head.one("origin");
                let readable = self.with_origins((policy.as_ref(), app, flow.now), |rules| {
                    route::readable_by(origin, rules)
                });
                let page = head.wants_a_page();
                let reply = refuse(code, &flow.request_id(), page, readable);
                Ok(Decision::Answer(reply))
            }
            Err(stop) => Err(stop),
        }
    }

    /// Steps 4 to 8: whether the request passes, and as whom.
    fn pass(
        &mut self,
        flow: &Flow,
        head: &Head,
        policy: &dyn Policy,
        app: &App,
        decided: &RouteDecision,
    ) -> Go<Passed> {
        if decided.kind == PathKind::Closed {
            return Err(Code::NotFound.into());
        }
        if !policy.is_open(flow.now) {
            return Err(Code::PolicyRefused.into());
        }
        let asks_the_app = match self.preflight(head, (policy, app, flow.now)) {
            Preflight::None => false,
            Preflight::Forward => true,
            Preflight::Allow(fields) => {
                let fields = fields
                    .into_iter()
                    .map(|(name, value)| (name.to_owned(), value.into()));
                let reply = Reply {
                    status: 204,
                    fields: fields.collect(),
                    body: String::new(),
                };
                return Err(Decision::Answer(reply).into());
            }
            Preflight::Refuse(refusal) => return Err(origin_code(refusal).into()),
        };
        let cookies: Vec<&str> = head.all("cookie").map(Option::unwrap_or_default).collect();
        let cookies = route::split_cookies(&cookies, self.settings.profile.cookies());
        let cookies = cookies.map_err(|_| Code::BadCookie)?;
        // A token of this gateway never reaches an app, whatever the route is.
        let token = head.fields.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("authorization")
                && route::read_authorization(&value.0) != Authorization::App
        });
        if token {
            return Err(Code::SignInRequired.into());
        }

        // Where anybody may come, a session that is doubtful in any way counts as none. Everywhere else
        // it is the end of the request.
        let open = decided.kind == PathKind::Public || app.everybody || asks_the_app;
        let looked_at = cookies.app.filter(|_| !decided.token_only && !asks_the_app);
        let at = (SessionKind::App, app.host.as_str());
        let session = match self.session_of(flow, policy, at, looked_at) {
            Err(Stop::Refuse(_)) if open => None,
            session => session?,
        };
        if session.is_none() && !open {
            if head.opens_a_page() && !head.upgrade() {
                let reply = self.to_the_home(flow, head, app, &decided.path, cookies.state);
                return Err(Decision::Answer(reply).into());
            }
            return Err(Code::SignInRequired.into());
        }
        let mut who = session.and_then(|session| {
            let rights = rights_of(policy, app, &session.person, flow.now)?;
            Some((session, rights.roles))
        });
        if who.is_none() && !open {
            return Err(Code::NoAccess.into());
        }
        match app.state {
            AppState::Ready => {}
            AppState::Deploying => return Err(Code::AppStarting.into()),
            AppState::NeedsSetup => return Err(Code::AppNotReady.into()),
            AppState::Closed => return Err(Code::AppClosed.into()),
            AppState::Removed => return Err(Code::AppGone.into()),
        }
        if head.changes() && policy.is_read_only(app, flow.now) {
            return Err(Code::AppReadOnly.into());
        }
        let asked = route::OriginRequest {
            method: &head.method,
            upgrade: head.upgrade(),
            origin: head.one("origin"),
            fetch_site: head.one("sec-fetch-site"),
            bearer: false,
        };
        let from = self.with_origins((policy, app, flow.now), |rules| {
            route::check_origin(&asked, rules)
        });
        let mut preview = None;
        match from {
            Ok(())
                if who.is_none() && !decided.token_only && !asks_the_app && looked_at.is_none() =>
            {
                preview = self.preview_identity(flow, head, app);
            }
            Ok(()) => {}
            // On a public route the request goes on, as nobody (S2 section 2, step 4).
            Err(_) if open => who = None,
            Err(refusal) => return Err(origin_code(refusal).into()),
        }
        Ok(Passed {
            who,
            preview,
            cookie: cookies.forward,
        })
    }

    fn preflight(&self, head: &Head, at: (&dyn Policy, &App, Millis)) -> Preflight {
        let asked = route::PreflightRequest {
            method: &head.method,
            origin: head.one("origin"),
            request_method: head.one("access-control-request-method"),
            request_headers: head.one("access-control-request-headers"),
        };
        self.with_origins(at, |rules| {
            route::answer_preflight(&asked, rules, answered_by(at.1))
        })
    }

    /// Steps 2, 8 and 9: what the app gets, and nothing else.
    fn forward(
        &mut self,
        flow: &Flow,
        head: &Head,
        policy: &Arc<dyn Policy>,
        app: &Arc<App>,
        decided: RouteDecision,
        passed: Passed,
    ) -> Go<Decision> {
        let public = decided.kind == PathKind::Public;
        let refused: Vec<&str> = PLATFORM.into_iter().chain(app.plain.names()).collect();
        let rules = route::HeaderRules {
            refused_names: &refused,
            upgrade: head.upgrade(),
            public_route: public,
        };
        let separate =
            |name: &str| name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("host");
        let mut fields: Fields = route::filter_request_headers(&head.fields, &rules)
            .into_iter()
            .filter(|(name, _)| !separate(name))
            .cloned()
            .collect();
        let who = passed.who.as_ref();
        let who = who.map(|(session, roles)| (session, roles.as_slice()));
        let identity = self.identity(flow, app, who, passed.preview.as_ref())?;
        let host = self.settings.profile.authority(&app.host);
        let mut add = |name: &str, value: String| fields.push((name.to_owned(), value.into()));
        if let Some(cookie) = passed.cookie {
            add("Cookie", cookie);
        }
        add("X-Ever-Identity", identity);
        add("X-Ever-Request-Id", flow.request_id());
        // Only the gateway reaches the inner listener, and step 2 removed this name from outside.
        if self.settings.reach == Reach::Node {
            add("X-Ever-Route", app.id.clone());
        }
        add("X-Forwarded-Host", host.clone());
        add(
            "X-Forwarded-Proto",
            self.settings.profile.scheme().to_owned(),
        );
        if let Some(caller) = self.caller(head) {
            add("X-Forwarded-For", caller.to_string());
            // Apps made for the edge cloud read the address under that cloud's names (S2 section 2, step 9).
            if matches!(app.to, Upstream::Binding(_)) {
                add("CF-Connecting-IP", caller.to_string());
                add("X-Real-IP", caller.to_string());
            }
        }
        if let Some((session, roles)) = who {
            let person = &session.person;
            let values = [
                (&app.plain.user, Some(person.id.clone())),
                (&app.plain.email, person.email.clone()),
                (&app.plain.name, person.name.clone()),
                (&app.plain.roles, Some(roles.join(","))),
            ];
            for (name, value) in values {
                if let (Some(name), Some(value)) = (name, value) {
                    // A line break would begin another field.
                    add(name, value.replace(char::is_control, " "));
                }
            }
        }
        let at = (policy.as_ref(), app.as_ref(), flow.now);
        let origin = head.one("origin");
        let origin = origin.filter(|origin| self.lets_in(origin, at).is_ok());
        let forward = Forward {
            to: app.to.clone(),
            host,
            open: Open {
                host: app.host.clone(),
                app: app.id.clone(),
                environment: app.environment.clone(),
                method: head.method.clone(),
                path: decided.path.clone(),
                upgrade: head.upgrade(),
                origin: origin.map(Into::into),
                session: who.map(|(session, _)| (session.hash, session.person.clone())),
            },
            path: decided.path,
            query: head.query.clone(),
            fields,
            rules: AnswerRules {
                policy: Arc::clone(policy),
                app: Arc::clone(app),
                now: flow.now,
                origin: head.one("origin").map(Into::into),
                public,
                page: head.wants_a_page(),
                request: flow.request_id(),
            },
        };
        Ok(if head.upgrade() {
            Decision::Upgrade(forward)
        } else {
            Decision::Forward(forward)
        })
    }

    /// Step 11: the fields of the app's answer, as the browser gets them.
    #[must_use]
    pub fn answer(&self, rules: &AnswerRules, fields: &Fields) -> Fields {
        let mut kept: Fields = Vec::with_capacity(fields.len());
        for (name, value) in fields {
            if name.eq_ignore_ascii_case("set-cookie") {
                let cookie = route::filter_set_cookie(&String::from_utf8_lossy(&value.0));
                kept.extend(cookie.map(|cookie| (name.clone(), cookie.into())));
            } else {
                kept.push((name.clone(), value.clone()));
            }
        }
        let (policy, app) = (rules.policy.as_ref(), rules.app.as_ref());
        let mut answer: Fields = self.with_origins((policy, app, rules.now), |origins| {
            let origin = rules.origin.as_deref();
            route::readable_answer(&kept, origin, origins, answered_by(app))
                .into_iter()
                .map(|(name, value)| (name.into_owned(), value.into_owned().into()))
                .collect()
        });
        if !rules.public {
            let frameable: Vec<&str> = app.frameable.iter().map(String::as_str).collect();
            let protective = route::AnswerRules {
                frameable: &frameable,
                resource_policy: if app.cross_origin_files {
                    route::ResourcePolicy::CrossOrigin
                } else {
                    route::ResourcePolicy::SameOrigin
                },
            };
            let added = route::protective_headers(&answer, &protective);
            answer.extend(
                added
                    .into_iter()
                    .map(|(name, value)| (name.to_owned(), value.into())),
            );
        }
        answer
    }

    /// What the browser gets when the app gave no answer.
    #[must_use]
    pub fn trouble(&self, rules: &AnswerRules, what: Trouble) -> Reply {
        let code = match what {
            Trouble::Unreachable => Code::AppUnreachable,
            Trouble::TooSlow => Code::AppTooSlow,
            Trouble::TooLarge => Code::TooLarge,
        };
        let origin = rules.origin.as_deref();
        let readable = self
            .with_origins((rules.policy.as_ref(), &rules.app, rules.now), |origins| {
                route::readable_by(origin, origins)
            });
        refuse(code, &rules.request, rules.page, readable)
    }

    /// Whether something open may stay: the questions of its start, asked again of the policy and the
    /// session of now (decision 16).
    pub(crate) fn still_open(&mut self, flow: &Flow, open: &Open) -> Go<Decision> {
        let policy = flow.policy.clone().ok_or(Code::PolicyRefused)?;
        let app = match policy.place(&open.host, flow.now) {
            Place::App(app) if app.state != AppState::Removed => app,
            Place::Closed(_) => return Err(Code::AppClosed.into()),
            _ => return Err(Code::AppGone.into()),
        };
        if (&app.id, &app.environment) != (&open.app, &open.environment) {
            return Err(Code::AppGone.into());
        }
        if app.state == AppState::Closed {
            return Err(Code::AppClosed.into());
        }
        if !policy.is_open(flow.now) {
            return Err(Code::PolicyRefused.into());
        }
        // An answer to a read goes on: people take their data with them just then.
        if open.changes() && policy.is_read_only(&app, flow.now) {
            return Err(Code::AppReadOnly.into());
        }
        if let Some((hash, person)) = &open.session {
            let at = (SessionKind::App, app.host.as_str());
            let person = match self.session_at(flow, policy.as_ref(), at, *hash) {
                Ok(Some(session)) => session.person,
                // The store cannot say whether the session ended, but the policy is in memory: who was
                // removed goes, whatever the store does.
                Err(Stop::Refuse(_)) if policy.is_active(&person.id) => person.clone(),
                Ok(None) | Err(Stop::Refuse(_)) => return Err(Code::SignInRequired.into()),
                Err(stop) => return Err(stop),
            };
            rights_of(policy.as_ref(), &app, &person, flow.now).ok_or(Code::NoAccess)?;
            // Without a session it was nobody who asked, and nobody needs no permission for that.
            if let Some(origin) = &open.origin {
                let at = (policy.as_ref(), app.as_ref(), flow.now);
                self.lets_in(origin, at).map_err(origin_code)?;
            }
            return Ok(Decision::Stay);
        }
        let public = route_path(&app, &open.path, &open.method)
            .is_ok_and(|decided| decided.kind == PathKind::Public);
        if public || app.everybody {
            Ok(Decision::Stay)
        } else {
            Err(Code::SignInRequired.into())
        }
    }
}

/// A request that may go to the app.
struct Passed {
    /// Test data for an isolated development App only. Has no session.
    preview: Option<(crate::Person, Vec<String>)>,
    /// The person and their roles; nothing for `nobody`.
    who: Option<(Session, Vec<String>)>,
    /// The app's own cookies.
    cookie: Option<String>,
}
