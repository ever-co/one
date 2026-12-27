//! A-H67-31, its middle part: 2,000 open `WebSockets` and 2,000 open event streams pass without buffering.
//! All are open at once; each message and event is sent only when the round before was seen at every one
//! of them, so a gateway that held anything back would never finish a round.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "this is a test, and it says what it measured"
)]

mod running;

use std::time::{Duration, Instant};

use futures_util::{StreamExt as _, stream};
use http_body_util::BodyExt as _;
use running::{App, Gateway, NOTES, connect, empty, signed_in, to_notes};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use ever_one_app_gateway_server::serve::Limits;

/// Of each kind, as A-H67-31 says.
const OPEN: usize = 2_000;

/// How many are opened at the same time.
const OPENING: usize = 50;

const ROUNDS: u32 = 3;

/// Five times the slowest round seen on a loaded machine.
const ROUND_MOST: Duration = Duration::from_secs(60);

/// Room for the connections: four ends of each in this one program.
#[cfg(unix)]
fn room() {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    let (_, hard) = getrlimit(Resource::RLIMIT_NOFILE).expect("the limit");
    let wanted = 65_536.min(hard);
    setrlimit(Resource::RLIMIT_NOFILE, wanted, hard).expect("more files");
}

#[cfg(not(unix))]
fn room() {}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_thousand_sockets_and_streams_pass_as_they_come() {
    room();
    let app = App::start().await;
    let limits = Limits {
        recheck: Duration::from_secs(10),
        ..Limits::default()
    };
    let gateway = Gateway::start(app.port, limits).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let begun = Instant::now();

    let front = gateway.front;
    let streams = stream::iter(0..OPEN).map(|_| {
        let session = session.clone();
        async move {
            let mut send = connect(front).await;
            let answer = send.send_request(to_notes("GET", "/events", Some(&session), empty()));
            let answer = answer.await.expect("an answer");
            assert_eq!(answer.status(), 200);
            (send, answer.into_body())
        }
    });
    let mut streams: Vec<_> = streams.buffer_unordered(OPENING).collect().await;
    let sockets = stream::iter(0..OPEN).map(|_| {
        let session = session.clone();
        async move {
            let mut request = format!("ws://{NOTES}/socket")
                .into_client_request()
                .expect("a request");
            let fields = request.headers_mut();
            fields.insert(
                "cookie",
                running::cookie(&session).parse().expect("a field"),
            );
            fields.insert(
                "origin",
                format!("https://{NOTES}").parse().expect("a field"),
            );
            let stream = TcpStream::connect(front).await.expect("it listens");
            let (socket, answer) = tokio_tungstenite::client_async(request, stream)
                .await
                .expect("the WebSocket opens");
            assert_eq!(answer.status(), 101);
            socket
        }
    });
    let mut sockets: Vec<_> = sockets.buffer_unordered(OPENING).collect().await;
    eprintln!(
        "{OPEN} streams and {OPEN} sockets open after {:?}",
        begun.elapsed()
    );

    for round in 1..=ROUNDS {
        let begun = Instant::now();
        app.next();
        let want = format!("data: {round}\n\n");
        let events = stream::iter(streams.iter_mut()).for_each_concurrent(None, |(_, body)| {
            let want = want.clone();
            async move {
                let frame = body.frame().await.expect("an event").expect("an event");
                let data = frame.into_data().expect("data");
                assert_eq!(String::from_utf8_lossy(&data), want);
            }
        });
        let messages =
            stream::iter(sockets.iter_mut()).for_each_concurrent(None, |socket| async move {
                let said = socket.next().await.expect("a message").expect("a message");
                assert_eq!(said, Message::Text(round.to_string().into()));
            });
        let both = async { tokio::join!(events, messages) };
        tokio::time::timeout(ROUND_MOST, both)
            .await
            .expect("the round in time");
        eprintln!("round {round} seen everywhere after {:?}", begun.elapsed());
    }
}
