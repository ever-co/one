//! A-H06-10 on a real edge (spec 027 / H06 decision 17): a route served through a relay tunnel. A
//! stand-in relay takes a client's connection and the agent's own tunnel
//! ([`crate::edge::tunnel::carry`]) dials it back and connects the sandbox's Caddy. The client
//! speaks TLS, by SNI, end to end with the edge (the relay reads nothing of it) and gets the
//! route's upstream; plain HTTP through the tunnel gets the edge's redirect to HTTPS.

use std::time::Duration;

use ever_one_edge_api::conformance::EdgeHarness as _;
use ever_one_edge_api::{EdgeProvider as _, EdgeState, HttpRoute, Tls};
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

use super::harness;
use crate::edge::tunnel::carry;

/// The relay's end of one stream: `client` ⇄ the WebSocket the agent dials (`token` as its bearer),
/// with a half-close (an empty message ends a direction).
async fn relay_one(client: TcpStream, dial: TcpListener, token: String) {
    let (stream, _) = dial.accept().await.unwrap();
    #[expect(
        clippy::result_large_err,
        reason = "the handshake callback's error type is tungstenite's"
    )]
    let check = |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
        let bearer = request
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        assert_eq!(bearer, Some(format!("Bearer {token}").as_str()));
        Ok(response)
    };
    let socket = tokio_tungstenite::accept_hdr_async(stream, check)
        .await
        .unwrap();
    let (mut to_node, mut from_node) = socket.split();
    let (mut client_read, mut client_write) = client.into_split();
    let down = async move {
        let mut buf = vec![0_u8; 16 * 1024];
        loop {
            match client_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if to_node
                        .send(Message::Binary(buf[..n].to_vec().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
        let _ = to_node.send(Message::Binary(Vec::new().into())).await;
        to_node
    };
    let up = async move {
        while let Some(Ok(message)) = from_node.next().await {
            match message {
                Message::Binary(bytes) if bytes.is_empty() => break,
                Message::Binary(bytes) => {
                    if client_write.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = client_write.shutdown().await;
    };
    let (mut to_node, ()) = tokio::join!(down, up);
    let _ = to_node.close().await;
}

/// A relay for one stream to the edge's `port`: the address clients connect to. The stream is
/// carried by the agent's own tunnel, as `edge.tunnel` starts it.
async fn relay(port: u16) -> std::net::SocketAddr {
    let public = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = public.local_addr().unwrap();
    tokio::spawn(async move {
        let (client, _) = public.accept().await.unwrap();
        let dial = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/rt/edge/tunnel/s1", dial.local_addr().unwrap());
        let token = ulid::Ulid::new().to_string();
        let carried = tokio::spawn({
            let token = token.clone();
            async move { carry(&url, &token, port).await }
        });
        relay_one(client, dial, token).await;
        let (up, down) = carried.await.unwrap().unwrap();
        assert!(up > 0 && down > 0, "{up} {down}");
    });
    address
}

/// A-H06-10: a route answers through the relay on a real edge, TLS ended by the edge with its own
/// certificate (the client checks it against the test CA), the upstream reached.
#[tokio::test]
async fn a_route_answers_through_a_relay_tunnel_on_a_real_edge() {
    let Some(h) = harness().await else {
        return;
    };
    let run = ulid::Ulid::new().to_string().to_lowercase();
    let host = format!("home-{}.test", &run[16..]);
    let web = h.upstream("tunnelled").await;
    let mut route = HttpRoute::new("res_a/home", &[host.as_str()], vec![web]);
    route.tls = Tls::Certificate { id: "home".into() };
    h.edge
        .apply(&EdgeState {
            generation: 1,
            http_routes: vec![route],
            certificates: vec![h.ca.certificate("home", &[host.as_str()])],
            settings: h.sandbox.settings(),
            ..EdgeState::default()
        })
        .await
        .unwrap();

    // HTTPS: the client's TLS goes through to the edge, by SNI.
    let tls = relay(h.sandbox.https_port).await;
    let exchange = async {
        let stream = TcpStream::connect(tls).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from(host.clone()).unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(h.ca.client())
            .connect(name, stream)
            .await
            .unwrap();
        let request = format!("GET /through HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        tls.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let _ = tls.read_to_end(&mut answer).await;
        String::from_utf8_lossy(&answer).into_owned()
    };
    let answer = tokio::time::timeout(Duration::from_secs(30), exchange)
        .await
        .unwrap();
    assert!(
        answer.starts_with("HTTP/1.1 200") && answer.contains("upstream=tunnelled"),
        "{answer}"
    );
    assert!(answer.contains("path=/through"), "{answer}");

    // Plain HTTP: the edge answers the tunnel as any client, with its redirect to HTTPS.
    let plain = relay(h.sandbox.http_port).await;
    let exchange = async {
        let mut stream = TcpStream::connect(plain).await.unwrap();
        let request = format!("GET /x HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        String::from_utf8_lossy(&answer).into_owned()
    };
    let answer = tokio::time::timeout(Duration::from_secs(30), exchange)
        .await
        .unwrap();
    assert!(
        answer.starts_with("HTTP/1.1 30")
            && answer.to_ascii_lowercase().contains("location: https://"),
        "{answer}"
    );
}
