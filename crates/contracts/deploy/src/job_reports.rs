//! What a target says became of a scheduled job's occurrences (spec 040 / H19 decisions 8, 9
//! and 22). A job fires on its target, not in One (decision 7): a node's agent reports each
//! attempt, and on Kubernetes the watch turns Jobs and Pods into the same reports. The target's
//! plugin checks that the report is about a resource placed on it and hands it to this slot as a
//! [`JobRunReport`]; the `jobs` plugin records it as a run row.
//!
//! A report may arrive twice (a node sends again what it is not sure was sent), and the reports
//! of one attempt may arrive out of order: the sink keeps one row per run key and never takes an
//! ended run back to `running`.
//!
//! The same slot answers which of a resource's jobs One holds **suspended** (decision 24): a
//! target's adapter reads them when it compiles the resource's workload, so each apply carries
//! them, and a suspension made between two applies reaches the target through
//! `WorkloadTarget::suspend_jobs`.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde::{Deserialize, Serialize};

/// One attempt of one occurrence of a scheduled job, as its target reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRunReport {
    /// The workspace, project and environment of the resource.
    pub workspace: WorkspaceId,
    /// See [`JobRunReport::workspace`].
    pub project: String,
    /// See [`JobRunReport::workspace`].
    pub environment: String,
    /// The resource (`res_<ULID>`).
    pub resource: String,
    /// The job's name in the resource.
    pub job: String,
    /// The target it ran on.
    pub target: String,
    /// Where on the target: a node's server, a pod.
    pub placement: Option<String>,
    /// The attempt's key on the target: the same for every report of one attempt.
    pub run_key: String,
    /// The occurrence, in milliseconds since the Unix epoch.
    pub occurrence_ms: i64,
    /// The attempt (1 for the first).
    pub attempt: u32,
    /// The release the job came from, when the target knows it.
    pub release: Option<String>,
    /// `running`, `succeeded`, `failed`, `timed_out`, `replaced`, `canceled`, `skipped`,
    /// `missed` or `unknown`.
    pub state: String,
    /// The command's exit code, once it has one.
    pub exit_code: Option<i32>,
    /// Why it ended: `completed`, `failed`, `oom`, `timeout`, `replaced`, `killed`,
    /// `start_error`.
    pub reason: Option<String>,
    /// When it started (milliseconds since the Unix epoch).
    pub started_at_ms: Option<i64>,
    /// When it ended (milliseconds since the Unix epoch).
    pub ended_at_ms: Option<i64>,
    /// The last lines of its output, as the target redacted them.
    pub tail: Option<String>,
    /// Why it could not start, or what went wrong around it.
    pub error: Option<String>,
}

impl JobRunReport {
    /// The states a report may carry.
    pub const STATES: &'static [&'static str] = &[
        "running",
        "succeeded",
        "failed",
        "timed_out",
        "replaced",
        "canceled",
        "skipped",
        "missed",
        "unknown",
    ];

    /// Whether its state is one of [`JobRunReport::STATES`].
    #[must_use]
    pub fn state_is_known(&self) -> bool {
        Self::STATES.contains(&self.state.as_str())
    }
}

/// Records what targets report of scheduled jobs.
#[async_trait]
pub trait JobReportSink: Send + Sync {
    /// Records `report`.
    ///
    /// # Errors
    /// Storage failures.
    async fn report(&self, report: JobRunReport) -> Result<(), OneError>;

    /// The names of `resource`'s jobs that are suspended: they fire nothing on its target.
    ///
    /// # Errors
    /// Storage failures.
    async fn suspended(&self, resource: &str) -> Result<Vec<String>, OneError> {
        let _ = resource;
        Ok(Vec::new())
    }
}

/// The slot the `jobs` plugin fills. The server binds each plugin's copy: only the `jobs` plugin's
/// installs the sink, since another sink would take every target's reports.
#[derive(Clone, Default)]
pub struct JobReports {
    inner: ever_one_core::BoundSlot<dyn JobReportSink>,
}

ever_one_core::single_provider_slot!(JobReports, inner, dyn JobReportSink);

impl std::fmt::Debug for JobReports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobReports").finish_non_exhaustive()
    }
}

impl JobReports {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the sink.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the sink is unchanged.
    pub fn install(&self, sink: Arc<dyn JobReportSink>) -> Result<(), OneError> {
        self.inner.install(sink)
    }

