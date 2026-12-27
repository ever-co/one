//! What the scheduler keeps across a restart of the agent (spec 040 / H19 decision 8), in the
//! agent's state directory ([`FILE`]):
//!
//! - per job, its schedule and the last instant it accounted for: after the agent (or its host)
//!   was down, the occurrences since are caught up (the newest still within its starting
//!   deadline runs, the rest are `missed`), at most [`MAX_CATCH_UP`] back;
//! - the runs it started: their containers were removed when the agent started again (the
//!   sweep), so each is reported `unknown`;
//! - the retries waiting for their back-off, which still start.
//!
//! It holds no variable's value: names, schedules, keys and times.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{Active, Attempt, ms};

/// The file in the agent's state directory.
pub const FILE: &str = "job-schedule.json";
/// The furthest back a catch-up looks.
pub const MAX_CATCH_UP: Duration = Duration::from_hours(7 * 24);

/// A job's schedule and the last instant it accounted for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Job {
    pub(super) cron: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) timezone: Option<String>,
    pub(super) last_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SavedAttempt {
    job: String,
    occurrence_ms: i64,
    number: u32,
    due_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Run {
    attempt: SavedAttempt,
    key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    release: String,
    workspace: String,
    resource: String,
}

/// The scheduler's state as kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Saved {
    #[serde(default)]
    pub(super) jobs: BTreeMap<String, Job>,
    #[serde(default)]
    pub(super) active: Vec<Run>,
    #[serde(default)]
    pub(super) waiting: Vec<SavedAttempt>,
}

pub(super) fn at(millis: i64) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(millis) * 1_000_000).ok()
}

impl SavedAttempt {
    pub(super) fn of(a: &Attempt) -> Self {
        Self {
            job: a.job.clone(),
            occurrence_ms: ms(a.occurrence),
            number: a.number,
            due_ms: ms(a.due),
        }
    }

    pub(super) fn attempt(&self) -> Option<Attempt> {
        Some(Attempt {
            job: self.job.clone(),
            occurrence: at(self.occurrence_ms)?,
            number: self.number,
            due: at(self.due_ms)?,
        })
    }
}

impl Run {
    pub(super) fn of(a: &Active) -> Self {
        Self {
            attempt: SavedAttempt::of(&a.attempt),
            key: a.run_key.clone(),
            release: a.release.clone(),
            workspace: a.workspace.clone(),
            resource: a.resource.clone(),
        }
    }

    pub(super) fn active(&self) -> Option<Active> {
        Some(Active {
            attempt: self.attempt.attempt()?,
            run_key: self.key.clone(),
            release: self.release.clone(),
            workspace: self.workspace.clone(),
            resource: self.resource.clone(),
            replaced: false,
        })
    }
}

/// The file in `dir`.
pub(super) fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// What the file holds (nothing when it is absent or unreadable).
pub(super) fn load(path: &Path) -> Saved {
    let Ok(bytes) = std::fs::read(path) else {
        return Saved::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "jobs: the scheduler's kept state could not be read");
        Saved::default()
    })
}

/// Writes `saved` to `path` whole (a new file, then renamed over the old one).
pub(super) fn store(path: &Path, saved: &Saved) {
    let Ok(bytes) = serde_json::to_vec(saved) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)) {
        tracing::warn!(error = %e, "jobs: the scheduler's state could not be kept");
    }
}
