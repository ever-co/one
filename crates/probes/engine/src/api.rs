//! The engine's API as the probe reads it: [`EngineApi`], and [`SocketEngine`], which speaks a
//! minimal HTTP over the engine's Unix socket.
//!
//! The reader is thin on purpose. It sends `GET` and nothing else, bounds what it reads to
//! [`MAX_RESPONSE`] bytes and [`TIMEOUT`] per request, and hands the body to pure functions
//! ([`parse_response`], [`decode_chunked`]) that the tests drive with fixtures.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

/// The largest answer the reader accepts from the engine, headers included: 16 MiB. A larger
/// answer is refused as a whole (a cut JSON document is not a document).
pub const MAX_RESPONSE: usize = 16 * 1024 * 1024;

/// How long one request may take, from connecting to the last byte: five seconds.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// Why the engine gave no answer to a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoAnswer {
    /// This process may not open the engine's socket (the socket's permissions, or its
    /// directory's).
    Denied,
    /// Nothing answered, or the answer was not the engine's.
    Silent,
}

impl NoAnswer {
    /// What a failed attempt to open the socket means: [`NoAnswer::Denied`] when the system
    /// refused this process access to it, [`NoAnswer::Silent`] otherwise (nothing listens there).
    #[must_use]
    pub fn of(error: &std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            Self::Denied
        } else {
            Self::Silent
        }
    }
}

/// A read-only view of a container engine's API (the Docker Engine API, which Podman's service
/// also speaks).
#[async_trait]
pub trait EngineApi: Send + Sync {
    /// The JSON answer of `GET <path>` (`/version`, `/containers/json?all=1`). `None` when
    /// nothing answers, the answer is not `200 OK`, or its body is not JSON.
    async fn get(&self, path: &str) -> Option<Value>;

    /// [`EngineApi::get`], with why there is no answer. By default every missing answer is
    /// [`NoAnswer::Silent`]; [`SocketEngine`] says when this process may not open its socket.
    async fn ask(&self, path: &str) -> Result<Value, NoAnswer> {
        self.get(path).await.ok_or(NoAnswer::Silent)
    }
}

/// The engine behind a Unix socket (`/var/run/docker.sock`, `/run/podman/podman.sock`).
///
/// On Unix each [`EngineApi::get`] is one HTTP/1.0 request on a new connection, bounded by
/// [`TIMEOUT`] and [`MAX_RESPONSE`]; an HTTP/1.1 answer with a chunked body is decoded too. A
/// socket this process may not open answers [`NoAnswer::Denied`] to [`EngineApi::ask`]. On other
/// platforms there is no such socket and every request answers `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketEngine {
    /// The socket's path as this process sees it.
    pub socket: PathBuf,
}

impl SocketEngine {
    /// The engine behind the socket at `socket`.
    #[must_use]
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }
}

#[async_trait]
impl EngineApi for SocketEngine {
    async fn get(&self, path: &str) -> Option<Value> {
        self.ask(path).await.ok()
    }

    async fn ask(&self, path: &str) -> Result<Value, NoAnswer> {
        let raw = request(&self.socket, path).await?;
        parse_response(&raw).ok_or(NoAnswer::Silent)
    }
}

/// The raw answer of `GET <path>` on the socket, or why there is none.
#[cfg(unix)]
async fn request(socket: &std::path::Path, path: &str) -> Result<Vec<u8>, NoAnswer> {
    if !safe_path(path) {
        return Err(NoAnswer::Silent);
    }
    let ask = async { exchange(tokio::net::UnixStream::connect(socket).await, path).await };
    tokio::time::timeout(TIMEOUT, ask)
        .await
        .unwrap_or(Err(NoAnswer::Silent))
}

/// No engine socket on this platform.
#[cfg(not(unix))]
#[allow(clippy::unused_async, reason = "the same signature as the Unix reader")]
async fn request(_socket: &std::path::Path, _path: &str) -> Result<Vec<u8>, NoAnswer> {
    Err(NoAnswer::Silent)
}

/// One `GET <path>` on `stream`, the connection to the engine's socket as opening it went. Why it
/// could not be opened is kept ([`NoAnswer::of`]); a failure after that, or an answer larger than
/// [`MAX_RESPONSE`], is [`NoAnswer::Silent`]. HTTP/1.0: the engine answers and closes, so the body
/// ends at the end of the stream.
#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "the socket is read on Unix; the tests run everywhere"
    )
)]
pub(crate) async fn exchange<S>(stream: std::io::Result<S>, path: &str) -> Result<Vec<u8>, NoAnswer>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let mut stream = stream.map_err(|e| NoAnswer::of(&e))?;
    let head = format!("GET {path} HTTP/1.0\r\nHost: engine\r\nAccept: application/json\r\n\r\n");
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|_| NoAnswer::Silent)?;
    let mut answer = Vec::new();
    stream
        .take(READ_CAP)
        .read_to_end(&mut answer)
        .await
        .map_err(|_| NoAnswer::Silent)?;
    (answer.len() <= MAX_RESPONSE)
        .then_some(answer)
        .ok_or(NoAnswer::Silent)
}

