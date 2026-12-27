//! One's relay for nodes without public ingress (spec 027 / H06 decision 17).
//!
//! - **Which nodes:** a node target whose `config.ingress` is `relay`, or, with no `ingress` (or
//!   `auto`), one whose agent reports no public address: a home lab behind NAT. `direct` never.
//! - **Listening:** where the installation says (`ONE_EDGE_RELAY_HTTP_LISTEN`,
//!   `ONE_EDGE_RELAY_HTTPS_LISTEN`; neither: no relay). The hosted installation puts both behind a
//!   TCP load balancer at the relay's name, which a tunnelled node's hosts point at.
//! - **A connection:** the relay reads the host it names, the SNI of a TLS handshake on the HTTPS
//!   listener or the `Host` of a plain HTTP request on the HTTP one (at most [`HEAD_MAX`] bytes
//!   within [`HEAD_WAIT`]), and finds the tunnelled node whose sent edge scopes serve that host.
//!   It asks that node to dial back (`edge.tunnel`, one WebSocket per connection, a one-time
//!   token of which it keeps only the hash for [`DIAL_WAIT`]), hands it the bytes it read, and
//!   copies both ways until either side closes. TLS stays between the client and the node's edge:
//!   the relay holds no certificate and reads nothing past the host. ACME's HTTP-01 and
//!   TLS-ALPN-01 reach the node the same way.
//! - **Metering:** each stream's bytes, both ways, are added to `p_target_node.relay_usage` (per
//!   target and day) when it ends, and handed to the [`RelayMeters`] hook, which also decides
//!   whether a workspace may open a stream (H24's plan caps; with no hook bound, every stream is
//!   let through).
//! - **v1 limits:** the dial back meets the connection in the process that accepted it, so
//!   `/rt/edge/tunnel/` is routed to the relay's process (one replica, or path affinity as for the
//!   console). Layer-4 routes and DNS through the relay come later.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use ever_one_core::OneError;
use ever_one_deploy_api::workload_target::{IdempotencyKey, TargetDirectory, TargetRow};
use ever_one_edge_api::tunnel::{RelayMeters, RelayUsage, TunnelOpen, TunnelPort};
use ever_one_node_proto::command::EDGE_TUNNEL;
use futures_util::{SinkExt as _, StreamExt as _};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// The most the relay reads to find the host.
pub const HEAD_MAX: usize = 16 * 1024;
/// How long a client has to name its host.
pub const HEAD_WAIT: Duration = Duration::from_secs(10);
/// How long the node has to dial back.
pub const DIAL_WAIT: Duration = Duration::from_secs(15);
/// The largest read passed on as one message.
const CHUNK: usize = 16 * 1024;

/// Whether `row` serves through the relay.
#[must_use]
pub fn tunnelled(row: &TargetRow) -> bool {
    match row
        .config
        .get("ingress")
        .and_then(serde_json::Value::as_str)
    {
        Some("relay") => true,
        Some("direct") => false,
        _ => row.addresses.v4.is_empty() && row.addresses.v6.is_empty(),
    }
}

/// The host a TLS handshake names (its SNI), from the first bytes of a connection: `Ok(None)`
/// while more bytes are needed, `Err` when they are not a TLS `ClientHello` with a host name.
///
/// # Errors
/// What the bytes are not.
pub fn sni(head: &[u8]) -> Result<Option<String>, &'static str> {
    // The handshake may span records: gather their payloads while they are handshake records.
    let mut hello = Vec::new();
    let mut at = 0;
    loop {
        let Some(header) = head.get(at..at + 5) else {
            return if hello.is_empty() || head.len() < HEAD_MAX {
                Ok(None)
            } else {
                Err("not a TLS handshake")
            };
        };
        if header[0] != 0x16 {
            return Err("not a TLS handshake");
        }
        let len = usize::from(u16::from_be_bytes([header[3], header[4]]));
        let Some(payload) = head.get(at + 5..at + 5 + len) else {
            return Ok(None);
        };
        hello.extend_from_slice(payload);
        at += 5 + len;
        if let Some(found) = client_hello_host(&hello)? {
            return Ok(Some(found));
        }
    }
}

