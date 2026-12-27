//! The event stream's reader, driven over an in-memory stream on every platform (on Unix the
//! stream is the engine socket's connection).

use ever_one_discovery_api::{Feed as _, NotWatched};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};

use super::{Builds, MAX_BUILDS, MAX_EVENT_LINE, MAX_HEAD, is_change, open, path};

/// Whether `line` alone is a change, on a stream that named no build container.
fn change(line: &[u8]) -> bool {
    is_change(line, &mut Builds::default())
}

/// A container's event as the engine writes it on the stream (one line).
fn event(kind: &str, action: &str) -> String {
    format!(
        "{{\"status\":\"{action}\",\"id\":\"abc\",\"Type\":\"{kind}\",\"Action\":\"{action}\",\
         \"Actor\":{{\"ID\":\"abc\",\"Attributes\":{{\"name\":\"shop\"}}}},\"scope\":\"local\",\
         \"time\":1700000000,\"timeNano\":1700000000000000000}}\n"
    )
}

/// An engine that reads the request, answers with `head` then each of `parts` as it comes, and
/// keeps the stream open until `close` is dropped. Answers the request it read.
fn engine<S>(
    mut theirs: S,
    head: &str,
    parts: Vec<String>,
    close: tokio::sync::oneshot::Receiver<()>,
) -> tokio::task::JoinHandle<String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let head = head.to_owned();
    tokio::spawn(async move {
        let mut request = vec![0_u8; 4096];
        let read = theirs.read(&mut request).await.unwrap();
        theirs.write_all(head.as_bytes()).await.unwrap();
        for part in parts {
            theirs.write_all(part.as_bytes()).await.unwrap();
        }
        let _ = close.await;
        String::from_utf8_lossy(&request[..read]).into_owned()
    })
}

#[test]
fn the_request_asks_only_for_what_changes_a_scan_in_one_plain_path() {
    let path = path();
    assert!(crate::api::safe_path(&path), "{path}");
    assert!(path.starts_with("/events?filters=%7B%22"), "{path}");
    // Decoded, it is the engine's filter: these types, these events, nothing else.
    let mut decoded = Vec::new();
    let mut bytes = path["/events?filters=".len()..].bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hex: String = [bytes.next().unwrap(), bytes.next().unwrap()]
                .iter()
                .map(|b| char::from(*b))
                .collect();
            decoded.push(u8::from_str_radix(&hex, 16).unwrap());
        } else {
            decoded.push(byte);
        }
    }
    let filters: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
    assert_eq!(
        filters["type"],
        serde_json::json!(["container", "network", "volume"])
    );
    let events: Vec<&str> = filters["event"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap())
        .collect();
    assert!(events.contains(&"start") && events.contains(&"health_status"));
    assert!(!events.iter().any(|e| e.starts_with("exec_")), "{events:?}");
}

