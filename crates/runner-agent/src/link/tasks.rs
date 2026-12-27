//! The task journal (spec 025 decision 13a): a command that may outlive one round trip runs as a
//! task named by its idempotency key, and its state is written down so that it survives a reconnect
//! and an agent restart.
//!
//! - One record per task in `<state>/tasks/<sha256 of the key>.json` (0600), the task's leftovers
//!   (what its handler kept between steps) in the directory next to it, `….d/`.
//! - At load, a task that was still `in_progress` was cut short by a restart: it is recorded as
//!   `failed` with the next step (`task.clean`, then the same key again). It never runs twice.
//! - A finished task's record stays until `task.clean`; records that ended more than
//!   [`KEEP_ENDED_FOR`] ago are dropped at load.
//!
//! Without a state directory the journal lives in memory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ever_one_node_proto::command::Failure;
use ever_one_node_proto::task::{TaskState, TaskStatus};

/// How long a finished task's record is kept when nobody cleans it.
pub const KEEP_ENDED_FOR: Duration = Duration::from_hours(30 * 24);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The record's file name: keys are free text, file names are not.
fn name_of(key: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
    digest
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
}

/// Why `task.clean` did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanError {
    /// The task still runs.
    Running,
}

/// The agent's tasks, by key.
#[derive(Debug, Default)]
pub struct Tasks {
    dir: Option<PathBuf>,
    map: Mutex<HashMap<String, TaskStatus>>,
}