/// One byte more than [`MAX_RESPONSE`], so an answer that is too large can be told apart.
const READ_CAP: u64 = 16 * 1024 * 1024 + 1;

/// Whether `path` can go on a request line as it is: it starts with `/` and holds printable
/// ASCII without spaces, so nothing read from the engine can add a header or a second request.
#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "the socket is read on Unix; the tests run everywhere"
    )
)]
pub(crate) fn safe_path(path: &str) -> bool {
    path.starts_with('/') && path.len() <= 1024 && path.bytes().all(|b| b.is_ascii_graphic())
}

/// The JSON body of a raw HTTP answer: `None` unless the status is `200`. The body is taken as
/// the `Content-Length` says, decoded when it is `Transfer-Encoding: chunked`, and read to the
/// end otherwise.
pub(crate) fn parse_response(raw: &[u8]) -> Option<Value> {
    if raw.len() > MAX_RESPONSE {
        return None;
    }
    let split = find(raw, b"\r\n\r\n")?;
    let (head, rest) = raw.split_at(split);
    let body = rest.get(4..)?;
    let head = std::str::from_utf8(head).ok()?;
    let mut lines = head.split("\r\n");
    let status = lines.next()?;
    let mut words = status.split_whitespace();
    if !words.next()?.starts_with("HTTP/") || words.next()? != "200" {
        return None;
    }
    let mut chunked = false;
    let mut length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.to_ascii_lowercase().contains("chunked");
        } else if name.eq_ignore_ascii_case("content-length") {
            length = value.parse::<usize>().ok();
        }
    }
    if chunked {
        let decoded = decode_chunked(body)?;
        serde_json::from_slice(&decoded).ok()
    } else if let Some(length) = length {
        serde_json::from_slice(body.get(..length)?).ok()
    } else {
        serde_json::from_slice(body).ok()
    }
}

/// A `Transfer-Encoding: chunked` body, decoded: `<hex size>[;extension]\r\n<bytes>\r\n` up to
/// the chunk of size zero (trailers after it are ignored). `None` when the body is malformed,
/// cut short, or decodes to more than [`MAX_RESPONSE`] bytes.
pub(crate) fn decode_chunked(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let end = find(body, b"\r\n")?;
        let (line, rest) = body.split_at(end);
        let line = std::str::from_utf8(line).ok()?;
        let size_text = line.split(';').next().unwrap_or_default().trim();
        if size_text.is_empty() || size_text.len() > 8 {
            return None;
        }
        let size = usize::from_str_radix(size_text, 16).ok()?;
        body = rest.get(2..)?;
        if size == 0 {
            return Some(out);
        }
        if size > MAX_RESPONSE.saturating_sub(out.len()) {
            return None;
        }
        out.extend_from_slice(body.get(..size)?);
        body = body.get(size..)?.strip_prefix(b"\r\n")?;
    }
}

/// Where `needle` first starts in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// An engine that answers from a map of paths to JSON documents, for tests on every platform.
#[cfg(test)]
#[derive(Debug, Default, Clone)]
pub(crate) struct FakeEngine {
    answers: std::collections::BTreeMap<String, Value>,
}

#[cfg(test)]
impl FakeEngine {
    /// The same engine answering `GET path` with `body`.
    pub(crate) fn with(mut self, path: &str, body: Value) -> Self {
        self.answers.insert(path.to_owned(), body);
        self
    }

    /// The same engine without an answer for `path`.
    pub(crate) fn without(mut self, path: &str) -> Self {
        self.answers.remove(path);
        self
    }
}

#[cfg(test)]
#[async_trait]
impl EngineApi for FakeEngine {
    async fn get(&self, path: &str) -> Option<Value> {
        self.answers.get(path).cloned()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        EngineApi, FakeEngine, NoAnswer, SocketEngine, decode_chunked, exchange, parse_response,
        safe_path,
    };

