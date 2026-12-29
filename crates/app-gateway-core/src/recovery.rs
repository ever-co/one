//! Redeem this gateway's own one-time administrator code. The store
//! identifies the person. No address, identity, code or reset is accepted
//! from the control plane. Notices contain no proof material.
use crate::{
    Answered, Core, Decision, Flow, Hash, Head, Person, Reply, StoreOp,
    floods::Counted,
    flow::Go,
    pages::{self, Code},
    text::{Pairs, same, sha256},
};
use serde_json::json;
use std::fmt::Write as _;

const RECOVER: &str = "/.ever/recover";

impl crate::Event {
    /// Route a request on a claimed private node. Other profiles and
    /// unclaimed nodes never enter the recovery flow.
    #[must_use]
    pub fn enrolled(head: Head, home: &str) -> Self {
        if head.host == home && head.path == RECOVER {
            Self::Recover(head)
        } else {
            Self::Request(head)
        }
    }
}

pub(crate) fn notices(flow: &Flow) -> Go<Reply> {
    let Answered::RecoveryNotices(rows) = flow.read(StoreOp::RecoveryNotices)? else {
        return Err(Code::Unavailable.into());
    };
    let events: Vec<_> = rows
        .iter()
        .map(|(at, action)| json!({"at":at,"action":action}))
        .collect();
    if let crate::Event::Request(head) = &flow.event
        && head.wants_a_page()
    {
        let mut items = String::new();
        for (at, action) in rows {
            let name = match action.as_str() {
                "admin.recover.code" => "Administrator signed in with a recovery code",
                "admin.recover.host" => "Server owner reopened first administrator setup",
                _ => return Err(Code::Unavailable.into()),
            };
            let minutes = flow.now.saturating_sub(*at) / 60_000;
            let age = match minutes {
                0 => "just now".into(),
                1 => "one minute ago".into(),
                2..60 => format!("{minutes} minutes ago"),
                60..120 => "one hour ago".into(),
                120..1440 => format!("{} hours ago", minutes / 60),
                1440..2880 => "one day ago".into(),
                _ => format!("{} days ago", minutes / 1440),
            };
            let _ = write!(items, "<li>{name} <small>({age})</small></li>");
        }
        let content = if items.is_empty() {
            "<p>No recent recoveries.</p>".into()
        } else {
            format!("<ol>{items}</ol>")
        };
        return Ok(pages::page(
            200,
            &flow.request_id(),
            "Administrator recovery activity",
            &content,
        ));
    }
    Ok(pages::json(
        200,
        &flow.request_id(),
        &json!({"events":events}),
    ))
}

impl Core {
    /// Called by the local server with all events paused for recovery.
    /// Previously bound sessions must be revalidated against durable state.
    pub fn forget_sessions(&mut self) {
        self.sessions.clear();
        self.tokens.clear();
    }

    fn recovery_token(&self, head: &Head) -> Go<Option<String>> {
        let cookies: Vec<_> = head.all("cookie").map(Option::unwrap_or_default).collect();
        let cookies = ever_app_route::split_cookies(&cookies, self.settings.profile.cookies())
            .map_err(|_| Code::BadCookie)?;
        Ok(cookies.home.map(|value| self.form_token(value)))
    }

    pub(crate) fn recovery_hash(&self, flow: &Flow, head: &Head) -> Go<Hash> {
        let form = std::str::from_utf8(flow.body(256)?)
            .ok()
            .and_then(Pairs::parse)
            .ok_or(Code::SignInFailed)?;
        if let Some(expected) = self.recovery_token(head)?
            && !form
                .one("token")
                .is_some_and(|got| same(got.as_bytes(), expected.as_bytes()))
        {
            return Err(Code::OriginRefused.into());
        }
        // Every submitted code is checked against the same one-person budget.
        // Generated codes always have a single canonical base64url spelling.
        let code = form.one("code").unwrap_or_default();
        Ok(sha256(code))
    }

    pub(crate) fn recover(&mut self, flow: &Flow, head: &Head) -> Go<Decision> {
        if self.settings.reach != crate::Reach::Node
            || head.host != self.settings.home
            || head.path != RECOVER
            || head.query.is_some()
            || head.all("upgrade").next().is_some()
            || head.all("authorization").next().is_some()
        {
            return Err(Code::NotFound.into());
        }
        if head.method == "GET" {
            if head
                .all("origin")
                .any(|s| s != Some(self.origin(&head.host).as_str()))
                || head
                    .all("sec-fetch-site")
                    .any(|s| !matches!(s, Some("none" | "same-origin")))
            {
                return Err(Code::OriginRefused.into());
            }
            let hidden = self
                .recovery_token(head)?
                .map_or_else(String::new, |token| {
                    format!(r#"<input type="hidden" name="token" value="{token}">"#)
                });
            let form = format!(
                r#"<p>If you can’t sign in, use one of the ten codes you saved during setup. Each code works once.</p>
                <form action="/.ever/recover" method="post" autocomplete="off">{hidden}
                <p><label for="code">Recovery code</label><br>
                <input id="code" name="code" type="password" maxlength="43" size="28" autocomplete="off" aria-describedby="attempts" required><br>
                <small id="attempts">Up to five attempts in 15 minutes</small></p>
                <p>Using a code ends your other sessions.</p>
                <button>Use recovery code</button></form>
                <p>Out of codes? Ask another administrator for help. As a last resort, the server owner can run <code>ever-app-gateway recover</code> as root. This ends everyone’s sessions and reopens setup.</p>"#
            );
            return Ok(Decision::Answer(pages::page(
                200,
                &flow.request_id(),
                "Recover administrator access",
                &form,
            )));
        }
        if head.method != "POST"
            || head.one("origin") != Some(&self.origin(&head.host))
            || head.all("sec-fetch-site").any(|s| s != Some("same-origin"))
            || head.one("content-type") != Some("application/x-www-form-urlencoded")
        {
            return Err(Code::OriginRefused.into());
        }
        self.count(flow, head, Counted::Recovery)?;
        let policy = flow.policy.as_deref().ok_or(Code::Unavailable)?;
        if !policy.is_open(flow.now) || self.unreadable().is_some() || flow.known == 0 {
            return Err(Code::Unavailable.into());
        }
        let hash = self.recovery_hash(flow, head)?;
        let id = match flow.read(StoreOp::RecoveryLookup { hash, at: flow.now })? {
            Answered::Recovery(Some(id)) => id,
            Answered::RecoveryLimited => return Err(Code::RateLimited.into()),
            Answered::Recovery(None) => return Err(Code::SignInFailed.into()),
            _ => return Err(Code::Unavailable.into()),
        };
        let person = Person {
            id: id.clone(),
            source: "local-admin".into(),
            ..Person::default()
        };
        let signed = self.signed_in(flow, policy, &person, None)?;
        let mut reply = if head.wants_a_page() {
            pages::page(
                200,
                &flow.request_id(),
                "You’re signed in",
                r#"<p>Your code was used and your previous sessions have ended.</p><p><a href="/.ever/admin/v1/recovery">Review recovery activity</a></p>"#,
            )
        } else {
            pages::json(200, &flow.request_id(), &json!({"recovered":true}))
        };
        reply.fields.extend(
            signed
                .fields
                .into_iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie")),
        );
        Ok(Decision::Answer(reply))
    }
}
