//! `ever-one-core` — the foundation tier.
//!
//! The vocabulary every other tier shares: typed ids, the actor behind a request, the event
//! envelope, the ports the core depends on, and the error type. **Tier 0**: it depends on
//! third-party crates only, never on another Ever One crate.
//!
//! It deliberately contains no database driver, no HTTP router and no async runtime, so that the
//! contracts built on it can be unit-tested with no I/O in the build graph.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod access;
pub mod error;
pub mod event;
pub mod ids;
pub mod money;
pub mod ports;
pub mod principal;
pub mod slot;

pub use access::AccessScope;
pub use error::{OneError, Result};
pub use event::{Event, EventType, Topic};
pub use ids::{AccountId, ProjectId, SessionId, WorkspaceId, ordered_ulid};
pub use money::{Currency, Money};
pub use ports::{
    Authorizer, Clock, DenyAll, JobSpec, OutboxSource, PendingEvent, Sealing, SystemClock,
};
pub use principal::Principal;
pub use slot::{BoundSlot, KeyedNames, KeyedSlot, SingleProvider, SlotBinding};
