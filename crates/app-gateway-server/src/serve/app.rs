//! The way to the app and back (S2 section 2, step 10): the request goes on as the core wrote it, the body
//! streamed as it comes; the answer comes back streamed too, its fields as the core judges them.

use std::error::Error;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

mod probe;
pub(crate) use probe::execute;

use bytes::Bytes;
use ever_one_app_gateway_core::{Fields, Forward, Trouble, Unanswered, Upstream, unanswered};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt as _, Empty};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::client::conn::http1::SendRequest;
use hyper::http::{HeaderName, HeaderValue, Method, Request, Response, StatusCode, header};
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use super::open::{Checked, carry, watch};
use super::pool::Back;
use super::{Apps, Ctx, Out, reply};

/// The request body as it goes to the app.
pub(crate) type Sent = UnsyncBoxBody<Bytes, Box<dyn Error + Send + Sync>>;

/// Fields that belong to one connection (RFC 9110, section 7.6.1). Those of the request were taken off by
/// the core (S2 section 2, step 2); these are taken off the app's answer.
const OF_ONE_CONNECTION: [&str; 7] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Carries the request to the app and its answer back. `upgrade` is the caller's side of a WebSocket that the
/// core let through.
pub(crate) async fn forward(
    ctx: &Arc<Ctx>,
    forward: Forward,
    body: Option<Incoming>,
    upgrade: Option<OnUpgrade>,
) -> Response<Out> {
    let rules = forward.rules.clone();
    let trouble = |what: Trouble| {
        tracing::debug!(?what, app = %forward.open.app, "the app gave no answer");
        reply(ctx.shell.trouble(&rules, what))
    };
    let Some(way) = way(ctx, &forward.to) else {
        return trouble(Trouble::Unreachable);
    };
    let at = way.to_string();
    let stalled = Arc::new(AtomicBool::new(false));
    let paced = body.map(|body| Paced::new(body, ctx.limits.body_idle, Arc::clone(&stalled)));
    let request = match request(&forward, paced, upgrade.is_some(), ctx.worker.as_ref()) {
        Ok(request) => request,
        Err(error) => {
            tracing::error!(%error, "the core wrote a request that cannot be sent");
            return trouble(Trouble::Unreachable);
        }
    };
    let asked = tokio::time::timeout(ctx.limits.answer_time, ask(ctx, &way, &at, request));
    let (send, mut answer) = match asked.await {
        Err(_) => return trouble(Trouble::TooSlow),
        Ok(Err(_)) if stalled.load(Ordering::SeqCst) => return stopped(ctx),
        Ok(Err(what)) => return trouble(what),
        Ok(Ok(asked)) => asked,
    };
    let switched = answer.status() == StatusCode::SWITCHING_PROTOCOLS;
    if switched && upgrade.is_none() {
        // Nobody asked to leave HTTP: the connection would carry what the core never checked.
        tracing::warn!(app = %forward.open.app, "the app switched protocols unasked");
        return trouble(Trouble::Unreachable);
    }
    let socket = upgrade.filter(|_| switched);
    let fields = fields_of(answer.headers());
    let fields = ctx.shell.answer(&rules, &fields);
    let mut back = Response::builder().status(answer.status());
    if ctx.local_process {
        back = back
            .header("content-security-policy", super::local::CSP)
            .header("referrer-policy", "no-referrer")
            .header("cache-control", "no-store")
            .header("cross-origin-resource-policy", "same-origin");
    }
    for (name, value) in &fields {
        if ctx.local_process
            && ![
                "content-type",
                "content-encoding",
                "content-language",
                "content-disposition",
                "etag",
                "last-modified",
                "vary",
                "allow",
            ]
            .iter()
            .any(|allowed| name.eq_ignore_ascii_case(allowed))
        {
            continue;
        }
        if let Some((name, value)) = field(name, value) {
            back = back.header(name, value);
        }
    }
    if let Some(person) = socket {
        let app = hyper::upgrade::on(&mut answer);
        let watched = watch(ctx, forward.open);
        ctx.tasks.spawn(async move {
            let (person, app) = tokio::join!(person, app);
            match (person, app) {
                (Ok(person), Ok(app)) => {
                    if let Err(ended) =
                        carry(TokioIo::new(person), TokioIo::new(app), watched).await
                    {
                        tracing::debug!(%ended, "a WebSocket was ended");
                    }
                }
                (person, app) => {
                    tracing::debug!(
                        person = person.is_ok(),
                        app = app.is_ok(),
                        "a WebSocket did not open"
                    );
                }
            }
        });
        let back = back
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket");
        return back
            .body(Empty::new().map_err(Into::into).boxed_unsync())
            .unwrap_or_else(|_| failed());
    }
    let (_, body) = answer.into_parts();
    let kept = Back::new(Arc::clone(&ctx.pool), at, send, stalled);
    let body = Checked::new(body, watch(ctx, forward.open), kept).boxed_unsync();
    back.body(body).unwrap_or_else(|_| failed())
}

