//! `ever-one-realtime` — the hub, coalescing, the outbox dispatcher and SSE.
//!
//! Every signed-in screen of Ever One is live (constitution IV). The chain is one-directional:
//!
//! ```text
//! action → Postgres transaction (domain change + outbox row) → commit
//!                                    ↓
//!                     dispatcher reads committed rows, projects them
//!                                    ↓
//!                     hub fans out to SSE (and, later, WebSocket) subscribers
//! ```
//!
//! Nothing publishes into the hub except the dispatcher, so "an event on the wire already happened"
//! is a structural property. The stream is never a dependency: every screen renders without it and
//! mutations never ride it. (The console's PTY bytes use their own lossless session channel and
//! never pass through here.)

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod coalesce;
pub mod dispatcher;
pub mod hub;
pub mod public;
pub mod sse;

pub use coalesce::{CoalescePolicy, coalesce, coalesce_events};
pub use dispatcher::{BATCH_SIZE, Dispatcher, PassReport};
pub use hub::{CHANNEL_CAPACITY, Delivery, Hub, Subscriber};
pub use public::{PublicEvent, PublicProjection};
