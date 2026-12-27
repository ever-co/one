//! `ever-one-edge-caddy` — the default edge provider (spec 027 / H06 decision 1): Caddy
//! (Apache-2.0), run by the agent as a labelled container with host networking and configured only
//! through its admin API on a unix socket, never a TCP admin port, never a file a person edits.
//!
//! [`compile`] turns an [`EdgeState`] into Caddy's whole JSON configuration (loaded atomically
//! with `POST /load`); every upstream list carries an `@id`, so a rollout switches upstreams with
//! one `PATCH` without reloading the rest (decision 2). [`CaddyEdge`] is the agent-side applier
//! (an [`ever_one_edge_api::EdgeProvider`] over the [`Admin`] API); the agent's `edge` module runs
//! Caddy's container and hands it the states One sends.
//!
//! The compiled shape: one server on the HTTPS port (`h1`, `h2`, and `h3` on UDP when HTTP/3 is
//! on) for TLS hosts, one on the HTTP port that redirects TLS hosts to HTTPS (Caddy answers ACME
//! HTTP-01 challenges on it first) and serves the plain-HTTP hosts; routes ordered longest path
//! first, each ending in a terminal handler; a final `404` for unknown hosts. Route options that
//! this provider cannot serve yet are refused by name ([`Refusal`]).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

mod compile;
mod provider;

pub use compile::{
    GATEWAY_STREAMS_KEPT, Options, ROUTE_FIELD, Refusal, compile, proxy_id, upstreams,
};
#[cfg(unix)]
pub use provider::UnixAdmin;
pub use provider::{
    ACCESS_SOCKET, ADMIN_SOCKET, Admin, CaddyEdge, FRONT_LINK, GATE_SOCKET, GATEWAY_FOLDER,
    INNER_FOLDER, INNER_SOCKET, Layout, Modules, issuer_key, validity,
};

/// Let's Encrypt's production directory (decision 8's default issuer).
pub const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";
