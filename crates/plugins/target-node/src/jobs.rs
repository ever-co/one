//! What a node reports of its scheduled jobs (spec 040 / H19 decision 8): the agent sends a
//! `job.run.*` event for each attempt of each occurrence ([`JobReport`]); this sink hands it to
//! the platform's [`JobReports`] slot, where the `jobs` plugin records it as a run row.
//!
//! **A node reports only its own jobs.** The resource must be placed on a node target whose server
//! is the one that sent the event, in the event's workspace and environment; anything else is
//! dropped, as a node's status and logs are ([`crate::status`]). A per-ref instance's jobs
//! (`res_x@ref`) are not reported yet: the instance has a lifecycle of its own (spec H12).

use std::sync::Arc;

use ever_one_core::OneError;
use ever_one_deploy_api::job_reports::{JobReports, JobRunReport};
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_node_proto::frame::Event;
use ever_one_node_proto::job::{
    JOB_RUN_ENDED, JOB_RUN_MISSED, JOB_RUN_SKIPPED, JOB_RUN_STARTED, JobReport,
};
use ever_one_resources_api::slots::ResourceSpecs;

use crate::status::Skipped;

/// Turns a node's job reports into the platform's.
#[derive(Clone)]
pub struct JobsSink {
    directory: TargetDirectory,
    specs: ResourceSpecs,
    reports: JobReports,
}

impl std::fmt::Debug for JobsSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobsSink").finish_non_exhaustive()
    }
}

/// Whether `kind` is the kind of a job's report.
fn is_job_report(kind: &str) -> bool {
    [
        JOB_RUN_STARTED,
        JOB_RUN_ENDED,
        JOB_RUN_SKIPPED,
        JOB_RUN_MISSED,
    ]
    .contains(&kind)
}

/// `(environment, resource, name)` of a job's key (`<environment>/<resource>/<name>`).
fn parts(job: &str) -> Option<(&str, &str, &str)> {
    let (scope, name) = job.rsplit_once('/')?;
    let (environment, resource) = scope.split_once('/')?;
    (!environment.is_empty() && !resource.is_empty() && !name.is_empty()).then_some((
        environment,
        resource,
        name,
    ))
}

impl JobsSink {
    /// The sink over the platform's slots.
    #[must_use]
    pub const fn new(
        directory: TargetDirectory,
        specs: ResourceSpecs,
        reports: JobReports,
    ) -> Self {
        Self {
            directory,
            specs,
            reports,
        }
    }

    /// Hands on one report `server`'s agent sent.
    ///
    /// # Errors
    /// The slots' storage failures; `Ok(Some(skipped))` when nothing was handed on.
    pub async fn report(
        &self,
        server: &str,
        report: &JobReport,
    ) -> Result<Option<Skipped>, OneError> {
        let Some((environment, resource, name)) = parts(&report.job) else {
            return Ok(Some(Skipped::NotReported));
        };
        if resource != report.resource || resource.contains('@') {
            return Ok(Some(Skipped::NotReported));
        }
        let Some(snapshot) =
            crate::status::placed_on(&self.specs, &self.directory, server, resource).await?
        else {
            return Ok(Some(Skipped::NotThisServer));
        };
        if snapshot.environment_id != environment
            || snapshot.workspace.to_string() != report.workspace
        {
            return Ok(Some(Skipped::NotThisServer));
        }
        let Some(placement) = snapshot.placement else {
            return Ok(Some(Skipped::NotThisServer));
        };
        self.reports
            .report(JobRunReport {
                workspace: snapshot.workspace,
                project: snapshot.project_id,
                environment: snapshot.environment_id,
                resource: snapshot.id,
                job: name.to_owned(),
                target: placement.target,
                placement: Some(server.to_owned()),
                run_key: report.run_key.clone(),
                occurrence_ms: report.occurrence_ms,
                attempt: report.attempt,
                release: Some(report.release.clone()).filter(|r| !r.is_empty()),
                state: report.state.clone(),
                exit_code: report.exit_code,
                reason: report.reason.clone(),
                started_at_ms: report.started_at_ms,
                ended_at_ms: report.ended_at_ms,
                tail: report.tail.clone(),
                error: report.error.clone(),
            })
            .await?;
        Ok(None)
    }
}

impl ever_one_node_proto::NodeSink for JobsSink {
    fn event(&self, server: &str, event: &Event) {
        if !is_job_report(&event.kind) {
            return;
        }
        let Ok(report) = serde_json::from_value::<JobReport>(event.data.clone()) else {
            tracing::warn!(%server, kind = %event.kind, "target-node: a job report that does not read");
            return;
        };
        let (sink, server) = (self.clone(), server.to_owned());
        tokio::spawn(async move {
            match sink.report(&server, &report).await {
                Ok(Some(Skipped::NotThisServer)) => {
                    tracing::warn!(%server, job = %report.job, "target-node: a node reported a job of a resource not placed on it");
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(%server, job = %report.job, error = %e, "target-node: a job report could not be kept");
                }
            }
        });
    }
}

/// Adds the sink to the node sinks registry when the slots it needs are there.
pub(crate) fn register(r: &ever_one_plugin_api::Resources, directory: TargetDirectory) {
    if let (Some(sinks), Some(specs), Some(reports)) = (
        r.get::<ever_one_node_proto::NodeSinks>(),
        r.get::<ResourceSpecs>(),
        r.get::<JobReports>(),
    ) {
        sinks.add(Arc::new(JobsSink::new(directory, specs, reports)));
    }
}

#[cfg(test)]
mod tests {
    use super::{is_job_report, parts};

    #[test]
    fn a_jobs_key_reads_as_environment_resource_and_name() {
        assert_eq!(
            parts("env_1/res_1/report"),
            Some(("env_1", "res_1", "report"))
        );
        assert_eq!(
            parts("env_1/res_1@pr:4/report"),
            Some(("env_1", "res_1@pr:4", "report"))
        );
        assert_eq!(parts("env_1/report"), None);
        assert_eq!(parts("env_1//report"), None);
        assert_eq!(parts("env_1/res_1/"), None);
    }

    #[test]
    fn only_the_four_job_kinds_are_reports() {
        assert!(is_job_report("job.run.started"));
        assert!(is_job_report("job.run.missed"));
        assert!(!is_job_report("workloads.observed"));
    }
}
