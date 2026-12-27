//! Fault injection for the engine's tests (the harness's crash points and the known-good
//! controls). In the product binary every hook is the no-op and every fault is off.

use crate::model::ProgramId;

/// Where in a step a hook is called.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Point {
    /// After the claim, before the step runs (and before its effect).
    BeforeStep,
    /// After the step returned (its effect done), before its transaction commits.
    BeforeCommit,
    /// After the commit, before the worker moves on.
    AfterCommit,
}

/// The process "died" at a hook: the engine drops the step without committing and without
/// releasing the lease, exactly as `kill -9` would leave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crash;

/// Called at each [`Point`]. Returning [`Crash`] abandons the program there.
pub trait Hooks: Send + Sync {
    /// The hook.
    ///
    /// # Errors
    /// [`Crash`] to simulate the process dying at this point.
    fn at(&self, point: Point, program: &ProgramId, label: &str) -> Result<(), Crash>;
}

/// The product's hooks: nothing happens.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHooks;

impl Hooks for NoHooks {
    fn at(&self, _point: Point, _program: &ProgramId, _label: &str) -> Result<(), Crash> {
        Ok(())
    }
}

/// Deliberately broken behaviours for the known-good controls of the acceptance tests
/// (constitution VII). All off in the product.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Faults {
    /// Claim and commit without the lease (A-H02-2's control: two workers run one program).
    pub ignore_lease: bool,
    /// Decrement a taken semaphore to zero instead of by the snapshot (A-H02-12's control).
    pub decrement_live: bool,
    /// Send no `NOTIFY` (A-H02-14's sweep path).
    pub drop_notifications: bool,
}
