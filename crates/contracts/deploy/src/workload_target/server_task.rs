//! A server's built-in maintenance tasks (spec 040 decision 26): the work One schedules on a server
//! itself, beside its workloads. The `jobs` plugin keeps each as a job of the server (`scope:
//! server-task`) with a schedule, a history, "run now" and failure events; the target runs one when
//! asked ([`super::WorkloadTarget::server_task`]).

use serde::{Deserialize, Serialize};

/// One built-in task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ServerTask {
    /// Removes the images nothing on the server needs (the current release and the rollback set
    /// of each workload stay).
    #[serde(rename = "engine.prune")]
    EnginePrune,
    /// Lists the operating system's pending updates, its security updates apart; applies none
    /// (applying them is H30's policy).
    #[serde(rename = "os.updates_check")]
    OsUpdatesCheck,
}

impl ServerTask {
    /// Every built-in task.
    pub const ALL: [Self; 2] = [Self::EnginePrune, Self::OsUpdatesCheck];

    /// Its name (`engine.prune`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EnginePrune => "engine.prune",
            Self::OsUpdatesCheck => "os.updates_check",
        }
    }

    /// The task named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == name)
    }

    /// Its schedule until someone changes it (decision 26): `engine.prune` daily at 03:30, the
    /// updates check weekly, on Monday at 05:00.
    #[must_use]
    pub const fn default_schedule(self) -> &'static str {
        match self {
            Self::EnginePrune => "30 3 * * *",
            Self::OsUpdatesCheck => "0 5 * * 1",
        }
    }
}

/// How a run of a task ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerTaskOutcome {
    /// It did its work.
    pub succeeded: bool,
    /// It had nothing to do here (an updates check on a server without `apt`): neither a success
    /// nor a failure.
    #[serde(default)]
    pub skipped: bool,
    /// One line for a person: what it did, or why it could not.
    pub summary: String,
    /// The last lines of what it found (the security updates' packages), at most 4 KiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<String>,
}
