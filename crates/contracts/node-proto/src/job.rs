//! Scheduled jobs on a node (spec 040 / H19 decision 8): the full-state `apply` carries the jobs
//! of the workloads it covers ([`JobSpec`], in [`crate::runtime::NodeState::jobs`]). The agent
//! fires each at its schedule's occurrences, in the zone it names, as a run of the process it
//! names (the same container a `run.start` makes, see [`crate::run`]), and reports what became of
//! every occurrence ([`JobReport`], as an event of kind [`JOB_RUN_STARTED`], [`JOB_RUN_ENDED`],
//! [`JOB_RUN_SKIPPED`] or [`JOB_RUN_MISSED`]).
//!
//! A job's own variables are plain values; its process's secrets come with its template, fetched
//! just in time. Neither a spec nor a report holds a secret's value.
//!
//! A job One holds suspended comes `suspended` in each apply; one suspended or resumed between
//! two applies comes in a [`JOBS_SUSPEND`] command ([`JobsSuspend`]), which holds over every
//! apply of the same scope older than it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The label a job's run carries: the job's name.
pub const LABEL_JOB: &str = "ever.job";
/// The label a job's run carries: its occurrence (RFC 3339, UTC).
pub const LABEL_OCCURRENCE: &str = "ever.occurrence";

/// A job's run started.
pub const JOB_RUN_STARTED: &str = "job.run.started";
/// A job's run ended (its state says how).
pub const JOB_RUN_ENDED: &str = "job.run.ended";
/// An occurrence was not run: the job's previous run was still going (`forbid`).
pub const JOB_RUN_SKIPPED: &str = "job.run.skipped";
/// An occurrence could not start within the job's starting deadline.
pub const JOB_RUN_MISSED: &str = "job.run.missed";

/// `jobs.suspend`: which of one scope's jobs are suspended ([`JobsSuspend`]).
pub const JOBS_SUSPEND: &str = "jobs.suspend";

/// `server.task`: run one of the server's built-in maintenance tasks now ([`ServerTaskAsk`],
/// answered with a [`ServerTaskReport`]; spec 040 decision 26).
pub const SERVER_TASK: &str = "server.task";

/// The most runs of jobs a node runs at once, unless the agent is told otherwise (decision 15).
pub const MAX_CONCURRENT_DEFAULT: usize = 4;

/// What an occurrence does while the job's previous run is still going (decision 11).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Concurrency {
    /// It is recorded `skipped`.
    #[default]
    Forbid,
    /// It runs beside the other.
    Allow,
    /// The running one is stopped (`replaced`) and it runs.
    Replace,
}

/// One scheduled job, as the node runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    /// The workspace, project and environment it belongs to.
    pub workspace: String,
    /// See [`JobSpec::workspace`].
    pub project: String,
    /// See [`JobSpec::workspace`].
    pub environment: String,
    /// The resource (its key on the target).
    pub resource: String,
    /// The job's name, unique in its resource.
    pub name: String,
    /// The process whose image and configuration its runs use: one the same state applies.
    pub process: String,
    /// The release it comes from (empty when the caller names none).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub release: String,
    /// Its schedule: five fields or a nickname (`crates/contracts/schedule`).
    pub cron: String,
    /// The zone its schedule is read in (an IANA name); UTC when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// A suspended job fires nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suspended: bool,
    /// The command and its arguments (a script is lowered to `[interpreter, "-c", script]`).
    pub command: Vec<String>,
    /// Variables set or replaced, plain values only.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Whether its runs get the process's volumes (all of them, or none).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub volumes: bool,
    /// What an occurrence does while the previous run still goes.
    #[serde(default)]
    pub concurrency: Concurrency,
    /// Seconds after its occurrence a run may still start.
    pub starting_deadline_s: u32,
    /// Seconds a run may take.
    pub active_deadline_s: u32,
    /// Further attempts after a failed run.
    #[serde(default)]
    pub retries: u32,
    /// Seconds before the first further attempt; each next one waits twice as long.
    #[serde(default)]
    pub backoff_base_s: u32,
    /// The longest wait between two attempts.
    #[serde(default)]
    pub backoff_max_s: u32,
    /// CPU in thousandths of a core and memory in MiB (0: the process's).
    #[serde(default)]
    pub cpu_millis: u32,
    /// See [`JobSpec::cpu_millis`].
    #[serde(default)]
    pub memory_mib: u32,
    /// Each run inside a ready replica of the process instead of a container of its own (spec
    /// 040 decision 16). Sent only to a node that says it runs them (`extra.jobs.exec`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exec: bool,
}

