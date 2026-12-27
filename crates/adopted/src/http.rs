//! A tiny HTTP client for the container engine's API socket: [`Engine`], and [`SocketEngine`],
//! which speaks HTTP/1.0 over the engine's Unix socket.
//!
//! It sends `GET` and `POST` without a body and nothing else, one request per connection. A
//! read may take [`READ_TIMEOUT`], an act [`ACT_TIMEOUT`] (stopping a container waits for it);
//! an answer is at most [`MAX_ANSWER`] bytes, headers included. The path goes on the request line
//! only when it is plain printable ASCII without spaces, so nothing can add a header or a second
//! request; the providers build paths from names that passed a stricter check first.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_discovery_api::redact;
use serde_json::Value;

/// The largest answer accepted from the engine, headers included: 4 MiB. A larger answer is
/// refused as a whole.
pub const MAX_ANSWER: usize = 4 * 1024 * 1024;

/// How long a read (`GET`) may take, from connecting to the last byte.
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an act (`POST`) may take: stopping a container waits up to ten seconds for it to
/// end before the engine kills it.
pub const ACT_TIMEOUT: Duration = Duration::from_secs(60);

/// An answer of the engine.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reply {
    /// The HTTP status code.
    pub status: u16,
    /// The `Content-Type` header, when there is one.
    pub content_type: Option<String>,
    /// The body, decoded when it was sent in chunks.
    pub body: Vec<u8>,
}

impl Reply {
    /// The body as JSON, when it is JSON.
    #[must_use]
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }

    /// What the engine said went wrong, for a person: its `message`, with user-info of URLs
    /// removed and at most 500 characters, or the status code.
    #[must_use]
    pub fn message(&self) -> String {
        let said = self
            .json()
            .and_then(|body| body.get("message").and_then(Value::as_str).map(clip_500))
            .filter(|said| !said.is_empty());
        match said {
            Some(said) => format!("the engine answered {}: {said}", self.status),
            None => format!("the engine answered {}", self.status),
        }
    }
}

fn clip_500(text: &str) -> String {
    let clean = redact::url(text.trim());
    match clean.char_indices().nth(500) {
        Some((cut, _)) => clean[..cut].to_owned(),
        None => clean,
    }
}

/// Why the engine gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// There is no engine socket on this platform.
    NoEngine,
    /// Nothing answered on the socket (the engine is not running, the socket is not there).
    Unreachable(String),
    /// The answer did not come in time.
    TimedOut,
    /// The answer was larger than [`MAX_ANSWER`].
    TooLarge,
    /// The answer was not HTTP, or the path could not go on a request line.
    Malformed,
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoEngine => f.write_str("there is no container engine socket on this platform"),
            Self::Unreachable(why) => write!(f, "the container engine did not answer: {why}"),
            Self::TimedOut => f.write_str("the container engine did not answer in time"),
            Self::TooLarge => f.write_str("the container engine's answer was larger than 4 MiB"),
            Self::Malformed => f.write_str("the container engine's answer was not HTTP"),
        }
    }
}

/// The container engine's API (the Docker Engine API, which Podman's service also speaks), as
/// far as acting in place needs it.
#[async_trait]
pub trait Engine: Send + Sync {
    /// `GET <path>`.
    ///
    /// # Errors
    /// [`EngineError`] when there is no answer.
    async fn get(&self, path: &str) -> Result<Reply, EngineError>;

    /// `POST <path>` without a body.
    ///
    /// # Errors
    /// [`EngineError`] when there is no answer.
    async fn post(&self, path: &str) -> Result<Reply, EngineError>;
}

/// The engine behind a Unix socket (`/var/run/docker.sock`, `/run/podman/podman.sock`). On other
/// platforms every request answers [`EngineError::NoEngine`].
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
impl Engine for SocketEngine {
    async fn get(&self, path: &str) -> Result<Reply, EngineError> {
        let head = request_head("GET", path).ok_or(EngineError::Malformed)?;
        parse_reply(&exchange(&self.socket, &head, READ_TIMEOUT).await?)
    }

    async fn post(&self, path: &str) -> Result<Reply, EngineError> {
        let head = request_head("POST", path).ok_or(EngineError::Malformed)?;
        parse_reply(&exchange(&self.socket, &head, ACT_TIMEOUT).await?)
    }
}

