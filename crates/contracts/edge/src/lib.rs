//! `ever-one-edge-api` — the edge contract (spec 027 / H06).
//!
//! Every node runs one reverse proxy, its **edge**, which the node agent drives: One sends the
//! whole [`EdgeState`] with the `edge.apply` command (generation-guarded), the agent resolves each
//! [`Upstream`] to an address from its own readiness state and hands the state to an
//! [`EdgeProvider`]. The default provider is Caddy, configured only through its admin API on a
//! unix socket (`crates/edge-caddy`); [`fake::FakeEdge`] is the in-memory one, and
//! [`conformance`] holds the scenarios every provider passes (A-H06-1), so a native Rust edge can
//! be added later without contract changes.
//!
//! The contract grows additively: a new route field has a default that keeps today's behaviour.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod conformance;
pub mod fake;
pub mod kept;
pub mod names;
pub mod refresh;
pub mod state;
pub mod tunnel;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use kept::KeptCertificate;
pub use names::{
    EdgeGates, EdgeNames, GateCheck, GateGrant, GateOidc, GateRoutes, GateSession, GateVerdict,
    GatedRoute, HostOwner, HostRule, PluginCertificate, RefusedHost, RouteHosts, RouteNames,
    RouteOwner, Serving, gate_lets_in, gate_return,
};
pub use refresh::{EdgeRefresh, Renamed, ScopeRefresher};

pub use state::{
    AccessLog, AcmeSettings, Auth, BasicUser, CertificateBundle, DeliverTo, ERROR_PAGE_CODES,
    EdgeSettings, EdgeState, HSTS, Headers, HttpRoute, L4Health, L4Protocol, L4Route, L4Tls,
    Maintenance, Problem, Protocol, ProxyProtocol, RateLimit, Redirect, Timeouts, Tls, Upstream,
    default_error_page, valid_host,
};

/// Why a provider refused or failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EdgeError {
    /// A state older than the one applied (decision 1): ignored.
    #[error("stale: generation {offered} is older than the applied {applied}")]
    Stale {
        /// The generation applied.
        applied: u64,
        /// The generation offered.
        offered: u64,
    },
    /// The state cannot be served (see [`EdgeState::problems`]).
    #[error("invalid: {0}")]
    Invalid(String),
    /// A route asks for something this provider cannot do yet.
    #[error("not supported by this edge: {0}")]
    Unsupported(String),
    /// No such route.
    #[error("no route `{0}`")]
    NotFound(String),
    /// The proxy cannot be reached now; applying again later may work.
    #[error("the edge is unavailable: {0}")]
    Unavailable(String),
    /// The proxy refused the configuration.
    #[error("the edge failed: {0}")]
    Failed(String),
}

/// What an apply did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    /// The generation now served.
    pub generation: u64,
}

/// Where a host's certificate stands (decision 10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CertificateStatus {
    /// The host.
    pub host: String,
    /// `issued`, `pending`, `failed` or `provided` (a certificate One sent).
    pub state: String,
    /// When it stops being valid (Unix seconds).
    #[serde(default)]
    pub not_after: Option<i64>,
    /// The issuer's name.
    #[serde(default)]
    pub issuer: Option<String>,
    /// The ACME problem detail when it failed.
    #[serde(default)]
    pub detail: Option<String>,
}

/// A certificate the provider obtained itself (HTTP-01 / TLS-ALPN-01), read back so One keeps it
/// (decision 10a).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedCertificate {
    /// The host.
    pub host: String,
    /// The chain (PEM).
    pub chain_pem: String,
    /// The key (PEM); the agent seals it to One before it leaves the node.
    pub key_pem: String,
}

impl std::fmt::Debug for IssuedCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedCertificate")
            .field("host", &self.host)
            .field("key_pem", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// One upstream's load as the proxy sees it (decision 3a): H05's drain waits for `in_flight` to
/// reach zero before it stops a replica.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamLoad {
    /// `host:port`.
    pub address: String,
    /// Requests in flight to it now.
    pub in_flight: u64,
    /// Recent failed attempts (passive checks).
    #[serde(default)]
    pub fails: u64,
}

/// A node's reverse proxy, driven by the agent.
#[async_trait]
pub trait EdgeProvider: Send + Sync {
    /// The provider id (`caddy`, `fake`; `native` reserved).
    fn id(&self) -> &'static str;

    /// Serves `state` atomically. An older generation is refused with [`EdgeError::Stale`]; the
    /// generation already served is accepted without a change.
    ///
    /// # Errors
    /// `Stale`, `Invalid` (see [`EdgeState::problems`]), `Unsupported`, `Unavailable`, `Failed`.
    async fn apply(&self, state: &EdgeState) -> Result<Applied, EdgeError>;

    /// Replaces a route's upstreams without touching anything else (decision 2): requests in
    /// flight to a removed upstream finish; new ones go to the remaining upstreams.
    ///
    /// # Errors
    /// `NotFound` for an unknown route; `Unavailable`, `Failed`.
    async fn set_upstreams(&self, route: &str, upstreams: &[Upstream]) -> Result<(), EdgeError>;

    /// Where each served host's certificate stands.
    ///
    /// # Errors
    /// `Unavailable`, `Failed`.
    async fn certificates(&self) -> Result<Vec<CertificateStatus>, EdgeError>;

    /// The certificates the provider obtained itself since the last call (to keep in One).
    ///
    /// # Errors
    /// `Unavailable`, `Failed`.
    async fn issued(&self) -> Result<Vec<IssuedCertificate>, EdgeError> {
        Ok(Vec::new())
    }

    /// When the certificate the provider holds for `host` stops being valid (Unix seconds);
    /// `None` when it holds none.
    async fn holding(&self, host: &str) -> Option<i64> {
        let _ = host;
        None
    }

    /// Takes certificates One kept (decision 10a) into the provider's own store as if it had
    /// obtained them under `settings`' issuer: it serves them from the next apply on and keeps
    /// renewing them itself. They are not reported by [`EdgeProvider::issued`].
    ///
    /// # Errors
    /// `Unavailable`, `Failed`.
    async fn adopt(
        &self,
        settings: &EdgeSettings,
        certificates: &[IssuedCertificate],
    ) -> Result<(), EdgeError> {
        let _ = (settings, certificates);
        Ok(())
    }

    /// Serves the state last applied again when the proxy lost it (it restarted); nothing when
    /// it still serves it. The agent calls this on its own schedule.
    ///
    /// # Errors
    /// `Unavailable`, `Failed`.
    async fn ensure(&self) -> Result<(), EdgeError> {
        Ok(())
    }

    /// The state served now (upstreams as last switched), if any.
    async fn served(&self) -> Option<EdgeState>;

    /// Requests in flight per upstream (decision 3a); empty when the provider cannot tell.
    ///
    /// # Errors
    /// `Unavailable`, `Failed`.
    async fn in_flight(&self) -> Result<Vec<UpstreamLoad>, EdgeError> {
        Ok(Vec::new())
    }
}