impl JobSpec {
    /// The job's key on the node: `<environment>/<resource>/<name>`.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}/{}/{}", self.environment, self.resource, self.name)
    }

    /// The workload it belongs to ([`crate::runtime::scope_key`]).
    #[must_use]
    pub fn scope(&self) -> String {
        crate::runtime::scope_key(&self.environment, &self.resource)
    }

    /// Seconds to wait before attempt `attempt` (2 for the first further attempt): the base,
    /// doubled for each attempt after it, at most the longest wait (the deploy contract's
    /// `JobBackoff::wait_s(attempt - 2)`).
    #[must_use]
    pub fn backoff_s(&self, attempt: u32) -> u32 {
        let factor = 2_u32
            .checked_pow(attempt.saturating_sub(2))
            .unwrap_or(u32::MAX);
        self.backoff_base_s
            .saturating_mul(factor)
            .min(self.backoff_max_s)
    }

    /// What is wrong with it, before anything fires.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.name.is_empty() {
            out.push("a job has no name".to_owned());
        }
        if self.process.is_empty() {
            out.push(format!("job `{}` names no process", self.name));
        }
        if self.command.is_empty() {
            out.push(format!("job `{}` has no command", self.name));
        }
        if self.active_deadline_s == 0 {
            out.push(format!("job `{}` has no deadline", self.name));
        }
        out
    }
}

/// What became of one occurrence's attempt: the data of a `job.run.*` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobReport {
    /// The job ([`JobSpec::key`]).
    pub job: String,
    /// Its workspace and resource.
    pub workspace: String,
    /// See [`JobReport::workspace`].
    pub resource: String,
    /// The run's key: the same for every report of one attempt.
    pub run_key: String,
    /// The occurrence, in milliseconds since the Unix epoch.
    pub occurrence_ms: i64,
    /// The attempt (1 for the first).
    pub attempt: u32,
    /// The release the job came from.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub release: String,
    /// `running`, `succeeded`, `failed`, `timed_out`, `replaced`, `canceled`, `skipped`,
    /// `missed` or `unknown`.
    pub state: String,
    /// The command's exit code, once it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Why it ended: `completed`, `failed`, `oom`, `timeout`, `replaced`, `killed`,
    /// `start_error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When it started and ended (milliseconds since the Unix epoch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    /// See [`JobReport::started_at_ms`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    /// The last lines of its output ([`crate::run::tail`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<String>,
    /// Why it could not start, or what went wrong around it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl JobReport {
    /// The event kind this report travels as.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self.state.as_str() {
            "running" => JOB_RUN_STARTED,
            "skipped" => JOB_RUN_SKIPPED,
            "missed" => JOB_RUN_MISSED,
            _ => JOB_RUN_ENDED,
        }
    }
}

/// The payload of [`JOBS_SUSPEND`]: which jobs of one scope are suspended, as of when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobsSuspend {
    /// The workload ([`crate::runtime::scope_key`]).
    pub scope: String,
    /// When the server read the set, in the units of an apply's generation (microseconds since
    /// the Unix epoch): an apply of the scope with an older generation does not undo it, a newer
    /// one carries the set itself.
    pub as_of: u64,
    /// The names of the scope's suspended jobs; the others fire.
    #[serde(default)]
    pub suspended: Vec<String>,
}

/// The payload of [`SERVER_TASK`]: the task by its name (`engine.prune`, `os.updates_check`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerTaskAsk {
    /// The task's name.
    pub task: String,
}

