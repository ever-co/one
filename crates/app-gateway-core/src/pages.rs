//! What the gateway says itself: every error of S2 section 6, as a page for a person and as JSON for a
//! program, and its few pages. Plain HTML, nothing from elsewhere (decision 65).

use crate::flow::Flow;
use crate::io::{Fields, Head, Reply};
use crate::text::{b64, html, sha256};

const STYLE: &str = "body{font:16px/1.5 system-ui,sans-serif;max-width:34rem;margin:12vh auto;padding:0 1rem;color:#1b1f24;background:#fff}\
h1{font-size:1.4rem}a{color:#1f5fd6}button{font:inherit;color:#fff;background:#1f5fd6;border:0;border-radius:.5rem;padding:.6rem 1rem}\
small{color:#59636e}:focus-visible{outline:3px solid #1f5fd6;outline-offset:2px}\
@media(prefers-color-scheme:dark){body{background:#14171a;color:#e6e9ec}a{color:#8ab4ff}small{color:#9aa4ae}}";

/// Every refusal the core knows: its status, the code of S2 section 6, what it says and what helps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Code {
    AppNotFound,
    AppGone,
    SignInRequired,
    SignInFailed,
    NoAccess,
    AppClosed,
    CrossAppDenied,
    OriginRefused,
    BadPath,
    BadCookie,
    NotFound,
    BadRequest,
    NotYourself,
    TooLarge,
    RateLimited,
    AppUnreachable,
    AppStarting,
    AppNotReady,
    AppReadOnly,
    AppTooSlow,
    PolicyRefused,
    Unavailable,
    ChangedMeanwhile,
    Fault,
}

impl Code {
    // One line each, to be read as the table that it is.
    #[rustfmt::skip]
    pub(crate) const fn parts(self) -> (u16, &'static str, &'static str, &'static str) {
        match self {
            Self::AppNotFound => (404, "app_not_found", "There is no app here.", "Check the address."),
            Self::AppGone => (410, "app_gone", "This app was removed.", "Ask the person who gave you the address."),
            Self::SignInRequired => (401, "sign_in_required", "Please sign in.", "Open the app in your browser and sign in."),
            Self::SignInFailed => (400, "sign_in_failed", "The sign-in did not work.", "Open the app again and sign in once more."),
            Self::NoAccess => (403, "no_access", "You have no access to this app.", "Ask an administrator of the app."),
            Self::AppClosed => (403, "app_closed", "This app is closed for now.", "Ask an administrator of the app."),
            Self::CrossAppDenied => (403, "cross_app_denied", "The other app may not do this here.", "An administrator can connect the two apps."),
            Self::OriginRefused => (403, "origin_refused", "The page you came from may not do this here.", "Open the app itself and try again."),
            Self::BadPath => (400, "bad_path", "This address has a form that is not accepted.", "Check the address."),
            Self::BadCookie => (400, "bad_cookie", "The browser sent a sign-in cookie twice.", "Delete the cookies of this site and sign in again."),
            Self::NotFound => (404, "not_found", "There is nothing here.", "Check the address."),
            Self::BadRequest => (400, "bad_request", "The request has a form that is not accepted.", "Check what was sent."),
            Self::NotYourself => (400, "bad_request", "Nobody can remove themself.", "Ask another administrator to do it."),
            Self::TooLarge => (413, "too_large", "This is more than is accepted here.", "Send less at once."),
            Self::RateLimited => (429, "rate_limited", "Too many tries.", "Wait a minute and try again."),
            Self::AppUnreachable => (502, "app_unreachable", "The app does not answer.", "Try again in a moment."),
            Self::AppStarting => (503, "app_starting", "The app is starting.", "Try again in a moment."),
            Self::AppNotReady => (503, "app_not_ready", "The app is not set up yet.", "Ask an administrator of the app."),
            Self::AppReadOnly => (503, "app_read_only", "The app takes no changes right now.", "Try again later."),
            Self::AppTooSlow => (504, "app_too_slow", "The app took too long.", "Try again in a moment."),
            Self::PolicyRefused => (503, "policy_refused", "The gateway does not know yet who may come in.", "Try again in a moment."),
            Self::Unavailable => (503, "gateway_unavailable", "The gateway cannot answer right now.", "Try again in a moment."),
            Self::ChangedMeanwhile => (409, "changed_meanwhile", "Somebody changed this at the same moment.", "Look again, and decide once more."),
            Self::Fault => (500, "gateway_fault", "Something went wrong in the gateway.", "Try again, and tell an administrator if it stays."),
        }
    }

