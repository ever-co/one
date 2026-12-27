//! The engine's event stream (spec 080 / H59): `GET /events`, filtered by the engine to what
//! changes a scan's answer ([`CHANGES`]), and read line by line for as long as the engine keeps it
//! open. Every line is one event; a line whose type and action are in [`CHANGES`] is a change.
//!
//! The request is HTTP/1.0, so the engine sends the stream as it is and closes it at its end;
//! an HTTP/1.1 answer in chunks is decoded too. What is held in memory is bounded: the answer's
//! head at most [`MAX_HEAD`] bytes, one line at most [`MAX_EVENT_LINE`] bytes (a longer line
//! counts as one change, unread: the engine sends only what the filter asks for).
//!
//! The events of the platform's own build containers (label [`BUILD_LABEL`]) are no change: the
//! probe leaves those containers out. Their joining or leaving a network is none either: a
//! network's event names the container by id, so the stream keeps the ids of the build containers
//! it named ([`Builds`]).

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::PathBuf;

use async_trait::async_trait;
use ever_one_discovery_api::{Feed, NotWatched, Watch};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

use crate::BUILD_LABEL;
use crate::api::{NoAnswer, TIMEOUT};

/// The events that change what a scan reports, by type of object: a container that is created,
/// started, restarted, stopped (`die`), removed (`destroy`, Podman's `remove`), renamed, updated,
/// paused, unpaused, or whose health changed; a network or a volume that came or went; a
/// container that joined or left a network. Not the commands run inside a container, nor images.
pub const CHANGES: &[(&str, &[&str])] = &[
    (
        "container",
        &[
            "create",
            "start",
            "restart",
            "die",
            "destroy",
            "remove",
            "rename",
            "update",
            "pause",
            "unpause",
            "health_status",
        ],
    ),
    (
        "network",
        &["create", "destroy", "remove", "connect", "disconnect"],
    ),
    ("volume", &["create", "destroy", "remove"]),
];

/// The longest head of the engine's answer read.
pub const MAX_HEAD: usize = 8 * 1024;

/// The longest event line read; a longer one counts as one change, unread.
pub const MAX_EVENT_LINE: usize = 64 * 1024;

/// The longest chunk-size line of an answer in chunks.
const MAX_SIZE_LINE: usize = 1024;

/// The most build containers a stream keeps the ids of ([`Builds`]).
const MAX_BUILDS: usize = 1024;

/// The engine's event stream behind its Unix socket. On other platforms there is no such socket:
/// opening it answers [`NotWatched::Absent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineEvents {
    /// The socket's path as this process sees it.
    pub socket: PathBuf,
}

impl EngineEvents {
    /// The stream of the engine behind the socket at `socket`.
    #[must_use]
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }
}

#[async_trait]
impl Watch for EngineEvents {
    #[cfg(unix)]
    async fn open(&self) -> Result<Box<dyn Feed>, NotWatched> {
        let stream = tokio::net::UnixStream::connect(&self.socket).await;
        Ok(Box::new(open(stream).await?))
    }

    #[cfg(not(unix))]
    async fn open(&self) -> Result<Box<dyn Feed>, NotWatched> {
        Err(NotWatched::Absent)
    }
}

/// The request's path: `/events` with the filter of [`CHANGES`], percent-encoded.
pub(crate) fn path() -> String {
    let mut events: Vec<&str> = CHANGES
        .iter()
        .flat_map(|(_, actions)| *actions)
        .copied()
        .collect();
    events.sort_unstable();
    events.dedup();
    let types: Vec<&str> = CHANGES.iter().map(|(kind, _)| *kind).collect();
    let filters = serde_json::json!({ "type": types, "event": events }).to_string();
    let mut path = String::from("/events?filters=");
    for byte in filters.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            path.push(char::from(byte));
        } else {
            // Writing to a `String` does not fail.
            let _ = write!(path, "%{byte:02X}");
        }
    }
    path
}

