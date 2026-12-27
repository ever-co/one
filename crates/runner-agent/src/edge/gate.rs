//! The `platform` gate on the node (spec 027 / H06 decision 4a).
//!
//! The proxy asks the agent, over a socket in the run directory, whether each request at a gated
//! route passes: a forward-auth request to [`CHECK_PATH`] naming the route ([`ROUTE_HEADER`]),
//! the host and the path asked for, with the request's cookies. The agent answers from a cache
//! of positive verdicts kept [`VERDICTS_FOR`] per route and token, so a link that drops does not
//! sign people out, else asks One (`edge.gate`). In: `200`, naming the account. Not signed in:
//! `302` to One's sign-in, clearing a stale cookie. Signed in without access: `403`, saying why.
//!
//! The browser that comes back from signing in reaches [`CALLBACK_PATH`] on the app's host,
//! which the proxy hands to the agent too. The agent trades its one-time code for the host's
//! token (`edge.gate_session`), sets it as a host-only cookie and sends the browser on, to a
//! path on that host only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ever_one_node_proto::runtime::{
    EDGE_GATE, EDGE_GATE_SESSION, GateAnswer, GateAsk, GateSessionAnswer, GateSessionAsk,
};

use crate::link::Asker;

/// The host cookie that carries the gate's token.
pub const COOKIE: &str = "ever_gate";

/// Where the proxy asks whether a request passes.
pub const CHECK_PATH: &str = "/.ever/gate";

/// Where a browser comes back from signing in, on the app's host.
pub const CALLBACK_PATH: &str = "/.ever/auth/callback";

/// The node route a check is for.
pub const ROUTE_HEADER: &str = "x-ever-route";

/// The host asked for, as the proxy saw it.
pub const HOST_HEADER: &str = "x-forwarded-host";

/// The path and query asked for, as the proxy saw them.
pub const URI_HEADER: &str = "x-forwarded-uri";

/// The account a passing request is in, for the app.
pub const ACCOUNT_HEADER: &str = "x-ever-account";

/// How long a positive verdict is kept.
pub const VERDICTS_FOR: Duration = Duration::from_secs(60);

/// Verdicts kept at most; the oldest go first past it.
const KEPT_AT_MOST: usize = 10_000;

/// The agent's answer to the proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// The status.
    pub status: u16,
    /// The headers.
    pub headers: Vec<(&'static str, String)>,
    /// The body (a small page, or nothing).
    pub body: String,
}

impl Reply {
    /// The value of header `name`, if set.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// The gate's verdicts and sign-ins on a node.
pub struct Gate {
    asker: Arc<dyn Asker>,
    /// Positive verdicts, by route and the token's digest: when, and for which account.
    verdicts: Mutex<HashMap<(String, String), (Instant, String)>>,
}

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gate").finish_non_exhaustive()
    }
}

impl Gate {
    /// A gate asking One through `asker`.
    #[must_use]
    pub fn new(asker: Arc<dyn Asker>) -> Self {
        Self {
            asker,
            verdicts: Mutex::new(HashMap::new()),
        }
    }

    /// Whether a request at `route` on `host` for `uri` passes, with its `cookies` header.
    pub async fn check(&self, route: &str, host: &str, uri: &str, cookies: Option<&str>) -> Reply {
        let token = cookies.and_then(|c| cookie(c, COOKIE));
        let key = token.map(|t| (route.to_owned(), digest(t)));
        if let Some(account) = key.as_ref().and_then(|k| self.kept(k)) {
            return allow(&account);
        }
        let ask = GateAsk {
            route: route.to_owned(),
            host: host.to_owned(),
            uri: uri.to_owned(),
            token: token.map(str::to_owned),
        };
        let answer = match self
            .asker
            .ask(EDGE_GATE, serde_json::to_value(&ask).unwrap_or_default())
            .await
        {
            Ok(value) => serde_json::from_value::<GateAnswer>(value).ok(),
            Err(e) => {
                tracing::warn!(route, error = %e, "gate: One did not answer");
                return page(
                    503,
                    "Sign-in is unavailable",
                    "This app's sign-in could not reach its platform. Try again in a moment.",
                );
            }
        };
        match answer {
            Some(GateAnswer {
                allow: true,
                account,
                ..
            }) => {
                let account = account.unwrap_or_default();
                if let Some(key) = key {
                    self.keep(key, account.clone());
                }
                allow(&account)
            }
            Some(GateAnswer {
                location: Some(location),
                ..
            }) => {
                let mut headers = vec![
                    ("location", location),
                    ("cache-control", "no-store".to_owned()),
                ];
                // A token that no longer passes is cleared, so the browser signs in afresh.
                if token.is_some() {
                    headers.push(("set-cookie", clear_cookie()));
                }
                Reply {
                    status: 302,
                    headers,
                    body: String::new(),
                }
            }
            Some(GateAnswer {
                reason: Some(reason),
                ..
            }) => page(403, "No access to this app", &reason),
            _ => page(
                502,
                "Sign-in is unavailable",
                "This app's sign-in got an answer it could not read. Try again in a moment.",
            ),
        }
    }