/// How a run of a server task ended, as the agent answers [`SERVER_TASK`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerTaskReport {
    /// `succeeded`, `failed`, or `skipped` (nothing to do on this server).
    pub state: String,
    /// One line for a person.
    pub summary: String,
    /// The last lines of what it found, at most [`crate::run::TAIL_BYTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{Concurrency, JobReport, JobSpec, JobsSuspend, ServerTaskAsk};

    fn job() -> JobSpec {
        JobSpec {
            workspace: "ws_1".into(),
            project: "prj_1".into(),
            environment: "env_1".into(),
            resource: "res_1".into(),
            name: "report".into(),
            process: "web".into(),
            release: String::new(),
            cron: "0 2 * * *".into(),
            timezone: Some("Europe/Berlin".into()),
            suspended: false,
            command: vec!["bin/report".into()],
            env: std::collections::BTreeMap::new(),
            volumes: false,
            concurrency: Concurrency::Forbid,
            starting_deadline_s: 300,
            active_deadline_s: 3600,
            retries: 3,
            backoff_base_s: 10,
            backoff_max_s: 25,
            cpu_millis: 0,
            memory_mib: 0,
            exec: false,
        }
    }

    #[test]
    fn the_back_off_doubles_up_to_its_longest_wait() {
        let j = job();
        assert_eq!(
            (
                j.backoff_s(2),
                j.backoff_s(3),
                j.backoff_s(4),
                j.backoff_s(40)
            ),
            (10, 20, 25, 25)
        );
        assert_eq!(j.key(), "env_1/res_1/report");
        assert_eq!(j.problems(), Vec::<String>::new());
    }

    #[test]
    fn a_spec_reads_with_its_defaults_and_a_report_names_its_event() {
        let j: JobSpec = serde_json::from_value(serde_json::json!({
            "workspace": "ws_1", "project": "prj_1", "environment": "env_1", "resource": "res_1",
            "name": "report", "process": "web", "cron": "@hourly", "command": ["true"],
            "starting_deadline_s": 300, "active_deadline_s": 60,
        }))
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(j.concurrency, Concurrency::Forbid);
        assert!(!j.suspended && !j.volumes && j.timezone.is_none());
        let mut r = JobReport {
            job: j.key(),
            workspace: j.workspace.clone(),
            resource: j.resource.clone(),
            run_key: "job-1".into(),
            occurrence_ms: 0,
            attempt: 1,
            release: String::new(),
            state: "running".into(),
            exit_code: None,
            reason: None,
            started_at_ms: None,
            ended_at_ms: None,
            tail: None,
            error: None,
        };
        assert_eq!(r.kind(), super::JOB_RUN_STARTED);
        r.state = "missed".into();
        assert_eq!(r.kind(), super::JOB_RUN_MISSED);
        r.state = "timed_out".into();
        assert_eq!(r.kind(), super::JOB_RUN_ENDED);
    }

    #[test]
    fn a_suspension_names_its_scope_and_when_and_takes_nothing_else() {
        let s: JobsSuspend = serde_json::from_value(serde_json::json!({
            "scope": "env_1/res_1", "as_of": 7, "suspended": ["report"],
        }))
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((s.scope.as_str(), s.as_of), ("env_1/res_1", 7));
        assert_eq!(s.suspended, ["report"]);
        let none: JobsSuspend =
            serde_json::from_value(serde_json::json!({ "scope": "env_1/res_1", "as_of": 8 }))
                .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(none.suspended, Vec::<String>::new());
        assert!(
            serde_json::from_value::<JobsSuspend>(serde_json::json!({
                "scope": "env_1/res_1", "as_of": 8, "resumed": ["report"],
            }))
            .is_err()
        );
    }

    /// Spec 040 decision 26: a server task is asked by its name and nothing else.
    #[test]
    fn a_server_task_is_asked_by_its_name_alone() {
        let ask: ServerTaskAsk =
            serde_json::from_value(serde_json::json!({ "task": "engine.prune" })).unwrap();
        assert_eq!(ask.task, "engine.prune");
        assert!(
            serde_json::from_value::<ServerTaskAsk>(
                serde_json::json!({ "task": "engine.prune", "script": "rm -rf /" })
            )
            .is_err()
        );
    }
}