    /// Whether a sink is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner.get().is_some()
    }

    /// Records `report` (dropped when no `jobs` plugin is installed).
    ///
    /// # Errors
    /// The sink's.
    pub async fn report(&self, report: JobRunReport) -> Result<(), OneError> {
        match self.inner.get() {
            Some(s) => s.report(report).await,
            None => Ok(()),
        }
    }

    /// The names of `resource`'s suspended jobs (none when no `jobs` plugin is installed).
    ///
    /// # Errors
    /// The sink's.
    pub async fn suspended(&self, resource: &str) -> Result<Vec<String>, OneError> {
        match self.inner.get() {
            Some(s) => s.suspended(resource).await,
            None => Ok(Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use ever_one_core::{OneError, WorkspaceId};

    use super::{JobReportSink, JobReports, JobRunReport};

    struct Kept(Mutex<Vec<String>>);

    #[async_trait]
    impl JobReportSink for Kept {
        async fn report(&self, report: JobRunReport) -> Result<(), OneError> {
            self.0.lock().unwrap().push(report.run_key);
            Ok(())
        }

        async fn suspended(&self, resource: &str) -> Result<Vec<String>, OneError> {
            Ok(if resource == "res_1" {
                vec!["report".into()]
            } else {
                Vec::new()
            })
        }
    }

    fn report(state: &str) -> JobRunReport {
        JobRunReport {
            workspace: WorkspaceId::new(),
            project: "prj_1".into(),
            environment: "env_1".into(),
            resource: "res_1".into(),
            job: "report".into(),
            target: "tgt_1".into(),
            placement: None,
            run_key: "k1".into(),
            occurrence_ms: 0,
            attempt: 1,
            release: None,
            state: state.into(),
            exit_code: None,
            reason: None,
            started_at_ms: None,
            ended_at_ms: None,
            tail: None,
            error: None,
        }
    }

    #[tokio::test]
    async fn without_a_sink_a_report_is_dropped_and_with_one_it_is_kept() {
        let slot = JobReports::new();
        assert!(!slot.is_installed());
        slot.report(report("running")).await.unwrap();
        let kept = Arc::new(Kept(Mutex::new(Vec::new())));
        slot.install(kept.clone()).unwrap();
        slot.report(report("running")).await.unwrap();
        assert_eq!(*kept.0.lock().unwrap(), ["k1"]);
    }

    /// `target-node` reads the suspended jobs through its own bound copy of the slot.
    #[tokio::test]
    async fn without_a_sink_no_job_is_suspended_and_with_one_the_sink_says() {
        use ever_one_core::SingleProvider as _;

        let root = JobReports::new();
        let node = root.bound_to("target-node").unwrap();
        assert_eq!(node.suspended("res_1").await.unwrap(), [] as [String; 0]);
        root.bound_as_provider("jobs")
            .unwrap()
            .install(Arc::new(Kept(Mutex::new(Vec::new()))))
            .unwrap();
        assert_eq!(node.suspended("res_1").await.unwrap(), ["report"]);
        assert_eq!(node.suspended("res_2").await.unwrap(), [] as [String; 0]);
    }

    /// Another plugin's copy of the slot cannot install a sink, which would take every target's
    /// reports; the `jobs` plugin's sink is kept, for every copy. Control: the provider's copy
    /// installs, and every copy reports to it.
    #[tokio::test]
    async fn only_the_providers_copy_installs_the_sink() {
        use ever_one_core::SingleProvider as _;

        let root = JobReports::new();
        let jobs = root.bound_as_provider("jobs").unwrap();
        let node = root.bound_to("target-node").unwrap();
        let kept = Arc::new(Kept(Mutex::new(Vec::new())));
        jobs.install(kept.clone()).unwrap();
        let taken = Arc::new(Kept(Mutex::new(Vec::new())));
        let refused = node.install(taken.clone()).unwrap_err().to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains("`target-node`"),
            "{refused}"
        );
        for copy in [&root, &jobs, &node] {
            copy.report(report("running")).await.unwrap();
        }
        assert_eq!(*kept.0.lock().unwrap(), ["k1", "k1", "k1"]);
        assert!(
            taken.0.lock().unwrap().is_empty(),
            "the refused sink got a report"
        );
    }

    #[test]
    fn a_state_is_known_or_not() {
        assert!(report("timed_out").state_is_known());
        assert!(!report("pending").state_is_known());
    }
}
