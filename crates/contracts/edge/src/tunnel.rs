//! Relay tunnels (spec 027 / H06 decision 17): a node without public ingress serves its hosts
//! through One's relay.
//!
//! The relay takes a client's connection, reads the host it names (the SNI of a TLS handshake, or
//! the `Host` of a plain HTTP request), and asks the node that serves that host to dial back, once
//! per connection: the `edge.tunnel` command carries a [`TunnelOpen`]. The agent opens a
//! WebSocket to [`path`] on One with the stream's token as its bearer, connects to its edge's own
//! port ([`TunnelPort`]), and copies bytes both ways (binary messages). An empty binary message
//! ends one direction (a half-close: the other side shuts its write half), and the WebSocket
//! closes once both have ended.
//! TLS stays between the client and the node's edge: the relay never holds a certificate and
//! never reads past the host.

use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use serde::{Deserialize, Serialize};

/// The path prefix of the dial-back WebSocket (a root area, beside `/rt/console`).
pub const TUNNEL_PREFIX: &str = "/rt/edge/tunnel";

/// The dial-back WebSocket of `stream`.
#[must_use]
pub fn path(stream: &str) -> String {
    format!("{TUNNEL_PREFIX}/{stream}")
}

/// Which of the edge's ports a stream goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelPort {
    /// The edge's HTTP port (plain HTTP, ACME's HTTP-01 among it).
    Http,
    /// The edge's HTTPS port (TLS, ended by the edge).
    Https,
}

/// `edge.tunnel`'s payload: dial back for one client connection.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TunnelOpen {
    /// The stream's id (`[a-z0-9]`, at most 64): the last segment of [`path`].
    pub stream: String,
    /// The edge port the stream goes to.
    pub port: TunnelPort,
    /// The stream's one-time token, the WebSocket's bearer: One keeps only its hash, for a few
    /// seconds.
    pub token: String,
}

impl std::fmt::Debug for TunnelOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunnelOpen")
            .field("stream", &self.stream)
            .field("port", &self.port)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// Whether `stream` is a stream id One hands out: `[a-z0-9]`, 1 to 64 characters.
#[must_use]
pub fn valid_stream(stream: &str) -> bool {
    !stream.is_empty()
        && stream.len() <= 64
        && stream
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// One stream's bytes through the relay, when it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayUsage {
    /// The target's workspace (`None`: a platform target).
    pub workspace: Option<WorkspaceId>,
    /// The node's target (`tgt_…`).
    pub target: String,
    /// Bytes from the node to the client.
    pub bytes_up: u64,
    /// Bytes from the client to the node.
    pub bytes_down: u64,
}

/// What meters the relay (decision 17: metered and capped per plan, H24).
#[async_trait]
pub trait RelayMeter: Send + Sync {
    /// Whether `workspace` may open another stream to `target` now.
    async fn admit(&self, workspace: Option<WorkspaceId>, target: &str) -> bool;

    /// A stream ended with `usage`.
    async fn record(&self, usage: &RelayUsage);
}

/// The relay's meters (H24 registers its plan caps here). With none, every stream is let through
/// and only the relay's own usage rows count it.
#[derive(Clone, Default)]
pub struct RelayMeters {
    inner: Arc<RwLock<Vec<Arc<dyn RelayMeter>>>>,
}

impl fmt::Debug for RelayMeters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayMeters").finish_non_exhaustive()
    }
}

impl RelayMeters {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a meter.
    pub fn register(&self, meter: Arc<dyn RelayMeter>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(meter);
    }

    fn all(&self) -> Vec<Arc<dyn RelayMeter>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether every meter lets `workspace` open a stream to `target`.
    pub async fn admit(&self, workspace: Option<WorkspaceId>, target: &str) -> bool {
        for meter in self.all() {
            if !meter.admit(workspace, target).await {
                return false;
            }
        }
        true
    }

    /// Hands every meter a stream's `usage`.
    pub async fn record(&self, usage: &RelayUsage) {
        for meter in self.all() {
            meter.record(usage).await;
        }
    }
}

/// Where the relay's listeners are bound, once it has started them. A setting with port 0 lets
/// the system pick the port, and this says which, so nothing has to choose a free port before
/// the relay binds it (another process could take it in between).
#[derive(Debug, Clone, Default)]
pub struct RelayListeners {
    inner: Arc<RwLock<Vec<(TunnelPort, SocketAddr)>>>,
}

impl RelayListeners {
    /// None bound yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The relay bound its listener for `port` at `address` (the last one counts).
    pub fn bound(&self, port: TunnelPort, address: SocketAddr) {
        let mut all = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        all.retain(|(p, _)| *p != port);
        all.push((port, address));
    }

    /// Where the listener for `port` is bound, if the relay started one.
    #[must_use]
    pub fn address(&self, port: TunnelPort) -> Option<SocketAddr> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(p, _)| *p == port)
            .map(|(_, address)| *address)
    }
}

#[cfg(test)]
mod tests {
    use super::{RelayListeners, TunnelOpen, TunnelPort, path, valid_stream};

    /// A listener's address is kept per port, the last binding counting; a port never bound has
    /// none. Control: a clone sees what the original was told.
    #[test]
    fn the_relay_listeners_say_where_each_port_is_bound() {
        let listeners = RelayListeners::new();
        assert_eq!(listeners.address(TunnelPort::Http), None);
        let seen = listeners.clone();
        listeners.bound(TunnelPort::Http, "127.0.0.1:4100".parse().unwrap());
        listeners.bound(TunnelPort::Https, "127.0.0.1:4200".parse().unwrap());
        listeners.bound(TunnelPort::Http, "127.0.0.1:4101".parse().unwrap());
        assert_eq!(
            seen.address(TunnelPort::Http),
            Some("127.0.0.1:4101".parse().unwrap())
        );
        assert_eq!(
            seen.address(TunnelPort::Https),
            Some("127.0.0.1:4200".parse().unwrap())
        );
    }

    /// The payload round-trips, keeps its token out of `Debug`, and refuses unknown fields; a
    /// stream id is lowercase letters and digits.
    #[test]
    fn the_tunnel_payload_and_its_stream_id() {
        let open: TunnelOpen = serde_json::from_value(serde_json::json!({
            "stream": "01kfz", "port": "https", "token": "t0ken",
        }))
        .unwrap();
        assert_eq!(open.port, TunnelPort::Https);
        assert!(!format!("{open:?}").contains("t0ken"));
        assert!(
            serde_json::from_value::<TunnelOpen>(serde_json::json!({
                "stream": "a", "port": "http", "token": "t", "url": "x",
            }))
            .is_err()
        );
        assert_eq!(path("01kfz"), "/rt/edge/tunnel/01kfz");
        assert!(valid_stream("01kfz9"));
        assert!(!valid_stream(""));
        assert!(!valid_stream("A1"));
        assert!(!valid_stream("../x"));
        assert!(!valid_stream(&"a".repeat(65)));
    }
}
