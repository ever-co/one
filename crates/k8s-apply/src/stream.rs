//! Streaming calls to an API server (spec 028 / H07 decision 25): `pods/exec` over a WebSocket
//! with the `v5.channel.k8s.io` subprotocol.
//!
//! The connection goes to the same place a [`crate::Client`]'s requests go: the address it was
//! pinned to, the TLS name its certificate is checked against, the cluster's CA, and the same
//! credential. One frame = one channel byte and its payload: `0` standard input, `1` standard
//! output, `2` standard error, `3` the command's status (a `Status` document), `255` close (the
//! payload names the channel; v5 closes standard input this way).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::KubeError;

/// The subprotocol every exec session speaks.
pub const EXEC_PROTOCOL: &str = "v5.channel.k8s.io";

/// How long opening a stream may take.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// Where and how streams reach an API server.
#[derive(Clone)]
pub struct StreamConfig {
    /// The address to connect to (the pinned one).
    pub connect_to: SocketAddr,
    /// The name the server's certificate is checked against (and the request's host).
    pub server_name: String,
    /// The API server's path prefix (`""` for most).
    pub base_path: String,
    /// The CA to trust; the public roots when empty.
    pub roots: Vec<CertificateDer<'static>>,
    /// A client certificate and its key, when that is the credential.
    pub identity: Option<(Vec<CertificateDer<'static>>, Arc<PrivateKeyDer<'static>>)>,
    /// The bearer token (empty with a client certificate).
    pub token: String,
}

impl std::fmt::Debug for StreamConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamConfig")
            .field("connect_to", &self.connect_to)
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

impl StreamConfig {
    /// A configuration from PEM text: the cluster's CA (none: the public roots) and, when that is
    /// the credential, a client certificate with its key.
    ///
    /// # Errors
    /// A CA, certificate or key that is not PEM.
    pub fn from_pem(
        connect_to: SocketAddr,
        server_name: impl Into<String>,
        base_path: impl Into<String>,
        ca_pem: Option<&str>,
        identity_pem: Option<(&str, &str)>,
        token: impl Into<String>,
    ) -> Result<Self, String> {
        use rustls::pki_types::pem::PemObject as _;
        let certs = |pem: &str, what: &str| -> Result<Vec<CertificateDer<'static>>, String> {
            let certs = CertificateDer::pem_slice_iter(pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("{what}: {e}"))?;
            if certs.is_empty() {
                return Err(format!("{what} holds no certificate"));
            }
            Ok(certs)
        };
        let roots = match ca_pem {
            Some(pem) => certs(pem, "the cluster's CA")?,
            None => Vec::new(),
        };
        let identity = match identity_pem {
            None => None,
            Some((cert, key)) => Some((
                certs(cert, "the client certificate")?,
                Arc::new(
                    PrivateKeyDer::from_pem_slice(key.as_bytes())
                        .map_err(|e| format!("the client key: {e}"))?,
                ),
            )),
        };
        Ok(Self {
            connect_to,
            server_name: server_name.into(),
            base_path: base_path.into(),
            roots,
            identity,
            token: token.into(),
        })
    }
}

/// What an exec session sends back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Bytes on standard output.
    Stdout(Vec<u8>),
    /// Bytes on standard error.
    Stderr(Vec<u8>),
    /// The command ended with this code.
    Exit(i32),
}

/// An open exec session.
pub struct ExecStream {
    ws: WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>,
}

impl std::fmt::Debug for ExecStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecStream").finish_non_exhaustive()
    }
}

fn transport(e: impl std::fmt::Display) -> KubeError {
    KubeError::Transport(e.to_string())
}