impl Tasks {
    /// A journal kept in memory only.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// The journal under `state_dir` (in memory without one), with the tasks a restart cut
    /// short recorded as failed.
    #[must_use]
    pub fn load(state_dir: Option<&Path>) -> Self {
        let Some(dir) = state_dir.map(|d| d.join("tasks")) else {
            return Self::in_memory();
        };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::error!(error = %e, "tasks: the journal directory could not be made; in memory only");
            return Self::in_memory();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let tasks = Self {
            dir: Some(dir.clone()),
            map: Mutex::new(HashMap::new()),
        };
        let now = now_ms();
        let keep = u64::try_from(KEEP_ENDED_FOR.as_millis()).unwrap_or(u64::MAX);
        let entries = std::fs::read_dir(&dir).map(Iterator::flatten);
        for entry in entries.into_iter().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(mut status) = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<TaskStatus>(&bytes).ok())
            else {
                tracing::warn!(file = %path.display(), "tasks: an unreadable record was left");
                continue;
            };
            if status
                .ended_at_ms
                .is_some_and(|ended| now.saturating_sub(ended) > keep)
            {
                tasks.forget(&status.key);
                continue;
            }
            if status.state == TaskState::InProgress {
                status.state = TaskState::Failed;
                status.ended_at_ms = Some(now);
                status.error = Some("the agent restarted while the task ran".into());
                status.failure = Some(Failure::new(
                    "run",
                    "send `task.clean` for this key, then the same key again to run it anew",
                ));
                tasks.keep(&status);
            }
            tasks
                .map
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(status.key.clone(), status);
        }
        tasks
    }

    fn keep(&self, status: &TaskStatus) {
        let Some(dir) = &self.dir else {
            return;
        };
        let path = dir.join(format!("{}.json", name_of(&status.key)));
        let written = serde_json::to_vec(status)
            .map_err(std::io::Error::other)
            .and_then(|bytes| write_private(&path, &bytes));
        if let Err(e) = written {
            tracing::error!(key = %status.key, error = %e, "tasks: a record could not be written");
        }
    }

    fn forget(&self, key: &str) {
        let Some(dir) = &self.dir else {
            return;
        };
        let name = name_of(key);
        let _ = std::fs::remove_file(dir.join(format!("{name}.json")));
        let _ = std::fs::remove_dir_all(dir.join(format!("{name}.d")));
    }

    /// The task of `key`, when there is one.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<TaskStatus> {
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    /// Records a new task; `false` when the key already has one (nothing changes).
    pub fn begin(&self, status: &TaskStatus) -> bool {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        if map.contains_key(&status.key) {
            return false;
        }
        self.keep(status);
        map.insert(status.key.clone(), status.clone());
        true
    }

    /// Records where a task stands now.
    pub fn update(&self, status: &TaskStatus) {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        self.keep(status);
        map.insert(status.key.clone(), status.clone());
    }

    /// The directory a task keeps its leftovers in, made on first use (none in memory).
    #[must_use]
    pub fn scratch(&self, key: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?.join(format!("{}.d", name_of(key)));
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir)
    }

    /// `task.clean`: removes a finished task's record and leftovers. `Ok(false)` when there was
    /// no such task.
    ///
    /// # Errors
    /// [`CleanError::Running`] for a task that still runs (nothing is removed).
    pub fn clean(&self, key: &str) -> Result<bool, CleanError> {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        match map.get(key) {
            Some(status) if status.state == TaskState::InProgress => Err(CleanError::Running),
            Some(_) => {
                map.remove(key);
                self.forget(key);
                Ok(true)
            }
            None => {
                // Leftovers of a record that could not be read are removed too.
                self.forget(key);
                Ok(false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_node_proto::task::{TaskState, TaskStatus};

    use super::{CleanError, Tasks, name_of};

    fn running(key: &str) -> TaskStatus {
        TaskStatus {
            key: key.into(),
            command: "engine.install".into(),
            state: TaskState::InProgress,
            started_at_ms: Some(1),
            ..TaskStatus::default()
        }
    }

    #[test]
    fn a_task_cut_short_by_a_restart_is_failed_and_says_what_to_do() {
        let dir = std::env::temp_dir().join(format!("ever-one-tasks-{}", ulid::Ulid::new()));
        let first = Tasks::load(Some(&dir));
        assert!(first.begin(&running("prg_1:install:1")));
        assert!(
            !first.begin(&running("prg_1:install:1")),
            "one record per key"
        );
        let mut done = running("prg_1:pull:1");
        assert!(first.begin(&done));
        done.state = TaskState::Succeeded;
        done.result = serde_json::json!({ "digest": "sha256:1" });
        done.ended_at_ms = Some(u64::MAX / 2);
        first.update(&done);
        let leftover = first.scratch("prg_1:install:1").unwrap().join("part");
        std::fs::write(&leftover, b"half").unwrap();
        drop(first);

        let second = Tasks::load(Some(&dir));
        let cut = second.get("prg_1:install:1").unwrap();
        assert_eq!(cut.state, TaskState::Failed);
        assert!(cut.failure.unwrap().next_step.contains("task.clean"));
        assert_eq!(
            second.get("prg_1:pull:1").unwrap(),
            done,
            "a finished task stays"
        );
        // `task.clean` removes the record and the leftovers; a second clean finds nothing.
        assert_eq!(second.clean("prg_1:install:1"), Ok(true));
        assert!(!leftover.exists());
        assert_eq!(second.clean("prg_1:install:1"), Ok(false));
        assert!(Tasks::load(Some(&dir)).get("prg_1:install:1").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_running_task_is_not_cleaned_and_old_records_are_dropped() {
        let dir = std::env::temp_dir().join(format!("ever-one-tasks-{}", ulid::Ulid::new()));
        let tasks = Tasks::load(Some(&dir));
        assert!(tasks.begin(&running("k1")));
        assert_eq!(tasks.clean("k1"), Err(CleanError::Running));
        assert!(tasks.get("k1").is_some());
        let mut old = running("k2");
        old.state = TaskState::Failed;
        old.ended_at_ms = Some(1);
        assert!(tasks.begin(&old));
        drop(tasks);
        let again = Tasks::load(Some(&dir));
        assert!(again.get("k2").is_none(), "ended long ago");
        assert!(
            !dir.join("tasks")
                .join(format!("{}.json", name_of("k2")))
                .exists(),
            "its file is gone too"
        );
        // In memory: the same rules, nothing on disk.
        let mem = Tasks::in_memory();
        assert!(mem.begin(&running("k3")) && mem.scratch("k3").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keys_become_file_names() {
        assert_eq!(name_of("a").len(), 64);
        assert_ne!(name_of("a"), name_of("b"));
        assert!(
            name_of("../../etc/passwd")
                .chars()
                .all(|c| c.is_ascii_hexdigit())
        );
    }
}
