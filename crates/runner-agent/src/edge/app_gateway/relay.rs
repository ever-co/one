//! The link of the node's gateway (plan section 3, L6): the gateway has no way out (it is on
//! internal networks alone), so it asks One through the agent's socket. The agent carries each request on to One as it came and adds nothing:
//!
//! - only `GET` and `POST` under [`LINK_PATH`] go on, with a path and a query of plain characters (so
//!   that no `..` or escape turns it into another path at One); anything else is answered `404` here,
//!   and nothing is sent;
//! - only the field `ever-link` and `content-type` go with it; the length is the body's own, and
//!   `Host` is One's, which is the audience the gateway signs for;
//! - its client is its own: no token, cookie or certificate of the agent ever goes with a request.
//!   The gateway's signature is all that One gets;
//! - only the status, `content-type` and the body come back.
//!
//! A request waits at most [`RELAY_MOST`], longer than the gateway itself waits ([`LINK_WAIT_S`]), so
//! the gateway's own wait always ends first. A gateway gone wrong cannot tie up the agent: at most
//! [`RELAY_CONNECTIONS`] connections at once, each for one request, whose head must come within
//! [`HEAD_WAIT`] and whose body within [`BODY_WAIT`], before it takes one of [`RELAY_IN_FLIGHT`]
//! places. Plain `http` to One only on this computer (L6): reports and policies never cross a
//! network in clear.

use std::convert::Infallible;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ever_one_app_gateway_core::{LINK_FIELD, LINK_PATH, LINK_WAIT_S};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Body;
use hyper::header::CONTENT_TYPE;
use hyper::{Method, Request, Response, StatusCode};
use tokio_util::sync::CancellationToken;

/// What the relay waits beyond the gateway's own wait.
pub const RELAY_MARGIN: Duration = Duration::from_secs(15);
/// How long one request may take, there and back: longer than the gateway waits.
pub const RELAY_MOST: Duration = Duration::from_secs(LINK_WAIT_S).saturating_add(RELAY_MARGIN);
const _: () = assert!(RELAY_MOST.as_secs() > LINK_WAIT_S);
/// The most bytes of a request's body: a report (One takes at most 1 MiB).
pub const REQUEST_MOST: usize = 1024 * 1024;
/// The most bytes of an answer: a part (at most 1 MiB) with room.
pub const ANSWER_MOST: usize = 2 * 1024 * 1024;
/// The most requests carried at once. A gateway asks one question for the policy, its parts one by
/// one and a report a minute (two generations during a switch); each may hold a place for
/// [`RELAY_MOST`], so a gateway gone wrong cannot tie up the agent. One more is answered 503.
pub const RELAY_IN_FLIGHT: usize = 16;
/// The most connections of the gateway at once: one for each place, and as many again whose head or
/// body is still coming. One more is closed at once.
pub const RELAY_CONNECTIONS: usize = 2 * RELAY_IN_FLIGHT;
/// How long the head of a request may take to come; then its connection ends.
pub const HEAD_WAIT: Duration = Duration::from_secs(10);
/// How long the body of a request may take to come (408 after it). It is read before the request
/// takes a place, so a body that stalls holds none.
pub const BODY_WAIT: Duration = Duration::from_secs(20);
/// How long the gateway may take to read its answer once it comes.
pub const ANSWER_WAIT: Duration = Duration::from_secs(20);
/// How long one connection may last in all: its head, its body, One's answer and the answer's
/// write. A gateway that never reads its answer frees the connection's place after it.
pub const CONNECTION_MOST: Duration = HEAD_WAIT
    .saturating_add(BODY_WAIT)
    .saturating_add(RELAY_MOST)
    .saturating_add(ANSWER_WAIT);
/// The wait after a connection that could not be taken (out of files, say), so that it is no busy
/// loop.
const ACCEPT_AGAIN: Duration = Duration::from_millis(100);

/// Carries the gateway's requests on to One.
#[derive(Debug, Clone)]
pub struct Relay {
    /// One's origin, without a path.
    one: String,
    client: reqwest::Client,
    /// The places of the requests carried at once.
    room: Arc<tokio::sync::Semaphore>,
    /// [`HEAD_WAIT`] and [`BODY_WAIT`]; a test waits less.
    waits: (Duration, Duration),
    /// [`CONNECTION_MOST`]; a test waits less.
    whole: Duration,
}