/// The request's head: `<method> <path> HTTP/1.0` and three fixed headers. `None` unless `path`
/// is safe on a request line.
pub(crate) fn request_head(method: &str, path: &str) -> Option<String> {
    safe_path(path).then(|| {
        format!(
            "{method} {path} HTTP/1.0\r\nHost: engine\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    })
}

/// Whether `path` can go on a request line as it is: it starts with `/` and holds at most 1,024
/// printable ASCII characters without spaces.
pub(crate) fn safe_path(path: &str) -> bool {
    path.starts_with('/') && path.len() <= 1024 && path.bytes().all(|b| b.is_ascii_graphic())
}

/// `text` with every byte outside the unreserved set (`A-Z a-z 0-9 - _ . ~`) percent-encoded,
/// for a query parameter.
pub(crate) fn percent_encode(text: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// One byte more than [`MAX_ANSWER`], so an answer that is too large can be told apart.
#[cfg(unix)]
const READ_CAP: u64 = 4 * 1024 * 1024 + 1;

/// The raw answer to `head` on the socket.
#[cfg(unix)]
async fn exchange(
    socket: &std::path::Path,
    head: &str,
    limit: Duration,
) -> Result<Vec<u8>, EngineError> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let ask = async {
        let mut stream = tokio::net::UnixStream::connect(socket)
            .await
            .map_err(|e| EngineError::Unreachable(e.to_string()))?;
        stream
            .write_all(head.as_bytes())
            .await
            .map_err(|e| EngineError::Unreachable(e.to_string()))?;
        // HTTP/1.0: the engine answers and closes, so the answer ends at the end of the stream.
        let mut answer = Vec::new();
        stream
            .take(READ_CAP)
            .read_to_end(&mut answer)
            .await
            .map_err(|e| EngineError::Unreachable(e.to_string()))?;
        if answer.len() > MAX_ANSWER {
            return Err(EngineError::TooLarge);
        }
        Ok(answer)
    };
    tokio::time::timeout(limit, ask)
        .await
        .map_err(|_| EngineError::TimedOut)?
}

/// No engine socket on this platform.
#[cfg(not(unix))]
#[allow(clippy::unused_async, reason = "the same signature as the Unix client")]
async fn exchange(
    _socket: &std::path::Path,
    _head: &str,
    _limit: Duration,
) -> Result<Vec<u8>, EngineError> {
    Err(EngineError::NoEngine)
}

/// A raw HTTP answer as a [`Reply`]: the status line and headers are read, and the body is
/// taken as `Content-Length` says, decoded when it is `Transfer-Encoding: chunked`, and read to
/// the end otherwise.
///
/// # Errors
/// [`EngineError::TooLarge`] beyond [`MAX_ANSWER`]; [`EngineError::Malformed`] when it is not
/// HTTP or its body is cut short.
pub(crate) fn parse_reply(raw: &[u8]) -> Result<Reply, EngineError> {
    if raw.len() > MAX_ANSWER {
        return Err(EngineError::TooLarge);
    }
    let split = find(raw, b"\r\n\r\n").ok_or(EngineError::Malformed)?;
    let (head, rest) = raw.split_at(split);
    let body = rest.get(4..).ok_or(EngineError::Malformed)?;
    let head = std::str::from_utf8(head).map_err(|_| EngineError::Malformed)?;
    let mut lines = head.split("\r\n");
    let mut words = lines.next().unwrap_or_default().split_whitespace();
    if !words.next().is_some_and(|w| w.starts_with("HTTP/")) {
        return Err(EngineError::Malformed);
    }
    let status = words
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or(EngineError::Malformed)?;
    let mut chunked = false;
    let mut length = None;
    let mut content_type = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.to_ascii_lowercase().contains("chunked");
        } else if name.eq_ignore_ascii_case("content-length") {
            length = value.parse::<usize>().ok();
        } else if name.eq_ignore_ascii_case("content-type") {
            content_type = Some(value.to_owned());
        }
    }
    let body = if chunked {
        decode_chunked(body).ok_or(EngineError::Malformed)?
    } else if let Some(length) = length {
        body.get(..length).ok_or(EngineError::Malformed)?.to_vec()
    } else {
        body.to_vec()
    };
    Ok(Reply {
        status,
        content_type,
        body,
    })
}

/// A `Transfer-Encoding: chunked` body, decoded: `<hex size>[;extension]\r\n<bytes>\r\n` up to
/// the chunk of size zero (trailers after it are ignored). `None` when it is malformed, cut
/// short, or decodes to more than [`MAX_ANSWER`] bytes.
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
        if size > MAX_ANSWER.saturating_sub(out.len()) {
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        Engine, EngineError, MAX_ANSWER, Reply, SocketEngine, decode_chunked, parse_reply,
        percent_encode, request_head, safe_path,
    };

    #[test]
    fn an_answer_is_read_by_its_length_its_chunks_or_to_the_end() {
        let plain = parse_reply(
            b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"Id\":\"abc\"}",
        )
        .unwrap();
        assert_eq!(plain.status, 200);
        assert_eq!(plain.content_type.as_deref(), Some("application/json"));
        assert_eq!(plain.json(), Some(json!({"Id": "abc"})));
        let sized = parse_reply(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n[]garbage").unwrap();
        assert_eq!(sized.body, b"[]");
        let chunked = parse_reply(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n[1\r\n1\r\n]\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!(chunked.json(), Some(json!([1])));
        let empty = parse_reply(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
        assert_eq!((empty.status, empty.body.len()), (204, 0));
        let refused =
            parse_reply(b"HTTP/1.1 404 Not Found\r\n\r\n{\"message\":\"No such container: x\"}")
                .unwrap();
        assert_eq!(refused.status, 404);
        assert_eq!(
            refused.message(),
            "the engine answered 404: No such container: x"
        );
    }

    #[test]
    fn what_is_not_http_or_too_large_is_refused() {
        for bad in [
            &b"{\"a\":1}"[..],
            b"SSH-2.0 200\r\n\r\n{}",
            b"HTTP/1.1 abc OK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab",
        ] {
            assert_eq!(
                parse_reply(bad),
                Err(EngineError::Malformed),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        let mut huge = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        huge.resize(MAX_ANSWER + 1, b'x');
        assert_eq!(parse_reply(&huge), Err(EngineError::TooLarge));
        // A chunk that would decode beyond the bound.
        assert_eq!(decode_chunked(b"500000\r\nabc\r\n0\r\n\r\n"), None);
        assert_eq!(
            decode_chunked(b"3;x=1\r\nabc\r\n0\r\nTrailer: y\r\n\r\n"),
            Some(b"abc".to_vec())
        );
    }

    #[test]
    fn an_engine_message_is_redacted_and_bounded() {
        let reply = Reply {
            status: 500,
            content_type: None,
            body: serde_json::to_vec(&json!({
                "message": format!("pull https://user:hunter2@registry/x {}", "y".repeat(900))
            }))
            .unwrap(),
        };
        let message = reply.message();
        assert!(!message.contains("hunter2") && message.contains("@registry/x"));
        assert!(message.chars().count() < 560);
        let bare = Reply {
            status: 502,
            ..Reply::default()
        };
        assert_eq!(bare.message(), "the engine answered 502");
    }

    #[test]
    fn only_a_plain_path_goes_on_the_request_line() {
        assert!(safe_path("/containers/shop-web/stop?t=10"));
        assert!(!safe_path("containers/json"));
        assert!(!safe_path("/x HTTP/1.0\r\nX-Evil: 1"));
        assert!(!safe_path("/a b"));
        assert!(!safe_path(&format!("/{}", "a".repeat(1024))));
        assert_eq!(request_head("POST", "/a b"), None);
        let head = request_head("POST", "/containers/shop/start").unwrap();
        assert!(head.starts_with("POST /containers/shop/start HTTP/1.0\r\n"));
        assert!(head.ends_with("\r\n\r\n") && head.contains("Content-Length: 0\r\n"));
        assert_eq!(
            percent_encode(r#"{"label":["a=b c"]}"#),
            "%7B%22label%22%3A%5B%22a%3Db%20c%22%5D%7D"
        );
        assert_eq!(percent_encode("shop_web-1.x~"), "shop_web-1.x~");
    }

    #[tokio::test]
    async fn a_missing_socket_answers_an_error_and_never_a_reply() {
        let engine = SocketEngine::new(std::env::temp_dir().join("ever-one-no-such-engine.sock"));
        let answer = engine.post("/containers/shop/start").await;
        assert!(
            matches!(
                answer,
                Err(EngineError::NoEngine | EngineError::Unreachable(_))
            ),
            "{answer:?}"
        );
        assert_eq!(
            engine.get("/a b").await,
            Err(EngineError::Malformed),
            "an unsafe path is refused before connecting"
        );
    }
}
