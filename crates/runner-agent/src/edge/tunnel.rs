//! `edge.tunnel` (spec 027 / H06 decision 17): a node without public ingress serves its hosts
//! through One's relay. For each client connection the relay took, One asks the agent to dial back:
//! the agent connects to its edge's own port (HTTP or HTTPS, on this host), opens a WebSocket to
//! One's [`ever_one_edge_api::tunnel::path`] with the stream's one-time token as its bearer, and
//! copies bytes both ways (binary messages) until either side closes. The edge ends TLS as for any
//! client; the agent never reads what passes.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_edge_api::tunnel::{TunnelOpen, TunnelPort, path, valid_stream};
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use crate::link::{CommandHandler, TaskContext};

/// How long the dial back may take before the stream is given up.
const DIAL: Duration = Duration::from_secs(10);

/// The largest read passed on as one message.
const CHUNK: usize = 16 * 1024;

/// Where the node's edge listens: its HTTP and HTTPS ports on this host.
#[async_trait]
pub trait EdgePorts: Send + Sync {
    /// The port of `which`.
    async fn port(&self, which: TunnelPort) -> u16;
}

/// The ports of the state the edge serves (its settings'), else the standard ones.
#[async_trait]
impl EdgePorts for super::Edge {
    async fn port(&self, which: TunnelPort) -> u16 {
        let settings = self
            .provider()
            .served()
            .await
            .map(|s| s.settings)
            .unwrap_or_default();
        match which {
            TunnelPort::Http => settings.http_port,
            TunnelPort::Https => settings.https_port,
        }
    }
}

/// `https://one.example` → `wss://one.example/rt/edge/tunnel/<stream>`.
#[must_use]
pub fn tunnel_url(base: &str, stream: &str) -> Option<String> {
    let base = base.trim_end_matches('/');
    let rest = base
        .strip_prefix("https://")
        .map(|r| format!("wss://{r}"))
        .or_else(|| base.strip_prefix("http://").map(|r| format!("ws://{r}")))?;
    Some(format!("{rest}{}", path(stream)))
}

/// The command: One's URL (the link's), and where the edge listens.
pub struct EdgeTunnel {
    base: String,
    ports: Arc<dyn EdgePorts>,
}

impl EdgeTunnel {
    /// Dials back to One at `base` for streams to the edge on `ports`.
    #[must_use]
    pub fn new(base: &str, ports: Arc<dyn EdgePorts>) -> Self {
        Self {
            base: base.to_owned(),
            ports,
        }
    }
}

#[async_trait]
impl CommandHandler for EdgeTunnel {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(open) = serde_json::from_value::<TunnelOpen>(command.payload.clone()) else {
            return Outcome::error(
                ErrorCode::INVALID,
                "the payload is `{ stream, port: http | https, token }`",
            );
        };
        if !valid_stream(&open.stream) {
            return Outcome::error(ErrorCode::INVALID, "`stream` is `[a-z0-9]`, at most 64");
        }
        let Some(url) = tunnel_url(&self.base, &open.stream) else {
            return Outcome::error(ErrorCode::INVALID, "the platform URL is not http(s)");
        };
        let port = self.ports.port(open.port).await;
        let stream = open.stream.clone();
        // The answer goes back at once; the stream runs on its own.
        tokio::spawn(async move {
            match carry(&url, &open.token, port).await {
                Ok((up, down)) => {
                    tracing::debug!(stream = %open.stream, up, down, "edge: a tunnel stream ended");
                }
                Err(e) => {
                    tracing::warn!(stream = %open.stream, error = %e, "edge: a tunnel stream failed");
                }
            }
        });
        Outcome::Ok {
            value: json!({ "stream": stream }),
        }
    }

    async fn run_task(&self, command: &Command, _task: &TaskContext) -> Outcome {
        self.handle(command).await
    }
}

/// Connects to the edge on `port`, dials `url` with `token`, and copies until both directions
/// end: the bytes sent up (edge → One) and down (One → edge).
///
/// # Errors
/// Why the edge or One could not be reached.
pub async fn carry(url: &str, token: &str, port: u16) -> Result<(u64, u64), String> {
    let edge = tokio::time::timeout(DIAL, tokio::net::TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| format!("the edge on port {port} did not answer"))?
        .map_err(|e| format!("the edge on port {port}: {e}"))?;
    let mut request = url.into_client_request().map_err(|e| e.to_string())?;
    let bearer = format!("Bearer {token}")
        .parse()
        .map_err(|_| "the token is not a header value".to_owned())?;
    request.headers_mut().insert("authorization", bearer);
    let (socket, _) = tokio::time::timeout(DIAL, tokio_tungstenite::connect_async(request))
        .await
        .map_err(|_| "One's relay did not answer".to_owned())?
        .map_err(|e| format!("One's relay: {e}"))?;
    let (mut to_one, mut from_one) = socket.split();
    let (mut edge_read, mut edge_write) = edge.into_split();
    // An empty message ends a direction (a half-close); the socket closes once both have ended.
    let up = async move {
        let mut sent = 0_u64;
        let mut buf = vec![0_u8; CHUNK];
        loop {
            match edge_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if to_one
                        .send(Message::Binary(buf[..n].to_vec().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    sent += n as u64;
                }
            }
        }
        let _ = to_one.send(Message::Binary(Vec::new().into())).await;
        (sent, to_one)
    };
    let down = async move {
        let mut received = 0_u64;
        while let Some(message) = from_one.next().await {
            match message {
                Ok(Message::Binary(bytes)) if bytes.is_empty() => break,
                Ok(Message::Binary(bytes)) => {
                    if edge_write.write_all(&bytes).await.is_err() {
                        break;
                    }
                    received += bytes.len() as u64;
                }
                Ok(Message::Close(_)) | Err(_) => break,
                // Pings are answered by the library; text is not part of a stream.
                Ok(_) => {}
            }
        }
        let _ = edge_write.shutdown().await;
        received
    };
    let ((up, mut to_one), down) = tokio::join!(up, down);
    let _ = to_one.close().await;
    Ok((up, down))
}

#[cfg(test)]
mod tests {
    use super::tunnel_url;

    #[test]
    fn the_dial_back_url_follows_the_platform_url() {
        assert_eq!(
            tunnel_url("https://api.ever.example/", "01kfz").as_deref(),
            Some("wss://api.ever.example/rt/edge/tunnel/01kfz")
        );
        assert_eq!(
            tunnel_url("http://127.0.0.1:8080", "a1").as_deref(),
            Some("ws://127.0.0.1:8080/rt/edge/tunnel/a1")
        );
        assert_eq!(tunnel_url("ftp://x", "a1"), None);
    }
}