/// The platform's build containers a stream named, by id: the engine puts a container's labels in
/// its own events, not in a network's event about it. At most [`MAX_BUILDS`]; one is forgotten
/// when it is removed, and all of them when the stream ends.
#[derive(Debug, Default)]
pub(crate) struct Builds(HashSet<String>);

/// Whether one line of the stream is a change: an event whose type and action are in
/// [`CHANGES`]. An engine of an older API names no type (its events are a container's) and puts
/// the action in `status`; a health check's action carries its result after a colon. An event of
/// one of the platform's build containers is none, and is kept in `builds`.
pub(crate) fn is_change(line: &[u8], builds: &mut Builds) -> bool {
    let Ok(event) = serde_json::from_slice::<Value>(line) else {
        return false;
    };
    let kind = event["Type"].as_str().unwrap_or("container");
    let action = event["Action"]
        .as_str()
        .or_else(|| event["status"].as_str())
        .unwrap_or_default();
    let action = action.split(':').next().unwrap_or_default().trim();
    let attributes = &event["Actor"]["Attributes"];
    match kind {
        "container" if attributes.get(BUILD_LABEL).is_some() => {
            if let Some(id) = event["Actor"]["ID"].as_str() {
                if matches!(action, "destroy" | "remove") {
                    builds.0.remove(id);
                } else if builds.0.len() < MAX_BUILDS {
                    builds.0.insert(id.to_owned());
                }
            }
            return false;
        }
        "network"
            if attributes["container"]
                .as_str()
                .is_some_and(|id| builds.0.contains(id)) =>
        {
            return false;
        }
        _ => {}
    }
    CHANGES
        .iter()
        .any(|(of, actions)| *of == kind && actions.contains(&action))
}

/// Opens the stream on `stream`, the connection to the engine's socket as opening it went: sends
/// the request and reads the answer's head within [`TIMEOUT`]. Why the socket could not be opened
/// is kept: no socket there is [`NotWatched::Absent`], otherwise [`NoAnswer::of`]; an answer that
/// is not `200` is [`NotWatched::Refused`].
pub(crate) async fn open<S>(stream: std::io::Result<S>) -> Result<EventFeed<S>, NotWatched>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let mut stream = stream.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            return NotWatched::Absent;
        }
        match NoAnswer::of(&e) {
            NoAnswer::Denied => NotWatched::Denied,
            NoAnswer::Silent => NotWatched::Silent,
        }
    })?;
    let request = format!("GET {} HTTP/1.0\r\nHost: engine\r\n\r\n", path());
    let head = async {
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|_| NotWatched::Silent)?;
        let mut raw = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            if let Some(end) = find(&raw, b"\r\n\r\n") {
                return Ok((raw, end));
            }
            if raw.len() > MAX_HEAD {
                return Err(NotWatched::Silent);
            }
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => return Err(NotWatched::Silent),
                Ok(read) => raw.extend_from_slice(buffer.get(..read).unwrap_or_default()),
            }
        }
    };
    let (mut raw, end) = tokio::time::timeout(TIMEOUT, head)
        .await
        .unwrap_or(Err(NotWatched::Silent))?;
    let rest = raw.split_off(end + 4);
    let head = String::from_utf8_lossy(&raw);
    let mut lines = head.split("\r\n");
    let mut status = lines.next().unwrap_or_default().split_whitespace();
    if !status.next().unwrap_or_default().starts_with("HTTP/") {
        return Err(NotWatched::Silent);
    }
    let code = status.next().unwrap_or_default();
    if code != "200" {
        return Err(NotWatched::Refused(format!("HTTP {code}")));
    }
    let chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
        })
    });
    let mut feed = EventFeed {
        stream,
        raw: Vec::new(),
        lines: Vec::new(),
        chunk: chunked.then_some(Chunk::Size),
        skipping: false,
        ended: false,
        builds: Builds::default(),
    };
    feed.push(&rest);
    Ok(feed)
}