/// Sends the request on a kept connection, or on a new one when none is kept or the kept one closed before
/// the request went out; the connection comes back with the answer.
async fn ask(
    ctx: &Ctx,
    way: &Way,
    at: &str,
    request: Request<Sent>,
) -> Result<(SendRequest<Sent>, Response<Incoming>), Trouble> {
    let request = if let Some(mut send) = ctx.pool.take(at) {
        match send.try_send_request(request).await {
            Ok(answer) => return Ok((send, answer)),
            Err(mut error) => {
                let Some(request) = error.take_message() else {
                    tracing::debug!(error = %error.error(), "no answer on a kept connection");
                    return Err(Trouble::Unreachable);
                };
                request
            }
        }
    } else {
        request
    };
    let mut send = open(ctx, way).await?;
    match send.send_request(request).await {
        Ok(answer) => Ok((send, answer)),
        Err(error) => {
            tracing::debug!(%error, "no answer that can be read");
            Err(Trouble::Unreachable)
        }
    }
}

/// A new connection to the app, its head limited (TM-21), driven by a task of the program.
async fn open(ctx: &Ctx, way: &Way) -> Result<SendRequest<Sent>, Trouble> {
    let io = connect(ctx, way).await?;
    let mut builder = hyper::client::conn::http1::Builder::new();
    builder
        .max_header_size(ctx.limits.answer_head_bytes)
        .max_headers(ctx.limits.answer_head_fields);
    let (send, connection) = match builder.handshake(TokioIo::new(io)).await {
        Ok(handshake) => handshake,
        Err(error) => {
            tracing::debug!(%error, "no HTTP with the app");
            return Err(Trouble::Unreachable);
        }
    };
    let cut = ctx.cut.clone();
    ctx.tasks.spawn(async move {
        tokio::select! {
            done = connection.with_upgrades() => {
                if let Err(error) = done {
                    tracing::debug!(%error, "the connection to the app ended");
                }
            }
            () = cut.cancelled() => {}
        }
    });
    Ok(send)
}

/// The answer to a request whose body stopped coming: the core's words for a request that was not read
/// whole, and the connection closes.
fn stopped(ctx: &Ctx) -> Response<Out> {
    tracing::debug!("a request body stopped coming; the request ends");
    let mut stopped = reply(unanswered(Unanswered::Head, &ctx.request_id(), None));
    stopped
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    stopped
}

/// Why a request body was cut.
#[derive(Debug, thiserror::Error)]
#[error("no byte of the request body came for {0:?}")]
struct Stalled(Duration);

/// The request body, as it comes, cut when no byte of it came for [`super::Limits::body_idle`] while the
/// app waited for one. The wait counts only while the body is asked for: an app that reads slowly is not
/// the person's fault.
struct Paced {
    body: Incoming,
    idle: Duration,
    wait: Pin<Box<tokio::time::Sleep>>,
    waiting: bool,
    stalled: Arc<AtomicBool>,
}

impl Paced {
    fn new(body: Incoming, idle: Duration, stalled: Arc<AtomicBool>) -> Self {
        Self {
            body,
            idle,
            wait: Box::pin(tokio::time::sleep(idle)),
            waiting: false,
            stalled,
        }
    }
}

impl Body for Paced {
    type Data = Bytes;
    type Error = Box<dyn Error + Send + Sync>;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        if let Poll::Ready(frame) = Pin::new(&mut this.body).poll_frame(cx) {
            this.waiting = false;
            return Poll::Ready(frame.map(|frame| frame.map_err(Into::into)));
        }
        if !this.waiting {
            this.waiting = true;
            let until = tokio::time::Instant::now() + this.idle;
            this.wait.as_mut().reset(until);
        }
        if this.wait.as_mut().poll(cx).is_ready() {
            this.stalled.store(true, Ordering::SeqCst);
            return Poll::Ready(Some(Err(Stalled(this.idle).into())));
        }
        Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// The request as the app gets it.
fn request(
    forward: &Forward,
    body: Option<Paced>,
    upgrade: bool,
    worker: Option<&super::LocalWorker>,
) -> Result<Request<Sent>, hyper::http::Error> {
    let mut target = forward.path.clone();
    if let Some(query) = &forward.query {
        target.push('?');
        target.push_str(query);
    }
    let method = Method::from_bytes(forward.open.method.as_bytes())?;
    let mut request = Request::builder()
        .method(method)
        .uri(target)
        .header(header::HOST, forward.host.as_str());
    for (name, value) in &forward.fields {
        if let Some((name, value)) = field(name, value) {
            request = request.header(name, value);
        } else {
            tracing::warn!(field = name, "a field that cannot be sent is left out");
        }
    }
    if upgrade {
        request = request.header(header::CONNECTION, "upgrade");
    }
    let body = match body {
        Some(body) => body.boxed_unsync(),
        None => Empty::new().map_err(|never| match never {}).boxed_unsync(),
    };
    let mut request = request.body(body)?;
    if let Some(worker) = worker {
        request.headers_mut().insert(
            ever_one_app_gateway_core::LOCAL_WORKER_FIELD,
            worker.key.clone(),
        );
    }
    Ok(request)
}

/// The fields of the app's answer without those of one connection. For a WebSocket the two that open it
/// are written again.
fn fields_of(headers: &hyper::http::HeaderMap) -> Fields {
    let named: Vec<String> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect();
    let mut fields = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let name = name.as_str();
        if OF_ONE_CONNECTION.contains(&name) || named.iter().any(|named| named == name) {
            continue;
        }
        fields.push((name.to_owned(), value.as_bytes().into()));
    }
    fields
}

