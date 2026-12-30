//! `ever-one-programs` — durable programs (spec 023, H02): named state machines whose state lives
//! in Postgres, so a restart of every process loses no operation.
//!
//! The job queue runs single jobs at least once; it does not remember where a multi-step
//! operation stopped. A **program** does: each step commits its transition (the new label, the new
//! state, the timeline row, the outbox event) together with the step's own writes, so the next
//! worker — after a crash, a deploy, a lost lease — continues at the step that has not committed.
//!
//! ```text
//! Plugin                      crates/programs                        Postgres
//! ──────                      ───────────────                        ────────
//! impl Program ─── register ─▶ Engine (registry by kind)
//! Engine::start(tx, …) ───────────────────────────────────────────▶  one_program (+ NOTIFY)
//!                             worker: LISTEN one_program_wake,
//!                                     earliest next_run_at, 10 s sweep
//!                             claim (lease 120 s, heartbeat 30 s) ─▶ UPDATE … FOR UPDATE SKIP LOCKED
//!                             step under its budget (no tx open)
//!                             commit: transition + step writes ────▶ one_program, one_program_event,
//!                                                                    one_outbox, semaphores
//! ```
//!
//! **What a step must do.** Return a [`Flow`] (or a [`StepError`]); make external side effects
//! idempotent by [`StepCx::idempotency_key`]; make outbound calls before it writes through
//! [`StepCx::tx`], which begins the transaction its writes commit in.
//!
//! The engine is a T2 primitive beside the outbox and the job queue (Q-H02-1): every hosting
//! plugin defines programs, and plugins may not depend on each other.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod cx;
mod definition;
mod engine;
#[cfg(feature = "harness")]
pub mod harness;
mod hooks;
mod lease;
mod metrics;
mod model;
pub mod reconcile;
mod run;
mod store;
pub mod surface;
pub mod upkeep;
pub mod window;
pub mod worker;

pub use cx::StepCx;
pub use definition::{Definition, ErasedProgram, Program, contribute, kind_is_valid, owner_of};
pub use engine::{
    Engine, EngineBuilder, EventView, HEARTBEAT, LEASE, ListFilter, ProgramView, Request, Starter,
};
pub use hooks::{Crash, Faults, Hooks, NoHooks, Point};
pub use lease::{LeaseScope, StepLease};
pub use model::{
    CANCEL, CHECKUP, Child, ChildOptions, DEFAULT_MAX_ATTEMPTS, DEFAULT_STEP_BUDGET, Flow, Label,
    MAX_STEP_BUDGET, OnConflict, ProgramId, Returned, SignalSpec, Spec, StartOptions, Started,
    Status, StepError, StepResult, Until, WAKE, WaitReason,
};
pub use run::{BACKOFF_BASE, BACKOFF_CAP, Stop, backoff};
pub use store::{STAFF_TOPIC, WAKE_CHANNEL, topic_for, transition_data};
pub use surface::{Programs, ProgramsSurface};
pub use window::{Interval, MaintenanceWindow, Weekday, next_fitting};

/// The programs' migrations, in the core's bookkeeping (schema `core`, tables `one_program*`).
pub const MIGRATIONS: &[ever_one_plugin_api::Migration] = &[
    ever_one_plugin_api::Migration {
        version: 20_261_107_200_000,
        name: "programs",
        sql: include_str!("../migrations/20261107200000_programs.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_115_120_000,
        name: "program_request_key",
        sql: include_str!("../migrations/20261115120000_program_request_key.sql"),
    },
];

/// The programs' migration set.
#[must_use]
pub const fn migration_set() -> ever_one_plugin_api::MigrationSet {
    ever_one_plugin_api::MigrationSet {
        schema: "core",
        migrations: MIGRATIONS,
    }
}

/// The fields of each program event subscribers may see (decision 13): never the state.
pub const EVENT_FIELDS: &[(&str, &[&str])] = &[
    (
        "program.transition",
        &["id", "kind", "subject", "label", "status", "attempt"],
    ),
    ("program.overdue", &["id", "kind", "subject", "label"]),
    ("program.recovered", &["id", "kind", "subject", "label"]),
    ("program.needs_human", &["id", "kind", "subject", "label"]),
    ("program.drift", &["id", "kind", "subject", "item"]),
];

#[cfg(test)]
mod tests {
    use super::MIGRATIONS;

    #[test]
    fn every_migration_file_is_registered() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let registered: Vec<&str> = MIGRATIONS.iter().map(|m| m.name).collect();
        for entry in std::fs::read_dir(dir).expect("migrations dir") {
            let name = entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .to_string();
            if let Some(stem) = name.strip_suffix(".sql") {
                let logical = stem.split_once('_').map_or(stem, |(_, rest)| rest);
                assert!(registered.contains(&logical), "{name} is not in MIGRATIONS");
            }
        }
        assert!(super::migration_set().is_well_ordered());
    }
}