    /// Seconds after which trying again makes sense.
    const fn retry_after(self) -> Option<&'static str> {
        match self {
            Self::AppStarting | Self::PolicyRefused | Self::Unavailable => Some("5"),
            Self::RateLimited | Self::AppReadOnly => Some("60"),
            _ => None,
        }
    }

    pub(crate) const fn code(self) -> &'static str {
        self.parts().1
    }
}

/// The fields of every answer the gateway makes itself.
///
/// `Referrer-Policy` is not `no-referrer`: with it a browser sends `Origin: null` with the form of the
/// page, and the check of decision 79 would refuse the gateway's own pages.
fn own_fields(request: &str, kind: &str) -> Fields {
    let fields = [
        ("Content-Type", kind),
        ("Cache-Control", "no-store"),
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "same-origin"),
        ("X-Ever-Request-Id", request),
    ];
    fields
        .map(|(name, value)| (name.to_owned(), value.into()))
        .into()
}

/// A refusal, for a person or for a program. `readable` lets the page of another origin read it, where
/// the app's rules allow that.
pub(crate) fn refuse(
    code: Code,
    request: &str,
    page: bool,
    readable: Vec<(&'static str, String)>,
) -> Reply {
    let (status, name, message, help) = code.parts();
    let mut reply = if page {
        self::page(
            status,
            request,
            message,
            &format!(
                "<p>{}</p><p><small>{name} &middot; {request}</small></p>",
                html(help)
            ),
        )
    } else {
        let error = serde_json::json!({ "error": { "code": name, "message": message, "requestId": request, "help": help } });
        Reply {
            status,
            fields: own_fields(request, "application/json"),
            body: error.to_string(),
        }
    };
    if let Some(seconds) = code.retry_after() {
        reply.fields.push(("Retry-After".into(), seconds.into()));
    }
    reply.fields.extend(
        readable
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.into())),
    );
    reply
}

/// Why a shell could not carry a request to a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unanswered {
    /// The head is not one that the shell's strict parser reads: `bad_request`.
    Head,
    /// No decision could be had, as when the store is away: `gateway_unavailable`.
    Away,
}

/// What a shell answers then, in the words of S2 section 6. `head` is the request when it could be read; a
/// person who reads the answer gets a page.
#[must_use]
pub fn unanswered(why: Unanswered, request: &str, head: Option<&Head>) -> Reply {
    let code = match why {
        Unanswered::Head => Code::BadRequest,
        Unanswered::Away => Code::Unavailable,
    };
    refuse(
        code,
        request,
        head.is_some_and(Head::wants_a_page),
        Vec::new(),
    )
}

/// A page. `inside` is HTML.
pub(crate) fn page(status: u16, request: &str, title: &str, inside: &str) -> Reply {
    styled_page(status, request, title, inside, STYLE)
}

/// Keep every character visible on narrow screens without inserting
/// whitespace into a selected code. Only this page needs that rule.
pub(crate) fn recovery_codes(request: &str, inside: &str) -> Reply {
    let style = [STYLE, "ol code{overflow-wrap:anywhere;user-select:all}"].concat();
    styled_page(200, request, "Save your recovery codes", inside, &style)
}

fn styled_page(status: u16, request: &str, title: &str, inside: &str, style: &str) -> Reply {
    let title = html(title);
    let mut fields = own_fields(request, "text/html; charset=utf-8");
    let policy = format!(
        "default-src 'none'; style-src 'sha256-{}'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        csp_hash(style)
    );
    fields.push(("Content-Security-Policy".into(), policy.into()));
    fields.push(("X-Frame-Options".into(), "DENY".into()));
    fields.push(("Cross-Origin-Opener-Policy".into(), "same-origin".into()));
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
         <title>{title}</title><style>{style}</style></head><body><main><h1>{title}</h1>{inside}</main></body></html>"
    );
    Reply {
        status,
        fields,
        body,
    }
}