/// A field as the HTTP library takes it; nothing when it cannot be written.
pub(crate) fn field(
    name: &str,
    value: &ever_one_app_gateway_core::FieldValue,
) -> Option<(HeaderName, HeaderValue)> {
    let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
    let value = HeaderValue::from_bytes(&value.0).ok()?;
    Some((name, value))
}

/// The way to an app.
enum Way {
    /// A host and port.
    Tcp(String, u16),
    /// The edge proxy's inner listener (decision 8).
    #[cfg(unix)]
    Socket(std::path::PathBuf),
}

impl std::fmt::Display for Way {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp(host, port) => write!(out, "{host}:{port}"),
            #[cfg(unix)]
            Self::Socket(path) => write!(out, "unix:{}", path.display()),
        }
    }
}

/// Where the app is. Only ports and services are ways of this form; the core refuses a document with
/// another one (decision 1, [`ever_one_app_gateway_core::Reach`]).
fn way(ctx: &Ctx, to: &Upstream) -> Option<Way> {
    match (to, &ctx.apps) {
        (Upstream::Port(port), Apps::Host(host)) => Some(Way::Tcp(host.clone(), *port)),
        #[cfg(unix)]
        (Upstream::Port(_), Apps::Inner(path)) => Some(Way::Socket(path.clone())),
        (Upstream::Service(address), _) => {
            service(address).map(|(host, port)| Way::Tcp(host, port))
        }
        (Upstream::Inner(_) | Upstream::Binding(_), _) => None,
    }
}

/// A connection to an app, over a port or a local socket.
enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

/// A connection to the app within [`super::Limits::connect`].
async fn connect(ctx: &Ctx, way: &Way) -> Result<Stream, Trouble> {
    let opened = match way {
        Way::Tcp(host, port) => {
            let opened = TcpStream::connect((host.as_str(), *port));
            match tokio::time::timeout(ctx.limits.connect, opened).await {
                Ok(Ok(stream)) => {
                    if let Err(error) = stream.set_nodelay(true) {
                        tracing::debug!(%error, "no TCP_NODELAY to the app");
                    }
                    Ok(Ok(Stream::Tcp(stream)))
                }
                Ok(Err(error)) => Ok(Err(error)),
                Err(late) => Err(late),
            }
        }
        #[cfg(unix)]
        Way::Socket(path) => {
            let opened = tokio::net::UnixStream::connect(path);
            tokio::time::timeout(ctx.limits.connect, opened)
                .await
                .map(|opened| opened.map(Stream::Unix))
        }
    };
    match opened {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(error)) => {
            tracing::debug!(%error, %way, "no connection to the app");
            Err(Trouble::Unreachable)
        }
        Err(_) => Err(Trouble::Unreachable),
    }
}

/// `http://<name>.<namespace>:<port>`, the address of an app's service in a cluster.
fn service(address: &str) -> Option<(String, u16)> {
    let rest = address.strip_prefix("http://")?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = rest.rsplit_once(':')?;
    if host.is_empty() || host.contains(['/', '@']) {
        return None;
    }
    Some((host.to_owned(), port.parse().ok()?))
}

/// What is answered when an answer cannot be built from what the core and the app gave.
fn failed() -> Response<Out> {
    let mut failed = Response::new(Empty::new().map_err(Into::into).boxed_unsync());
    *failed.status_mut() = StatusCode::BAD_GATEWAY;
    failed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_is_named_by_its_address() {
        assert_eq!(
            service("http://notes.wks-1:8080"),
            Some(("notes.wks-1".to_owned(), 8080))
        );
        assert_eq!(
            service("http://notes.wks-1:8080/"),
            Some(("notes.wks-1".to_owned(), 8080))
        );
        assert_eq!(service("https://notes.wks-1:8080"), None);
        assert_eq!(service("http://ada@notes:80"), None);
        assert_eq!(service("http://notes"), None);
    }

    #[test]
    fn the_fields_of_one_connection_stay_behind() {
        let mut headers = hyper::http::HeaderMap::new();
        headers.insert("connection", HeaderValue::from_static("close, x-private"));
        headers.insert("x-private", HeaderValue::from_static("1"));
        headers.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        headers.insert("transfer-encoding", HeaderValue::from_static("chunked"));
        headers.insert("content-type", HeaderValue::from_static("text/plain"));
        let kept = fields_of(&headers);
        let names: Vec<&str> = kept.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["content-type"]);
    }
}