/// The SNI host of a whole `ClientHello` handshake message, or `None` when it is not whole yet.
fn client_hello_host(msg: &[u8]) -> Result<Option<String>, &'static str> {
    let bad = "not a TLS ClientHello";
    let Some(&[kind, a, b, c]) = msg.get(..4) else {
        return Ok(None);
    };
    if kind != 0x01 {
        return Err(bad);
    }
    let len = (usize::from(a) << 16) | (usize::from(b) << 8) | usize::from(c);
    let Some(body) = msg.get(4..4 + len) else {
        return Ok(None);
    };
    let mut r = Reader(body);
    r.skip(2 + 32).ok_or(bad)?; // version, random
    let session = r.u8().ok_or(bad)?;
    r.skip(usize::from(session)).ok_or(bad)?;
    let suites = r.u16().ok_or(bad)?;
    r.skip(usize::from(suites)).ok_or(bad)?;
    let compression = r.u8().ok_or(bad)?;
    r.skip(usize::from(compression)).ok_or(bad)?;
    let total = r.u16().ok_or("no TLS extensions: no host name")?;
    let mut ext = Reader(r.take(usize::from(total)).ok_or(bad)?);
    while !ext.0.is_empty() {
        let kind = ext.u16().ok_or(bad)?;
        let len = ext.u16().ok_or(bad)?;
        let data = ext.take(usize::from(len)).ok_or(bad)?;
        if kind != 0 {
            continue;
        }
        let mut names = Reader(data);
        let list = names.u16().ok_or(bad)?;
        let mut list = Reader(names.take(usize::from(list)).ok_or(bad)?);
        while !list.0.is_empty() {
            let name_type = list.u8().ok_or(bad)?;
            let len = list.u16().ok_or(bad)?;
            let name = list.take(usize::from(len)).ok_or(bad)?;
            if name_type == 0 {
                let name = std::str::from_utf8(name).map_err(|_| bad)?;
                return Ok(Some(normalize(name)));
            }
        }
    }
    Err("the TLS handshake names no host")
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = (self.0.get(..n)?, self.0.get(n..)?);
        self.0 = rest;
        Some(head)
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        self.take(n).map(|_| ())
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }
}

/// The host a plain HTTP request names (its `Host`, without the port), from the first bytes of
/// a connection: `Ok(None)` while its head is not whole.
///
/// # Errors
/// When the head is whole (or too long) and names no host.
pub fn http_host(head: &[u8]) -> Result<Option<String>, &'static str> {
    let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if head.len() >= HEAD_MAX {
            Err("the request's head is too long")
        } else {
            Ok(None)
        };
    };
    let text = std::str::from_utf8(&head[..end]).map_err(|_| "not an HTTP request")?;
    text.split("\r\n")
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("host"))
        .map(|(_, value)| {
            let value = value.trim();
            // `[v6]:port`, `name:port` or a bare name.
            let host = match value.strip_prefix('[') {
                Some(v6) => v6.split(']').next().unwrap_or_default(),
                None => value.split(':').next().unwrap_or_default(),
            };
            Some(normalize(host))
        })
        .ok_or("the request names no host")
}