impl Relay {
    /// The relay to One at `one` (`https://one.example.com`), with a client of its own.
    ///
    /// # Errors
    /// `one` is no origin, it is plain `http` to another computer, or the client cannot be made.
    pub fn new(one: &str) -> Result<Self, String> {
        let url = url::Url::parse(one).map_err(|e| format!("One's address: {e}"))?;
        let plain = matches!(url.scheme(), "https" | "http")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none();
        if !plain {
            return Err(format!("One's address `{one}` is not an origin"));
        }
        if url.scheme() == "http" && !on_this_computer(&url) {
            return Err(format!(
                "One's address `{one}` is plain http to another computer: the gateway's link \
                 goes there only over https (L6)"
            ));
        }
        let one = url.origin().ascii_serialization();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(RELAY_MOST)
            .build()
            .map_err(|e| format!("the link's client: {e}"))?;
        Ok(Self {
            one,
            client,
            room: Arc::new(tokio::sync::Semaphore::new(RELAY_IN_FLIGHT)),
            waits: (HEAD_WAIT, BODY_WAIT),
            whole: CONNECTION_MOST,
        })
    }

    /// The same with other waits for a request's head and body (tests).
    #[cfg(test)]
    pub(crate) const fn with_waits(mut self, head: Duration, body: Duration) -> Self {
        self.waits = (head, body);
        self
    }

    /// The same with another wait for a whole connection (tests).
    #[cfg(test)]
    pub(crate) const fn with_whole(mut self, whole: Duration) -> Self {
        self.whole = whole;
        self
    }

    /// The origin the gateway signs for: One's.
    #[must_use]
    pub fn audience(&self) -> &str {
        &self.one
    }

    /// Carries one request on and answers what One answered.
    pub async fn answer<B>(&self, request: Request<B>) -> Response<Full<Bytes>>
    where
        B: Body<Data = Bytes> + Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let method = request.method().clone();
        if method != Method::GET && method != Method::POST {
            return plain(StatusCode::NOT_FOUND);
        }
        let Some(target) = request
            .uri()
            .path_and_query()
            .map(|target| target.as_str().to_owned())
            .filter(|target| on_the_link(target))
        else {
            return plain(StatusCode::NOT_FOUND);
        };
        let field = request.headers().get(LINK_FIELD).cloned();
        let kind = request.headers().get(CONTENT_TYPE).cloned();
        // The body first, within its wait: one that stalls takes no place.
        let coming = Limited::new(request.into_body(), REQUEST_MOST).collect();
        let body = match tokio::time::timeout(self.waits.1, coming).await {
            Ok(Ok(body)) => body,
            Ok(Err(_)) => return plain(StatusCode::PAYLOAD_TOO_LARGE),
            Err(_) => return plain(StatusCode::REQUEST_TIMEOUT),
        };
        let Ok(_place) = Arc::clone(&self.room).try_acquire_owned() else {
            tracing::info!("app gateway: its link has too many requests at once");
            return plain(StatusCode::SERVICE_UNAVAILABLE);
        };
        let mut sent = self
            .client
            .request(method, format!("{}{target}", self.one))
            .body(body.to_bytes());
        if let Some(field) = field {
            sent = sent.header(LINK_FIELD, field);
        }
        if let Some(kind) = kind {
            sent = sent.header(CONTENT_TYPE, kind);
        }
        let answer = match sent.send().await {
            Ok(answer) => answer,
            Err(error) => {
                let status = if error.is_timeout() {
                    StatusCode::GATEWAY_TIMEOUT
                } else {
                    StatusCode::BAD_GATEWAY
                };
                tracing::info!(%status, "app gateway: One did not answer its link");
                return plain(status);
            }
        };
        let status = answer.status();
        let kind = answer.headers().get(CONTENT_TYPE).cloned();
        let Some(body) = read(answer).await else {
            return plain(StatusCode::BAD_GATEWAY);
        };
        let mut back = Response::new(Full::new(body));
        *back.status_mut() = status;
        if let Some(kind) = kind {
            back.headers_mut().insert(CONTENT_TYPE, kind);
        }
        back
    }
}