/// The exit code a `Status` document states: `0` on success, the `ExitCode` cause on a non-zero
/// exit, else `1` (the command could not run).
#[must_use]
pub fn exit_code(status: &Value) -> i32 {
    if status["status"] == "Success" {
        return 0;
    }
    status["details"]["causes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["reason"] == "ExitCode")
        .and_then(|c| c["message"].as_str())
        .and_then(|m| m.parse().ok())
        .unwrap_or(1)
}

impl ExecStream {
    /// Opens `path` (`/api/v1/namespaces/…/pods/…/exec?…`) as an exec session.
    ///
    /// # Errors
    /// The server was not reached ([`KubeError::Transport`]), or refused the upgrade
    /// ([`KubeError::Status`] with its status).
    pub async fn open(config: &StreamConfig, path: &str) -> Result<Self, KubeError> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        if config.roots.is_empty() {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        } else {
            for root in &config.roots {
                roots.add(root.clone()).map_err(transport)?;
            }
        }
        let builder = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(transport)?
            .with_root_certificates(roots);
        let mut tls = match &config.identity {
            None => builder.with_no_client_auth(),
            Some((chain, key)) => builder
                .with_client_auth_cert(chain.clone(), key.clone_key())
                .map_err(transport)?,
        };
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let name = ServerName::try_from(config.server_name.clone()).map_err(transport)?;
        let open = async {
            let tcp = TcpStream::connect(config.connect_to)
                .await
                .map_err(transport)?;
            let stream = tokio_rustls::TlsConnector::from(Arc::new(tls))
                .connect(name, tcp)
                .await
                .map_err(transport)?;
            let host = if config.server_name.contains(':') {
                format!("[{}]", config.server_name)
            } else {
                config.server_name.clone()
            };
            let url = format!(
                "wss://{host}:{}{}{path}",
                config.connect_to.port(),
                config.base_path
            );
            let mut request = url.into_client_request().map_err(transport)?;
            let headers = request.headers_mut();
            headers.insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(EXEC_PROTOCOL),
            );
            if !config.token.is_empty() {
                headers.insert(
                    "Authorization",
                    HeaderValue::from_str(&format!("Bearer {}", config.token))
                        .map_err(transport)?,
                );
            }
            match tokio_tungstenite::client_async(request, stream).await {
                Ok((ws, _)) => Ok(Self { ws }),
                Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                    let body = response
                        .body()
                        .as_ref()
                        .map(|b| String::from_utf8_lossy(b).chars().take(300).collect())
                        .unwrap_or_default();
                    Err(KubeError::Status {
                        status: reqwest::StatusCode::from_u16(response.status().as_u16())
                            .unwrap_or(reqwest::StatusCode::BAD_GATEWAY),
                        doing: "opening",
                        path: path.split('?').next().unwrap_or(path).to_owned(),
                        body,
                    })
                }
                Err(e) => Err(transport(e)),
            }
        };
        tokio::time::timeout(OPEN_TIMEOUT, open)
            .await
            .map_err(|_| transport("opening the stream timed out"))?
    }

    /// Sends bytes to the command's standard input.
    ///
    /// # Errors
    /// The session has ended.
    pub async fn stdin(&mut self, bytes: &[u8]) -> Result<(), KubeError> {
        let mut frame = Vec::with_capacity(bytes.len() + 1);
        frame.push(0);
        frame.extend_from_slice(bytes);
        self.ws
            .send(Message::Binary(frame.into()))
            .await
            .map_err(transport)
    }

    /// Closes the command's standard input (v5's close frame for channel 0).
    ///
    /// # Errors
    /// The session has ended.
    pub async fn close_stdin(&mut self) -> Result<(), KubeError> {
        self.ws
            .send(Message::Binary(vec![255, 0].into()))
            .await
            .map_err(transport)
    }

    /// Tells the terminal its new size.
    ///
    /// # Errors
    /// The session has ended.
    pub async fn resize(&mut self, cols: u16, rows: u16) -> Result<(), KubeError> {
        let mut frame = vec![4];
        frame.extend_from_slice(
            serde_json::json!({ "Width": cols, "Height": rows })
                .to_string()
                .as_bytes(),
        );
        self.ws
            .send(Message::Binary(frame.into()))
            .await
            .map_err(transport)
    }

    /// The next frame; `None` once the session is over.
    pub async fn next(&mut self) -> Option<Frame> {
        loop {
            let message = self.ws.next().await?.ok()?;
            let bytes = match message {
                Message::Binary(b) => b.to_vec(),
                Message::Text(t) => t.as_bytes().to_vec(),
                Message::Close(_) => return None,
                _ => continue,
            };
            let Some((&channel, payload)) = bytes.split_first() else {
                continue;
            };
            match channel {
                1 if !payload.is_empty() => return Some(Frame::Stdout(payload.to_vec())),
                2 if !payload.is_empty() => return Some(Frame::Stderr(payload.to_vec())),
                3 => {
                    let status: Value = serde_json::from_slice(payload).unwrap_or(Value::Null);
                    return Some(Frame::Exit(exit_code(&status)));
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::exit_code;

    #[test]
    fn the_status_channel_gives_the_exit_code() {
        assert_eq!(exit_code(&json!({ "status": "Success" })), 0);
        assert_eq!(
            exit_code(&json!({ "status": "Failure", "reason": "NonZeroExitCode",
                               "details": { "causes": [{ "reason": "ExitCode", "message": "3" }] } })),
            3
        );
        assert_eq!(
            exit_code(&json!({ "status": "Failure", "message": "executable not found" })),
            1
        );
    }
}