    /// The browser back from signing in to `host`, with the callback's `query`: the host's
    /// cookie, and on to the path it asked for.
    pub async fn callback(&self, host: &str, query: &str) -> Reply {
        let mut code = None;
        let mut back = None;
        for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "return" => back = Some(v.into_owned()),
                _ => {}
            }
        }
        let Some(code) = code else {
            return page(
                400,
                "This sign-in link is incomplete",
                "Open the app again to sign in.",
            );
        };
        let back = back
            .as_deref()
            .and_then(safe_return)
            .unwrap_or("/")
            .to_owned();
        let ask = GateSessionAsk {
            host: host.to_owned(),
            code,
        };
        let session = match self
            .asker
            .ask(
                EDGE_GATE_SESSION,
                serde_json::to_value(&ask).unwrap_or_default(),
            )
            .await
        {
            Ok(value) => serde_json::from_value::<GateSessionAnswer>(value).ok(),
            Err(e) => {
                tracing::debug!(host, error = %e, "gate: the sign-in was not traded");
                None
            }
        };
        let Some(session) = session else {
            return page(
                403,
                "This sign-in link has expired",
                "It was used already, or is older than a minute. Open the app again to sign in.",
            );
        };
        Reply {
            status: 302,
            headers: vec![
                ("location", back),
                (
                    "set-cookie",
                    format!(
                        "{COOKIE}={}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Lax",
                        session.token, session.max_age_s
                    ),
                ),
                ("cache-control", "no-store".to_owned()),
            ],
            body: String::new(),
        }
    }

    fn kept(&self, key: &(String, String)) -> Option<String> {
        let verdicts = self.verdicts.lock().unwrap_or_else(PoisonError::into_inner);
        verdicts
            .get(key)
            .filter(|(at, _)| at.elapsed() < VERDICTS_FOR)
            .map(|(_, account)| account.clone())
    }

    fn keep(&self, key: (String, String), account: String) {
        let mut verdicts = self.verdicts.lock().unwrap_or_else(PoisonError::into_inner);
        verdicts.retain(|_, (at, _)| at.elapsed() < VERDICTS_FOR);
        if verdicts.len() >= KEPT_AT_MOST
            && let Some(oldest) = verdicts
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
        {
            verdicts.remove(&oldest);
        }
        verdicts.insert(key, (Instant::now(), account));
    }
}

/// The value of cookie `name` in a `Cookie` header.
fn cookie<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
}

/// A token's digest: the cache holds no token.
fn digest(token: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, token.as_bytes())
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut out, b| {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// A path on the host itself: one leading `/`, no control character and no backslash (browsers
/// read `\` as `/` and drop tabs, so either could leave the host).
fn safe_return(path: &str) -> Option<&str> {
    let ok = path.starts_with('/')
        && !path.starts_with("//")
        && path.len() <= 2048
        && !path.chars().any(|c| c.is_control() || c == '\\');
    ok.then_some(path)
}

fn allow(account: &str) -> Reply {
    Reply {
        status: 200,
        headers: vec![(ACCOUNT_HEADER, account.to_owned())],
        body: String::new(),
    }
}

fn clear_cookie() -> String {
    format!("{COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax")
}

/// A small page: never cached, never indexed, nothing from elsewhere.
fn page(status: u16, title: &str, text: &str) -> Reply {
    Reply {
        status,
        headers: vec![
            ("content-type", "text/html; charset=utf-8".to_owned()),
            ("cache-control", "no-store".to_owned()),
            ("x-robots-tag", "noindex".to_owned()),
        ],
        body: format!(
            "<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" \
             content=\"width=device-width\"><title>{t}</title><body style=\"font-family:\
             system-ui,sans-serif;max-width:32rem;margin:4rem auto;padding:0 1rem\"><h1 \
             style=\"font-size:1.25rem\">{t}</h1><p>{x}</p></body>",
            t = escape(title),
            x = escape(text)
        ),
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Serves one connection of the proxy (HTTP/1.1) with `gate`: checks at [`CHECK_PATH`],
/// sign-ins back at [`CALLBACK_PATH`], `404` for anything else.
///
/// # Errors
/// The connection's.
pub async fn serve_connection<S>(stream: S, gate: Arc<Gate>) -> Result<(), hyper::Error>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service =
        hyper::service::service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
            let gate = gate.clone();
            async move {
                let reply = answer(&gate, &request).await;
                let mut response = hyper::Response::builder().status(reply.status);
                for (name, value) in &reply.headers {
                    response = response.header(*name, value);
                }
                Ok::<_, std::convert::Infallible>(
                    response
                        .body(http_body_util::Full::new(bytes::Bytes::from(reply.body)))
                        .unwrap_or_default(),
                )
            }
        });
    hyper::server::conn::http1::Builder::new()
        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
        .await
}

async fn answer<B>(gate: &Gate, request: &hyper::Request<B>) -> Reply {
    let header = |name: &str| {
        request
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let host = header(HOST_HEADER)
        .or_else(|| header("host"))
        .unwrap_or_default();
    let host = host
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match request.uri().path() {
        CHECK_PATH => {
            let Some(route) = header(ROUTE_HEADER) else {
                return page(400, "Not a gate check", "The proxy did not name the route.");
            };
            let uri = header(URI_HEADER).unwrap_or_else(|| "/".to_owned());
            gate.check(&route, &host, &uri, header("cookie").as_deref())
                .await
        }
        CALLBACK_PATH => {
            gate.callback(&host, request.uri().query().unwrap_or_default())
                .await
        }
        _ => page(404, "Not found", "Nothing is served here."),
    }
}

/// Listens on `path` until `cancel`, serving the proxy's gate requests with `gate`. Listening
/// before the proxy loads a state, so the first gated request finds it.
///
/// # Errors
/// The socket could not be bound.
#[cfg(unix)]
pub async fn listen(
    path: std::path::PathBuf,
    gate: Arc<Gate>,
    cancel: tokio_util::sync::CancellationToken,
) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A socket left by an earlier agent would refuse the bind.
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path)?;
    loop {
        tokio::select! {
            () = cancel.cancelled() => return Ok(()),
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    continue;
                };
                let gate = gate.clone();
                tokio::spawn(async move {
                    if let Err(e) = serve_connection(stream, gate).await {
                        tracing::debug!(error = %e, "gate: a proxy connection ended");
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests;