/// A content policy names a hash in ordinary base64, with its padding.
fn csp_hash(text: &str) -> String {
    let mut out = b64(&sha256(text).0).replace('-', "+").replace('_', "/");
    out.push('=');
    out
}

/// One optional, hash-pinned enhancement on the first-claim page. The form
/// works without it, including in browsers with scripts disabled.
pub(crate) fn invitation(request: &str, fingerprint: &str) -> Reply {
    const SCRIPT: &str = "if(/^#[A-Za-z0-9_-]{80,160}$/.test(location.hash)){document.getElementById('invite').value=location.hash.slice(1);history.replaceState(null,'',location.pathname)}";
    let mut reply = page(
        200,
        request,
        "Set up your app gateway",
        &format!(
            r#"<p>Check that this workspace key matches the fingerprint your installer gave you.</p>
        <p><code>{}</code></p>
        <form action="/.ever/claim" method="post" autocomplete="off">
        <label for="invite">Invitation code</label>
        <p id="help">If this field is empty, paste the part of your link after the # sign.</p>
        <input id="invite" type="password" aria-describedby="help" name="invite" autocomplete="off" required maxlength="160">
        <p><button>Become the first administrator</button></p></form><script>{SCRIPT}</script>"#,
            html(fingerprint)
        ),
    );
    if let Some((_, value)) = reply
        .fields
        .iter_mut()
        .find(|(name, _)| name == "Content-Security-Policy")
    {
        *value = format!(
            "{}; script-src 'sha256-{}'",
            value.text().unwrap_or_default(),
            csp_hash(SCRIPT)
        )
        .into();
    }
    reply
}

/// JSON of the gateway itself.
pub(crate) fn json(status: u16, request: &str, body: &serde_json::Value) -> Reply {
    Reply {
        status,
        fields: own_fields(request, "application/json"),
        body: body.to_string(),
    }
}

/// The browser goes on to another address.
pub(crate) fn redirect(flow: &Flow, status: u16, to: &str) -> Reply {
    let mut fields = own_fields(&flow.request_id(), "text/plain; charset=utf-8");
    fields.push(("Location".into(), to.into()));
    Reply {
        status,
        fields,
        body: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_names_everything_once_and_loads_nothing() {
        let reply = refuse(Code::NoAccess, "req_1", true, Vec::new());
        assert_eq!(reply.status, 403);
        assert!(reply.body.contains("no_access") && reply.body.contains("req_1"));
        for foreign in ["http:", "https:", "//", "src=", "<script", "@import"] {
            assert!(!reply.body.contains(foreign), "{foreign}");
        }
        let field = |name: &str| {
            reply
                .fields
                .iter()
                .find(|(n, _)| n == name)
                .and_then(|(_, v)| v.text())
                .unwrap()
        };
        let policy = field("Content-Security-Policy");
        assert!(
            policy.contains("frame-ancestors 'none'") && !policy.contains("unsafe"),
            "{policy}"
        );
        assert_ne!(
            field("Referrer-Policy"),
            "no-referrer",
            "the forms of our pages would lose their origin"
        );
    }

    /// Computed with another program over the style sheet as it stands between the tags.
    #[test]
    fn the_style_sheet_has_the_form_of_hash_a_browser_compares() {
        let hash = csp_hash("body{}");
        assert_eq!(hash, "fJgEClQWV1hGkK4qHMO0KotTsVnMYMXTq7/suurGyUo=");
    }

    #[test]
    fn a_program_gets_json_with_the_four_facts() {
        let reply = refuse(
            Code::RateLimited,
            "req_1",
            false,
            vec![("Vary", "Origin".into())],
        );
        let body: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
        for key in ["code", "message", "requestId", "help"] {
            assert!(body["error"][key].is_string(), "{key}");
        }
        assert!(
            reply
                .fields
                .iter()
                .any(|(n, v)| n == "Retry-After" && v.text() == Some("60"))
        );
        assert!(reply.fields.iter().any(|(n, _)| n == "Vary"));
    }
}
