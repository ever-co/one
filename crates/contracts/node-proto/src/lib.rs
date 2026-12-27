//! `ever-one-node-proto` — the node protocol, version 1 (spec 025 / H04).
//!
//! One process on a server, the node agent (`ever-one connect`), keeps one outbound **link** to
//! Ever One. This crate is everything the two ends agree on, and nothing else:
//!
//! - [`frame`]: the frames of the link ([`Frame`]) and their two encodings: `MessagePack` on the
//!   wire, JSON in tests and over the long-poll fallback. The tag `pty` is reserved and never
//!   sent: interactive sessions run through the console relay (decision 9).
//! - [`command`]: a command and its result, the error codes, and **the command catalogue**
//!   ([`command::V1`] and the names later specs reserved, [`command::EXTENSIONS`]).
//! - [`negotiate`]: which protocol version two ends speak.
//! - [`task`]: the states of a long-running host operation (decision 13a).
//! - [`facts`]: what a node says about itself (decision 17).
//! - [`gateway`]: the node's app gateway (spec 088 / H67): `app_gateway.apply` and `app_gateway.look`.
//! - [`doctor`]: server validation (decision 3): one check, used by the agent's `doctor` command
//!   and by the SSH bootstrap's `validate` step.
//! - [`identity`]: the node certificate's SAN, the `hello` proof and the command signature
//!   messages (decisions 8, 8a, 14).
//! - [`dispatch`]: the [`NodeCommands`] slot other plugins send commands through (the `compute`
//!   plugin fills it), and the [`NodeSinks`] registry that receives a node's events, log batches
//!   and metric batches.
//!
//! # How it grows
//!
//! Everything here is additive (hosting conventions, "shared contracts grow additively"):
//!
//! - a **command** is a name and a JSON payload. A new one is a new row in the catalogue; an
//!   agent that does not know it answers [`command::ErrorCode::UNSUPPORTED`], and One only plans
//!   with the commands an agent advertised in its `hello`;
//! - a **capability** is a key in [`frame::Hello::capabilities`], an open map;
//! - a **fact** the typed [`facts::Facts`] does not name goes in [`facts::Facts::extra`];
//! - an agent's **role** ([`frame::Hello::role`]) and a link's **mode** are open strings with
//!   named constants;
//! - a **frame type** a peer does not know decodes as [`Frame::Unknown`] and is ignored;
//! - every field added later has a default, so an older peer's frame still decodes.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod command;
pub mod dispatch;
pub mod doctor;
pub mod facts;
pub mod frame;
pub mod gateway;
pub mod identity;
pub mod job;
pub mod negotiate;
pub mod policy;
pub mod probe;
pub mod release;
pub mod run;
pub mod runtime;
pub mod task;
pub mod volume;

pub use command::{Command, CommandResult, ErrorCode, Outcome};
pub use dispatch::{
    Answer, AskHandler, CommandError, CommandRequest, LinkInfo, NodeAsks, NodeCommands,
    NodeDispatcher, NodeSink, NodeSinks,
};
pub use facts::Facts;
pub use frame::{Ask, Direction, Frame, Hello, ProtoError, Reply, Welcome};
pub use task::{TaskState, TaskStatus};

/// The WebSocket subprotocol of the link.
pub const SUBPROTOCOL: &str = "ever-node.v1";

/// Protocol version 1.
pub const V1: u16 = 1;

/// The versions this build speaks, oldest first.
pub const SUPPORTED: &[u16] = &[V1];

/// The largest frame either side accepts, encoded.
pub const MAX_FRAME_BYTES: usize = 1 << 20;

/// Each side sends a frame (a `ping` when idle) at least this often (decision 9).
pub const PING_EVERY_MS: u64 = 5_000;

/// A side that received nothing for this long takes the link as lost (decision 9, plan §4a).
pub const SILENT_AFTER_MS: u64 = 15_000;