#[test]
fn a_change_is_an_event_of_a_watched_type_and_action() {
    for (kind, action) in [
        ("container", "create"),
        ("container", "start"),
        ("container", "die"),
        ("container", "destroy"),
        ("container", "health_status: unhealthy"),
        ("network", "connect"),
        ("volume", "remove"),
    ] {
        assert!(change(event(kind, action).as_bytes()), "{kind} {action}");
    }
    for (kind, action) in [
        ("container", "exec_start: sh -c true"),
        ("container", "attach"),
        ("image", "pull"),
        ("volume", "mount"),
        ("network", "prune"),
        // A watched action of an object that is not watched.
        ("secret", "create"),
        ("plugin", "remove"),
    ] {
        assert!(!change(event(kind, action).as_bytes()), "{kind} {action}");
    }
    // An engine of an older API names no type and says the action in `status`.
    assert!(change(br#"{"status":"start","id":"abc"}"#));
    // A keep-alive line, or anything but an event, is not a change.
    assert!(!change(b"\n"));
    assert!(!change(b"not json\n"));
}

#[tokio::test]
async fn the_stream_says_each_change_and_ends_when_the_engine_closes_it() {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (close, closed) = tokio::sync::oneshot::channel();
    let server = engine(
        theirs,
        "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n",
        vec![
            event("container", "exec_start: sh"),
            event("container", "start"),
            // An event cut in two writes is read whole.
            event("network", "connect")[..20].to_owned(),
            event("network", "connect")[20..].to_owned(),
        ],
        closed,
    );
    let mut feed = open(Ok(ours)).await.unwrap();
    assert!(feed.next().await, "the start");
    assert!(feed.next().await, "the connect");
    drop(close);
    assert!(!feed.next().await, "the engine closed the stream");
    assert!(!feed.next().await, "and it stays ended");
    let request = server.await.unwrap();
    assert!(
        request.starts_with(&format!("GET {} HTTP/1.0\r\n", path())),
        "{request}"
    );
}

#[tokio::test]
async fn a_stream_in_chunks_is_decoded_and_a_malformed_one_ends() {
    let first = event("container", "die");
    let second = event("volume", "create");
    let chunks = format!(
        "{:x}\r\n{first}\r\n{:x};ext=1\r\n{}\r\n{:x}\r\n{}\r\n",
        first.len(),
        10,
        &second[..10],
        second.len() - 10,
        &second[10..]
    );
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (_close, closed) = tokio::sync::oneshot::channel();
    let _server = engine(
        theirs,
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
        vec![chunks, "0\r\n\r\n".to_owned()],
        closed,
    );
    let mut feed = open(Ok(ours)).await.unwrap();
    assert!(feed.next().await, "the die, in one chunk");
    assert!(feed.next().await, "the create, in two");
    assert!(!feed.next().await, "the last chunk ends the stream");

    // A chunk whose size is not one ends the stream.
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (_close, closed) = tokio::sync::oneshot::channel();
    let _server = engine(
        theirs,
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
        vec![format!("zz\r\n{first}\r\n")],
        closed,
    );
    let mut feed = open(Ok(ours)).await.unwrap();
    assert!(!feed.next().await);
}

#[tokio::test]
async fn a_line_too_long_to_read_counts_once_and_the_next_is_read() {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (close, closed) = tokio::sync::oneshot::channel();
    let long = format!(
        "{{\"Type\":\"container\",\"pad\":\"{}\"}}\n",
        "x".repeat(3 * MAX_EVENT_LINE)
    );
    let _server = engine(
        theirs,
        "HTTP/1.0 200 OK\r\n\r\n",
        vec![
            long,
            event("container", "exec_start: sh"),
            event("container", "stop"),
            event("container", "die"),
        ],
        closed,
    );
    let mut feed = open(Ok(ours)).await.unwrap();
    assert!(feed.next().await, "the long line counts as one change");
    // Neither the long line's rest, nor what follows it (an exec, a `stop` that is not watched), is
    // a change; the `die` after them is (the next lines are read).
    assert!(feed.next().await, "the die after the long line");
    drop(close);
    assert!(!feed.next().await, "the stream ends");
}

/// The engine's answer decides whether the stream opens: why the socket could not be opened is
/// kept, an engine that answers something else than `200` refuses it (too old, or no such
/// endpoint), and an answer that is not HTTP, never ends its head, or comes too late is no
/// answer.
#[tokio::test]
async fn a_stream_that_cannot_be_opened_says_why() {
    use std::io::{Error, ErrorKind};

    let opened = |kind: ErrorKind| Err::<DuplexStream, _>(Error::from(kind));
    assert_eq!(
        open(opened(ErrorKind::NotFound)).await.err(),
        Some(NotWatched::Absent),
        "no socket there"
    );
    assert_eq!(
        open(opened(ErrorKind::PermissionDenied)).await.err(),
        Some(NotWatched::Denied)
    );
    assert_eq!(
        open(opened(ErrorKind::ConnectionRefused)).await.err(),
        Some(NotWatched::Silent)
    );
    for (head, why) in [
        (
            "HTTP/1.1 400 Bad Request\r\n\r\n{\"message\":\"bad filter\"}",
            NotWatched::Refused("HTTP 400".into()),
        ),
        (
            "HTTP/1.1 404 Not Found\r\n\r\n",
            NotWatched::Refused("HTTP 404".into()),
        ),
        ("SSH-2.0-OpenSSH\r\n\r\n", NotWatched::Silent),
    ] {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (_close, closed) = tokio::sync::oneshot::channel();
        let _server = engine(theirs, head, Vec::new(), closed);
        assert_eq!(open(Ok(ours)).await.err(), Some(why), "{head}");
    }
    // A head that never ends is not read past its bound.
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (_close, closed) = tokio::sync::oneshot::channel();
    let endless = format!("HTTP/1.0 200 OK\r\nX-Pad: {}\r\n", "x".repeat(2 * MAX_HEAD));
    let _server = engine(theirs, &endless, Vec::new(), closed);
    assert_eq!(open(Ok(ours)).await.err(), Some(NotWatched::Silent));
    // An engine that closes without an answer.
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    drop(theirs);
    assert_eq!(open(Ok(ours)).await.err(), Some(NotWatched::Silent));
}

#[tokio::test(start_paused = true)]
async fn an_engine_that_sends_no_head_in_time_is_no_answer() {
    let (ours, _theirs) = tokio::io::duplex(64 * 1024);
    assert_eq!(open(Ok(ours)).await.err(), Some(NotWatched::Silent));
}

#[cfg(unix)]
#[tokio::test]
async fn the_socket_stream_is_opened_on_a_listening_engine() {
    use ever_one_discovery_api::Watch as _;

    let path = std::env::temp_dir().join(format!("ever-one-ev-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let (close, closed) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        engine(
            stream,
            "HTTP/1.0 200 OK\r\n\r\n",
            vec![event("container", "create")],
            closed,
        )
        .await
        .unwrap()
    });
    let mut feed = super::EngineEvents::new(&path).open().await.unwrap();
    assert!(feed.next().await);
    drop(close);
    let request = server.await.unwrap();
    assert!(
        request.starts_with(&format!("GET {} HTTP/1.0\r\n", super::path())),
        "{request}"
    );
    drop(feed);
    // The socket is there and nobody listens on it (an engine stopped).
    assert_eq!(
        super::EngineEvents::new(&path).open().await.err(),
        Some(NotWatched::Silent)
    );
    let _ = std::fs::remove_file(&path);
    // No socket there (no engine on this host).
    assert_eq!(
        super::EngineEvents::new(std::env::temp_dir().join("ever-one-no-events.sock"))
            .open()
            .await
            .err(),
        Some(NotWatched::Absent)
    );
}

/// A container's event with `attributes` (its labels among them), as the engine writes it.
fn container_event(id: &str, action: &str, attributes: &serde_json::Value) -> String {
    let line = serde_json::json!({
        "status": action, "id": id, "Type": "container", "Action": action,
        "Actor": {"ID": id, "Attributes": attributes},
        "scope": "local", "time": 1_700_000_000_u64,
    });
    format!("{line}\n")
}

/// A network's event about the container `id`: the engine names the container, not its labels.
fn network_event(action: &str, id: &str) -> String {
    let line = serde_json::json!({
        "Type": "network", "Action": action,
        "Actor": {"ID": "net1", "Attributes": {"container": id, "name": "ever-builds", "type": "bridge"}},
        "scope": "local", "time": 1_700_000_000_u64,
    });
    format!("{line}\n")
}

/// What a build's client container says on the stream, from its creation to its removal.
fn a_build(id: &str) -> Vec<String> {
    let build =
        serde_json::json!({ crate::BUILD_LABEL: "01jbuild", "name": "ever-build-01jbuild" });
    vec![
        container_event(id, "create", &build),
        network_event("connect", id),
        container_event(id, "start", &build),
        container_event(id, "die", &build),
        network_event("disconnect", id),
        container_event(id, "destroy", &build),
    ]
}

/// A build's own events, and its joining and leaving a network, are no change; a container that is
/// not a build, on the same network, is. A removed build is forgotten, and at most `MAX_BUILDS` are
/// kept.
#[test]
fn a_builds_own_events_are_no_change() {
    let mut builds = Builds::default();
    for line in a_build("b1") {
        assert!(!is_change(line.as_bytes(), &mut builds), "{line}");
    }
    assert!(builds.0.is_empty(), "the removed build is forgotten");
    // Known-good control: a container that is not a build, on the same network.
    let shop = serde_json::json!({"name": "shop"});
    assert!(is_change(
        container_event("c2", "start", &shop).as_bytes(),
        &mut builds
    ));
    assert!(is_change(
        network_event("connect", "c2").as_bytes(),
        &mut builds
    ));
    assert!(is_change(
        network_event("connect", "b1").as_bytes(),
        &mut builds
    ));
    // Past the bound, a build's own events are still none; its network's are a change.
    let build = serde_json::json!({ crate::BUILD_LABEL: "01jbuild" });
    for n in 0..MAX_BUILDS {
        let line = container_event(&format!("b{n}"), "start", &build);
        assert!(!is_change(line.as_bytes(), &mut builds));
    }
    let over = container_event("over", "start", &build);
    assert!(!is_change(over.as_bytes(), &mut builds));
    assert_eq!(builds.0.len(), MAX_BUILDS);
    assert!(is_change(
        network_event("connect", "over").as_bytes(),
        &mut builds
    ));
}

/// On the stream, a whole build says nothing, the next container's start is the one change.
#[tokio::test]
async fn a_build_on_the_stream_says_nothing() {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (close, closed) = tokio::sync::oneshot::channel();
    let mut parts = a_build("b1");
    parts.push(container_event(
        "c2",
        "start",
        &serde_json::json!({"name": "shop"}),
    ));
    let _server = engine(theirs, "HTTP/1.0 200 OK\r\n\r\n", parts, closed);
    let mut feed = open(Ok(ours)).await.unwrap();
    assert!(feed.next().await, "the shop's start");
    drop(close);
    assert!(!feed.next().await, "and nothing else");
}