    #[test]
    fn a_chunked_body_decodes_with_extensions_and_trailers() {
        let body =
            b"7\r\n{\"a\": 1\r\n3;ext=1\r\n, \"\r\n6\r\nb\": 2}\r\n0\r\nX-Trailer: y\r\n\r\n";
        let decoded = decode_chunked(body).unwrap();
        assert_eq!(decoded, b"{\"a\": 1, \"b\": 2}");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&decoded).unwrap(),
            json!({"a": 1, "b": 2})
        );
        // Upper-case hex sizes are sizes too.
        assert_eq!(
            decode_chunked(b"A\r\n0123456789\r\n0\r\n\r\n").unwrap(),
            b"0123456789"
        );
    }

    #[test]
    fn a_malformed_or_cut_chunked_body_is_refused() {
        for bad in [
            &b"5\r\nabc"[..],                 // cut inside a chunk
            b"3\r\nabcXY0\r\n\r\n",           // no CRLF after the chunk
            b"zz\r\nabc\r\n0\r\n\r\n",        // not a size
            b"3\r\nabc\r\n",                  // no last chunk
            b"\r\nabc\r\n0\r\n\r\n",          // no size at all
            b"FFFFFFFFF\r\nabc\r\n0\r\n\r\n", // a size beyond any bound
            b"1000001\r\nabc\r\n0\r\n\r\n",   // a size beyond 16 MiB
        ] {
            assert_eq!(
                decode_chunked(bad),
                None,
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn an_answer_is_read_by_its_length_its_chunks_or_to_the_end() {
        let plain =
            b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"Version\":\"27.3.1\"}";
        assert_eq!(parse_response(plain), Some(json!({"Version": "27.3.1"})));
        let sized = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n[]garbage";
        assert_eq!(parse_response(sized), Some(json!([])));
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n[1\r\n1\r\n]\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked), Some(json!([1])));
        // Not 200, not JSON, no head: nothing.
        assert_eq!(
            parse_response(b"HTTP/1.1 404 Not Found\r\n\r\n{\"message\":\"no\"}"),
            None
        );
        assert_eq!(parse_response(b"HTTP/1.1 200 OK\r\n\r\n<html>"), None);
        assert_eq!(parse_response(b"{\"a\":1}"), None);
        assert_eq!(parse_response(b"SSH-2.0 200\r\n\r\n{}"), None);
    }

    #[test]
    fn only_a_plain_path_goes_on_the_request_line() {
        assert!(safe_path("/containers/json?all=1"));
        assert!(safe_path("/containers/0123abcd/json"));
        assert!(!safe_path("containers/json"));
        assert!(!safe_path("/x HTTP/1.0\r\nX-Evil: 1"));
        assert!(!safe_path("/a b"));
    }

    #[tokio::test]
    async fn a_missing_socket_answers_nothing() {
        let engine = SocketEngine::new(std::env::temp_dir().join("ever-one-no-such-engine.sock"));
        assert_eq!(engine.get("/version").await, None);
        assert_eq!(engine.ask("/version").await, Err(NoAnswer::Silent));
    }

    /// Why the socket could not be opened is kept through the request, so a socket this process may
    /// not open is told from one nothing answers on. The request is driven over an in-memory
    /// stream, the same on every platform (on Unix the stream is the socket's connection, see the
    /// test below).
    #[tokio::test]
    async fn a_socket_this_process_may_not_open_is_told_from_one_nothing_answers_on() {
        use std::io::{Error, ErrorKind};

        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let opened = |kind: ErrorKind| Err::<tokio::io::DuplexStream, _>(Error::from(kind));
        assert_eq!(
            exchange(opened(ErrorKind::PermissionDenied), "/version").await,
            Err(NoAnswer::Denied)
        );
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::NotFound,
            ErrorKind::TimedOut,
        ] {
            assert_eq!(
                exchange(opened(kind), "/version").await,
                Err(NoAnswer::Silent),
                "{kind:?}"
            );
        }
        // Control: an opened connection is spoken to and read to its end.
        let (ours, mut theirs) = tokio::io::duplex(4096);
        let engine = tokio::spawn(async move {
            let mut request = vec![0_u8; 1024];
            let read = theirs.read(&mut request).await.unwrap();
            theirs
                .write_all(b"HTTP/1.0 200 OK\r\n\r\n{\"Version\":\"27.3\"}")
                .await
                .unwrap();
            String::from_utf8_lossy(&request[..read]).into_owned()
        });
        let raw = exchange(Ok(ours), "/version").await.unwrap();
        assert_eq!(parse_response(&raw), Some(json!({"Version": "27.3"})));
        let request = engine.await.unwrap();
        assert!(
            request.starts_with("GET /version HTTP/1.0\r\n"),
            "{request}"
        );
        // An API that only answers or not says nothing more than that.
        assert_eq!(
            FakeEngine::default().ask("/version").await,
            Err(NoAnswer::Silent)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_socket_reader_speaks_http_to_a_listening_engine() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let path = std::env::temp_dir().join(format!("ever-one-eng-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0_u8; 1024];
            let read = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]).into_owned();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"Ver\r\nD\r\nsion\":\"27.3\"}\r\n0\r\n\r\n",
                )
                .await
                .unwrap();
            request
        });
        let engine = SocketEngine::new(&path);
        assert_eq!(
            engine.get("/version").await,
            Some(json!({"Version": "27.3"}))
        );
        let request = server.await.unwrap();
        assert!(
            request.starts_with("GET /version HTTP/1.0\r\n"),
            "{request}"
        );
        let _ = std::fs::remove_file(&path);
    }
}
