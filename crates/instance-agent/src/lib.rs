//! `ever-one-instance-agent` — the agent runtime (spec 016; instance-agent spec): the
//! `ever-instance-agent` binary on every agent machine. It enrolls once, keeps its identity fresh,
//! takes tasks over the link from the instance's controller (Ever Ops first), drives a runtime adapter
//! (Claude Code, Codex, `OpenHands`, `OpenClaw`), meters every activity transition, builds the work diary,
//! brokers secrets and model calls, and serves operator sessions.
//!
//! The wire is `ever-one-instance-proto` (the Runtime API Ever One owns); nothing here is specific to
//! one controller, tenant or provider (IA B9).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod adapters;
pub mod app;
pub mod cli;
pub mod config;
pub mod diary;
pub mod enroll;
pub mod export;
pub mod health;
pub mod hook;
pub mod identity;
pub mod ipc;
pub mod launcher;
pub mod link;
pub mod mcp;
pub mod meter;
pub mod notify;
pub mod policy;
pub mod redact;
pub mod relay;
pub mod release;
pub mod renew;
pub mod secrets;
pub mod sessions;
pub mod store;
pub mod supervisor;
pub mod workdir;

/// This binary's version (`hello.agent_version`, meter, health).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
