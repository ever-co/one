//! The server form of the app gateway (spec 088): what stands around `ever-one-app-gateway-core` on a node,
//! in a cluster and on a person's own computer. The core decides, and has no clock, no store and no
//! socket; they are here.
//!
//! - [`serve`]: the program `ever-app-gateway serve`: listener, strict heads, streaming, `WebSockets`, drain.
//! - [`store`]: the steps of the core's store in SQLite or PostgreSQL.
//! - [`shell`]: the loop around the core, which answers what the core needs.
//! - [`link`]: the signed requests to the control plane: the policy, its parts, the reports.
//! - [`vault`]: values that only the gateway can read, and the keys it signs with.
//!
//! What is here may not crash either: one crash answers 500 to every request a copy works on (decision 95).
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::string_slice
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

pub mod link;
pub mod serve;
pub mod shell;
pub mod store;
pub mod vault;
