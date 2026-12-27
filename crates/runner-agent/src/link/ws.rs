//! The link as a WebSocket: one binary message per frame, `MessagePack` (spec 025 decision 9).

use std::time::Duration;

use async_trait::async_trait;
use ever_one_node_proto::{Frame, MAX_FRAME_BYTES, SUBPROTOCOL};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::{ConnectError, FrameRx, FrameTx, LinkConfig, WireError};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The sending half.
pub(crate) struct WsTx(SplitSink<Socket, Message>);
/// The receiving half.
pub(crate) struct WsRx(SplitStream<Socket>);

/// `https://one.example` → `wss://one.example/v1/compute/link`.
pub(crate) fn link_url(base: &str) -> Option<String> {
    let base = base.trim_end_matches('/');
    let rest = base
        .strip_prefix("https://")
        .map(|r| format!("wss://{r}"))
        .or_else(|| base.strip_prefix("http://").map(|r| format!("ws://{r}")))?;
    Some(format!("{rest}/v1/compute/link"))
}

/// Opens the WebSocket.
pub(crate) async fn connect(cfg: &LinkConfig) -> Result<(WsTx, WsRx), ConnectError> {
    let url = link_url(&cfg.url)
        .ok_or_else(|| ConnectError::Unreachable("the platform URL is not http(s)".into()))?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|e| ConnectError::Unreachable(e.to_string()))?;
    let headers = request.headers_mut();
    if let Ok(v) = format!("Bearer {}", cfg.token).parse() {
        headers.insert("authorization", v);
    }
    if let Ok(v) = SUBPROTOCOL.parse() {
        headers.insert("sec-websocket-protocol", v);
    }
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME_BYTES))
        .max_frame_size(Some(MAX_FRAME_BYTES));
    let connecting = tokio_tungstenite::connect_async_with_config(request, Some(config), false);
    let socket = match tokio::time::timeout(Duration::from_secs(15), connecting).await {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(response))) => {
            // Only One refuses a token (401); a 403 is what a strict proxy answers an upgrade
            // with, and counts toward the fallback like any other refusal.
            return Err(match response.status().as_u16() {
                401 => ConnectError::Unauthorized,
                status => ConnectError::Refused(status),
            });
        }
        Ok(Err(e)) => return Err(ConnectError::Unreachable(e.to_string())),
        Err(_) => return Err(ConnectError::Unreachable("timed out".into())),
    };
    let (tx, rx) = socket.split();
    Ok((WsTx(tx), WsRx(rx)))
}

#[async_trait]
impl FrameTx for WsTx {
    async fn send(&mut self, frames: &[Frame]) -> Result<(), WireError> {
        for frame in frames {
            let bytes = frame.encode().map_err(|e| WireError(e.to_string()))?;
            self.0
                .feed(Message::Binary(bytes.into()))
                .await
                .map_err(|e| WireError(e.to_string()))?;
        }
        self.0.flush().await.map_err(|e| WireError(e.to_string()))
    }

    async fn close(&mut self) {
        let _ = self.0.close().await;
    }
}

#[async_trait]
impl FrameRx for WsRx {
    async fn recv(&mut self) -> Result<Option<Frame>, WireError> {
        loop {
            return match self.0.next().await {
                None | Some(Ok(Message::Close(_))) => Ok(None),
                Some(Ok(Message::Binary(bytes))) => Frame::decode(&bytes)
                    .map(Some)
                    .map_err(|e| WireError(e.to_string())),
                Some(Ok(Message::Text(text))) => serde_json::from_str(text.as_str())
                    .map_err(|e| WireError(e.to_string()))
                    .and_then(|v| Frame::from_json(v).map_err(|e| WireError(e.to_string())))
                    .map(Some),
                // WebSocket-level pings are answered by the library; they are not frames.
                Some(Ok(_)) => continue,
                Some(Err(e)) => Err(WireError(e.to_string())),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::link_url;

    #[test]
    fn the_link_url_follows_the_platform_url() {
        assert_eq!(
            link_url("https://api.ever.example/").as_deref(),
            Some("wss://api.ever.example/v1/compute/link")
        );
        assert_eq!(
            link_url("http://127.0.0.1:8080").as_deref(),
            Some("ws://127.0.0.1:8080/v1/compute/link")
        );
        assert_eq!(link_url("ftp://x"), None);
    }
}