/// Whether the host of `url` is this computer: `localhost` or a loopback address.
fn on_this_computer(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// A target of the link: a path under [`LINK_PATH`] of letters, digits, `-`, `_`, `:` and `/`
/// without an empty segment, and a query of letters, digits, `=` and `&`.
fn on_the_link(target: &str) -> bool {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let Some(rest) = path.strip_prefix(LINK_PATH) else {
        return false;
    };
    let path_byte = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'/');
    let query_byte = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'=' | b'&');
    !rest.is_empty()
        && rest.bytes().all(path_byte)
        && rest.split('/').all(|segment| !segment.is_empty())
        && query.bytes().all(query_byte)
}

/// The body of One's answer, at most [`ANSWER_MOST`].
async fn read(mut answer: reqwest::Response) -> Option<Bytes> {
    let mut body = Vec::new();
    while let Some(chunk) = answer.chunk().await.ok()? {
        if body.len().saturating_add(chunk.len()) > ANSWER_MOST {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(Bytes::from(body))
}

fn plain(status: StatusCode) -> Response<Full<Bytes>> {
    let mut answer = Response::new(Full::new(Bytes::new()));
    *answer.status_mut() = status;
    answer
}

/// Serves one request of the gateway on `stream`: its head within [`HEAD_WAIT`] (from the
/// connection's first moment, a connection that sends nothing too), all of it within
/// [`CONNECTION_MOST`], and the connection ends after the answer (the gateway's link connects for
/// each request).
///
/// # Errors
/// The connection's, its head too slow among them; or it took longer than [`CONNECTION_MOST`].
pub async fn serve_connection<S>(stream: S, relay: Arc<Relay>) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let whole = relay.whole;
    let head_wait = relay.waits.0;
    let service = hyper::service::service_fn(move |request: Request<hyper::body::Incoming>| {
        let relay = relay.clone();
        async move { Ok::<_, Infallible>(relay.answer(request).await) }
    });
    let served = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(head_wait)
        .keep_alive(false)
        .serve_connection(hyper_util::rt::TokioIo::new(stream), service);
    match tokio::time::timeout(whole, served).await {
        Ok(served) => served.map_err(|e| e.to_string()),
        Err(_) => Err(format!("the connection took longer than {whole:?}")),
    }
}

/// The socket at `path`, which only the gateway's user `owner` may connect to (mode 0600). It is
/// bound under another name beside it, given its mode and owner there, and only then renamed onto
/// `path` (over a socket left by an earlier agent), so `path` never has another mode.
///
/// # Errors
/// It cannot be bound or given to the gateway's user.
pub fn bind(path: &Path, owner: u32) -> std::io::Result<tokio::net::UnixListener> {
    let next = path.with_extension("next");
    if let Err(e) = std::fs::remove_file(&next)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e);
    }
    let listener = tokio::net::UnixListener::bind(&next)?;
    std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o600))?;
    std::os::unix::fs::chown(&next, Some(owner), None)?;
    std::fs::rename(&next, path)?;
    Ok(listener)
}

/// Serves the gateway's connections on `listener` until `cancel`, at most [`RELAY_CONNECTIONS`] at
/// once: one more is closed as it comes.
pub async fn serve(
    listener: tokio::net::UnixListener,
    relay: Arc<Relay>,
    cancel: CancellationToken,
) {
    let connections = Arc::new(tokio::sync::Semaphore::new(RELAY_CONNECTIONS));
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    tokio::time::sleep(ACCEPT_AGAIN).await;
                    continue;
                };
                let Ok(place) = Arc::clone(&connections).try_acquire_owned() else {
                    tracing::info!("app gateway: its link has too many connections at once");
                    drop(stream);
                    continue;
                };
                let relay = relay.clone();
                tokio::spawn(async move {
                    if let Err(e) = serve_connection(stream, relay).await {
                        tracing::debug!(error = %e, "app gateway: a link connection ended");
                    }
                    drop(place);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests;