/// Where an answer in chunks is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chunk {
    /// Before a chunk's size line.
    Size,
    /// Inside a chunk, with this many bytes to go.
    Data(usize),
    /// After a chunk's bytes, before their line end.
    End,
    /// After the last chunk.
    Done,
}

/// An open event stream ([`open`]).
pub(crate) struct EventFeed<S> {
    stream: S,
    /// Bytes of an answer in chunks not decoded yet.
    raw: Vec<u8>,
    /// Decoded bytes not split into lines yet.
    lines: Vec<u8>,
    /// Where the chunks are; `None` when the answer is not in chunks.
    chunk: Option<Chunk>,
    /// The rest of a line too long to read is skipped, up to its end.
    skipping: bool,
    /// The stream ended (closed, broken, or a malformed chunk).
    ended: bool,
    /// The platform's build containers the stream named.
    builds: Builds,
}

impl<S> EventFeed<S> {
    /// Takes in bytes read from the stream.
    fn push(&mut self, bytes: &[u8]) {
        if self.chunk.is_none() {
            self.lines.extend_from_slice(bytes);
            return;
        }
        self.raw.extend_from_slice(bytes);
        if !self.dechunk() {
            self.ended = true;
        }
    }

    /// Decodes what can be of the chunks read so far: `false` when they are malformed.
    fn dechunk(&mut self) -> bool {
        loop {
            match self.chunk {
                None | Some(Chunk::Done) => return true,
                Some(Chunk::Size) => {
                    let Some(end) = find(&self.raw, b"\r\n") else {
                        return self.raw.len() <= MAX_SIZE_LINE;
                    };
                    let line = String::from_utf8_lossy(self.raw.get(..end).unwrap_or_default())
                        .into_owned();
                    let size = line.split(';').next().unwrap_or_default().trim();
                    if size.is_empty() || size.len() > 8 {
                        return false;
                    }
                    let Ok(size) = usize::from_str_radix(size, 16) else {
                        return false;
                    };
                    self.raw.drain(..end + 2);
                    self.chunk = Some(if size == 0 {
                        Chunk::Done
                    } else {
                        Chunk::Data(size)
                    });
                }
                Some(Chunk::Data(left)) => {
                    let take = left.min(self.raw.len());
                    self.lines.extend(self.raw.drain(..take));
                    if take < left {
                        self.chunk = Some(Chunk::Data(left - take));
                        return true;
                    }
                    self.chunk = Some(Chunk::End);
                }
                Some(Chunk::End) => {
                    if self.raw.len() < 2 {
                        return true;
                    }
                    if self.raw.get(..2) != Some(b"\r\n".as_slice()) {
                        return false;
                    }
                    self.raw.drain(..2);
                    self.chunk = Some(Chunk::Size);
                }
            }
        }
    }

    /// The next whole line's verdict ([`is_change`]), or `None` when no whole line was read yet.
    fn take_line(&mut self) -> Option<bool> {
        loop {
            let Some(end) = self.lines.iter().position(|byte| *byte == b'\n') else {
                if self.lines.len() > MAX_EVENT_LINE {
                    self.lines.clear();
                    if !std::mem::replace(&mut self.skipping, true) {
                        return Some(true);
                    }
                }
                return None;
            };
            let line: Vec<u8> = self.lines.drain(..=end).collect();
            if std::mem::take(&mut self.skipping) {
                continue;
            }
            return Some(is_change(&line, &mut self.builds));
        }
    }
}

#[async_trait]
impl<S> Feed for EventFeed<S>
where
    S: AsyncRead + Unpin + Send,
{
    async fn next(&mut self) -> bool {
        let mut buffer = [0_u8; 8192];
        loop {
            while let Some(change) = self.take_line() {
                if change {
                    return true;
                }
            }
            if self.ended || self.chunk == Some(Chunk::Done) {
                return false;
            }
            match self.stream.read(&mut buffer).await {
                Ok(0) | Err(_) => self.ended = true,
                Ok(read) => self.push(buffer.get(..read).unwrap_or_default()),
            }
        }
    }
}

/// Where `needle` first starts in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests;