fn normalize(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// A stream waiting for its node to dial back.
struct Waiting {
    token: [u8; 32],
    until: Instant,
    socket: oneshot::Sender<WebSocket>,
}

/// The relay.
pub struct Relay {
    directory: TargetDirectory,
    pool: PgPool,
    meters: RelayMeters,
    waiting: Mutex<HashMap<String, Waiting>>,
}

impl Relay {
    /// The relay over `directory`'s nodes, keeping usage in `pool`, metered by `meters`.
    #[must_use]
    pub fn new(directory: TargetDirectory, pool: PgPool, meters: RelayMeters) -> Self {
        Self {
            directory,
            pool,
            meters,
            waiting: Mutex::new(HashMap::new()),
        }
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, HashMap<String, Waiting>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for `stream`'s dial back with `token` (its hash kept for [`DIAL_WAIT`]).
    fn wait_for(&self, stream: &str, token: &str) -> oneshot::Receiver<WebSocket> {
        let (tx, rx) = oneshot::channel();
        self.waiting().insert(
            stream.to_owned(),
            Waiting {
                token: token_hash(token),
                until: Instant::now() + DIAL_WAIT,
                socket: tx,
            },
        );
        rx
    }

    /// The sender of `stream`'s socket, when `token` is its token and it still waits: taken, so
    /// a token opens one stream once.
    pub fn take(&self, stream: &str, token: &str) -> Option<oneshot::Sender<WebSocket>> {
        let mut waiting = self.waiting();
        let now = Instant::now();
        waiting.retain(|_, w| w.until > now);
        let matches = waiting
            .get(stream)
            .is_some_and(|w| w.token == token_hash(token));
        if matches {
            waiting.remove(stream).map(|w| w.socket)
        } else {
            None
        }
    }

    /// Takes connections on `listener` for the edge's `port` until the process ends.
    pub async fn serve(self: Arc<Self>, listener: TcpListener, port: TunnelPort) {
        loop {
            match listener.accept().await {
                Ok((client, from)) => {
                    let relay = self.clone();
                    tokio::spawn(async move {
                        if let Err(e) = relay.carry(client, from, port).await {
                            tracing::debug!(%from, error = %e, "relay: a connection ended unserved");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "relay: a connection could not be accepted");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    /// The tunnelled node serving `host`, and its workspace.
    ///
    /// # Errors
    /// The store's.
    pub async fn serving(&self, host: &str) -> Result<Option<TargetRow>, OneError> {
        let targets: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT target_id FROM p_target_node.edge_scopes
              WHERE jsonb_path_exists(state, '$.http_routes[*].hosts[*] ? (@ == $h)',
                                      jsonb_build_object('h', $1::text))
              ORDER BY target_id",
        )
        .bind(host)
        .fetch_all(&self.pool)
        .await
        .map_err(crate::ports::pg)?;
        for target in targets {
            if let Some(row) = self.directory.resolve(&target).await?
                && tunnelled(&row)
            {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    /// One client connection: its host, its node's dial back, then the bytes both ways.
    async fn carry(
        &self,
        mut client: TcpStream,
        from: SocketAddr,
        port: TunnelPort,
    ) -> Result<(), String> {
        let (head, host) = read_host(&mut client, port).await?;
        let Some(row) = self.serving(&host).await.map_err(|e| e.to_string())? else {
            if port == TunnelPort::Http {
                let _ = client.write_all(NOT_HERE).await;
            }
            return Err(format!("no tunnelled node serves `{host}`"));
        };
        let workspace = row.workspace;
        if !self.meters.admit(workspace, &row.id).await {
            if port == TunnelPort::Http {
                let _ = client.write_all(OVER_CAP).await;
            }
            return Err(format!(
                "`{host}`: the workspace's relay allowance is used up"
            ));
        }
        let socket = self.dial_back(&row, port).await?;
        tracing::debug!(%from, %host, target = %row.id, "relay: a stream opened");
        let (up, down) = pipe(client, head, socket).await;
        self.record(&row, up, down).await;
        Ok(())
    }

    /// Asks `row`'s node to dial back for a stream to its edge's `port`, and waits for it.
    async fn dial_back(&self, row: &TargetRow, port: TunnelPort) -> Result<WebSocket, String> {
        let stream = ulid::Ulid::new().to_string().to_ascii_lowercase();
        let token = format!(
            "{}{}",
            ulid::Ulid::new().to_string().to_ascii_lowercase(),
            hex::encode(rand::random::<[u8; 16]>())
        );
        let rx = self.wait_for(&stream, &token);
        let link = self
            .directory
            .link(&row.id)
            .await
            .map_err(|e| e.to_string())?
            .filter(|link| link.connected());
        let Some(link) = link else {
            self.waiting().remove(&stream);
            return Err(format!("the agent of `{}` is not linked", row.name));
        };
        let open = TunnelOpen {
            stream: stream.clone(),
            port,
            token,
        };
        let payload = serde_json::to_value(&open).map_err(|e| e.to_string())?;
        let key = IdempotencyKey::derived(&format!("edge.tunnel:{stream}"));
        if let Err(e) = link.call(EDGE_TUNNEL, payload, key).await {
            self.waiting().remove(&stream);
            return Err(format!("the node did not take the stream: {e}"));
        }
        if let Ok(Ok(socket)) = tokio::time::timeout(DIAL_WAIT, rx).await {
            return Ok(socket);
        }
        self.waiting().remove(&stream);
        Err("the node did not dial back".into())
    }

    /// Adds a stream's bytes to its target's day, and hands them to the hook.
    async fn record(&self, row: &TargetRow, up: u64, down: u64) {
        let as_i64 = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let written = sqlx::query(
            "INSERT INTO p_target_node.relay_usage
                 (target_id, day, workspace_id, streams, bytes_up, bytes_down)
             VALUES ($1, current_date, $2, 1, $3, $4)
             ON CONFLICT (target_id, day) DO UPDATE
                SET streams = relay_usage.streams + 1,
                    bytes_up = relay_usage.bytes_up + EXCLUDED.bytes_up,
                    bytes_down = relay_usage.bytes_down + EXCLUDED.bytes_down,
                    updated_at = now()",
        )
        .bind(&row.id)
        .bind(row.workspace.map(|w| w.to_string()))
        .bind(as_i64(up))
        .bind(as_i64(down))
        .execute(&self.pool)
        .await;
        if let Err(e) = written {
            tracing::warn!(target = %row.id, error = %e, "relay: a stream's usage was not kept");
        }
        self.meters
            .record(&RelayUsage {
                workspace: row.workspace,
                target: row.id.clone(),
                bytes_up: up,
                bytes_down: down,
            })
            .await;
    }
}

/// What a plain HTTP client gets for a host no tunnelled node serves.
const NOT_HERE: &[u8] = b"HTTP/1.1 404 Not Found\r\ncontent-type: text/plain\r\ncontent-length: 34\r\nconnection: close\r\n\r\nNo node serves this host for now.\n";
/// What a plain HTTP client gets when its workspace may not open a stream.
const OVER_CAP: &[u8] = b"HTTP/1.1 429 Too Many Requests\r\ncontent-type: text/plain\r\ncontent-length: 40\r\nconnection: close\r\n\r\nThis host's relay allowance is used up.\n";

/// Reads from `client` until its host is known: the bytes read, and the host.
async fn read_host(client: &mut TcpStream, port: TunnelPort) -> Result<(Vec<u8>, String), String> {
    let mut head = Vec::with_capacity(1024);
    let read = async {
        let mut buf = [0_u8; 2048];
        loop {
            let n = client.read(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("the client closed before naming a host".to_owned());
            }
            head.extend_from_slice(&buf[..n]);
            let found = match port {
                TunnelPort::Https => sni(&head),
                TunnelPort::Http => http_host(&head),
            };
            match found {
                Ok(Some(host)) => return Ok(host),
                Ok(None) if head.len() < HEAD_MAX => {}
                Ok(None) => return Err("no host within the first bytes".to_owned()),
                Err(e) => return Err(e.to_owned()),
            }
        }
    };
    let host = tokio::time::timeout(HEAD_WAIT, read)
        .await
        .map_err(|_| "the client named no host in time".to_owned())??;
    Ok((head, host))
}

/// Copies `client` ⇄ `socket` (`head` first, the bytes already read) until both directions end:
/// the bytes sent up (node → client) and down (client → node). An empty message ends a direction,
/// and the socket closes once both have ended.
async fn pipe(client: TcpStream, head: Vec<u8>, socket: WebSocket) -> (u64, u64) {
    let (mut to_node, mut from_node) = socket.split();
    let (mut client_read, mut client_write) = client.into_split();
    let down = async move {
        let mut sent = head.len() as u64;
        let mut open = to_node.send(Message::Binary(head.into())).await.is_ok();
        let mut buf = vec![0_u8; CHUNK];
        while open {
            match client_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    open = to_node
                        .send(Message::Binary(buf[..n].to_vec().into()))
                        .await
                        .is_ok();
                    sent += n as u64;
                }
            }
        }
        // The client is done writing: the node's edge reads the end.
        let _ = to_node.send(Message::Binary(Vec::new().into())).await;
        (sent, to_node)
    };
    let up = async move {
        let mut received = 0_u64;
        while let Some(message) = from_node.next().await {
            match message {
                Ok(Message::Binary(bytes)) if bytes.is_empty() => break,
                Ok(Message::Binary(bytes)) => {
                    if client_write.write_all(&bytes).await.is_err() {
                        break;
                    }
                    received += bytes.len() as u64;
                }
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = client_write.shutdown().await;
        received
    };
    let ((down, mut to_node), up) = tokio::join!(down, up);
    let _ = to_node.close().await;
    (up, down)
}

#[cfg(test)]
mod tests;
