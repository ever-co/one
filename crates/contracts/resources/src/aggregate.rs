//! A resource's phase from what its target runs (spec 022 / H01 decision 10, spec 026 / H05
//! decision 12a): one function for every target, so a node, a cluster and the fake give the same
//! phase for the same state.
//!
//! - nothing runs: `pending`;
//! - every process has all its ready replicas: `running`;
//! - a process restarts over and over: `degraded`, condition `Ready` false with reason
//!   `CrashLoop`;
//! - every process that is not ready is still starting: `deploying`;
//! - otherwise some process lacks ready replicas: `degraded`, reason `NotReady`.

use ever_one_deploy_api::workload_target::{Observed, ProcessState};

use crate::model::{Condition, Phase};

/// The phase of the resource whose workload is `observed`, and its `Ready` condition.
#[must_use]
pub fn status_of(observed: &Observed) -> (Phase, Condition) {
    let ready = |status: bool, reason: &str, message: String| Condition {
        kind: "Ready".into(),
        status: if status { "true" } else { "false" }.into(),
        reason: Some(reason.into()),
        message: Some(message),
        since: None,
    };
    if observed.processes.is_empty() {
        return (
            Phase::Pending,
            ready(false, "NotRunning", "nothing of the workload runs".into()),
        );
    }
    let names = |pick: &dyn Fn(&&ever_one_deploy_api::workload_target::ProcessObserved) -> bool| {
        observed
            .processes
            .iter()
            .filter(pick)
            .map(|p| format!("`{}`", p.name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if observed
        .processes
        .iter()
        .all(ever_one_deploy_api::workload_target::ProcessObserved::is_ready)
    {
        return (
            Phase::Running,
            ready(
                true,
                "AllReady",
                "every process has its ready replicas".into(),
            ),
        );
    }
    if !observed.degraded().is_empty() {
        return (
            Phase::Degraded,
            ready(
                false,
                "CrashLoop",
                format!(
                    "{} restarts over and over",
                    names(&|p| p.state == ProcessState::Degraded)
                ),
            ),
        );
    }
    let starting = observed
        .processes
        .iter()
        .filter(|p| !p.is_ready())
        .all(|p| matches!(p.state, ProcessState::Starting | ProcessState::Pending));
    if starting {
        return (
            Phase::Deploying,
            ready(
                false,
                "Starting",
                format!("{} still starting", names(&|p| !p.is_ready())),
            ),
        );
    }
    (
        Phase::Degraded,
        ready(
            false,
            "NotReady",
            format!("{} lacks ready replicas", names(&|p| !p.is_ready())),
        ),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "assertions in tests are the point")]

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload_target::{Observed, ProcessObserved, ProcessState, Subject};

    use super::status_of;
    use crate::model::Phase;

    fn process(name: &str, state: ProcessState, ready: u32, desired: u32) -> ProcessObserved {
        ProcessObserved {
            name: name.into(),
            spec_hash: None,
            template_hash: None,
            desired_replicas: desired,
            ready_replicas: ready,
            previous: None,
            image_digest: None,
            restarts: 0,
            last_exit: None,
            state,
            conditions: Vec::new(),
        }
    }

    fn observed(processes: Vec<ProcessObserved>) -> Observed {
        let mut o = Observed::absent(Subject::new(WorkspaceId::new(), "p", "e", "r"));
        o.processes = processes;
        o
    }

    #[test]
    fn the_phase_follows_the_processes() {
        let (phase, ready) = status_of(&observed(vec![]));
        assert_eq!((phase, ready.status.as_str()), (Phase::Pending, "false"));
        let (phase, ready) = status_of(&observed(vec![
            process("web", ProcessState::Running, 2, 2),
            process("worker", ProcessState::Running, 1, 1),
        ]));
        assert_eq!((phase, ready.status.as_str()), (Phase::Running, "true"));
        let (phase, ready) = status_of(&observed(vec![
            process("web", ProcessState::Running, 2, 2),
            process("worker", ProcessState::Degraded, 0, 1),
        ]));
        assert_eq!(
            (phase, ready.reason.as_deref()),
            (Phase::Degraded, Some("CrashLoop"))
        );
        assert!(ready.message.unwrap().contains("`worker`"));
        let (phase, _) = status_of(&observed(vec![process(
            "web",
            ProcessState::Starting,
            0,
            1,
        )]));
        assert_eq!(phase, Phase::Deploying);
        let (phase, ready) = status_of(&observed(vec![process(
            "web",
            ProcessState::NotReady,
            1,
            2,
        )]));
        assert_eq!(
            (phase, ready.reason.as_deref()),
            (Phase::Degraded, Some("NotReady"))
        );
    }
}
