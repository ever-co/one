//! The `node` adapter (spec 026 / H05) through the compute conformance suite, on in-process nodes:
//! the agent's own reconcile on its fake engine, behind a link with the agent's task journal
//! (`ever_one_plugin_target_node::testing`).
//!
//! It runs a container, supervises it (a failing health check, a crash loop) and rolls it back (a
//! health-gated replace), among the scenarios below. The three optional verbs are named skips, and
//! each checks that its verb answers `unsupported`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_compute_conformance::{Harness, Images, Patience, assert_scenario, assert_skips};
use ever_one_deploy_api::volume_target::VolumeTarget;
use ever_one_deploy_api::workload_target::{Subject, TargetKind, TargetRow, WorkloadTarget};
use ever_one_plugin_target_node::NodeTarget;
use ever_one_plugin_target_node::testing::Nodes;

struct NodeHarness {
    nodes: Arc<Nodes>,
}

impl NodeHarness {
    fn new() -> Self {
        Self {
            nodes: Nodes::new(),
        }
    }
}

#[async_trait]
impl Harness for NodeHarness {
    fn adapter(&self) -> Arc<dyn WorkloadTarget> {
        Arc::new(
            NodeTarget::new(self.nodes.directory())
                .with_wait(Duration::from_secs(2), Duration::from_millis(2)),
        )
    }

    async fn target(&self, scenario: &str) -> Result<TargetRow, String> {
        let id = format!("tgt_{}", ulid::Ulid::new().to_string().to_lowercase());
        self.nodes.add(&id);
        let mut row = TargetRow::new(id, TargetKind::Node, scenario);
        // The in-process node's agent runs commands inside a replica (`extra.jobs.exec` in its
        // facts, which the compute plugin reads into the row, spec 040 decision 16).
        row.capabilities.jobs_exec_mode = true;
        // And host tasks (`extra.jobs.host`): through the agent's helper, which the fake engine
        // plays (decision 27).
        row.capabilities.jobs_host_tasks = true;
        Ok(row)
    }

    fn images(&self) -> Images {
        Images::placeholders()
    }

    async fn set_reachable(&self, target: &TargetRow, reachable: bool) -> Result<(), String> {
        self.nodes
            .get(&target.id)
            .ok_or_else(|| format!("no node for {}", target.id))?
            .set_connected(reachable);
        Ok(())
    }

    fn patience(&self) -> Patience {
        Patience {
            attempts: 400,
            pause: Duration::from_millis(5),
        }
    }

    fn skips(&self) -> Vec<&'static str> {
        vec!["exec_round_trip", "metrics_are_present"]
    }

    /// The node's volume verbs (spec 034 / H13), over the same links.
    fn volumes(&self) -> Option<Arc<dyn VolumeTarget>> {
        Some(Arc::new(NodeTarget::new(self.nodes.directory())))
    }

    async fn write_file(
        &self,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        path: &str,
        content: &[u8],
    ) -> Result<(), String> {
        let node = self.nodes.get(&target.id).ok_or("no node")?;
        let container = node
            .engine()
            .running(&subject.key(), process)
            .ok_or_else(|| format!("no running replica of `{process}`"))?;
        node.engine().write_in(&container, path, content)
    }

    async fn read_file(
        &self,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        let node = self.nodes.get(&target.id).ok_or("no node")?;
        let container = node
            .engine()
            .running(&subject.key(), process)
            .ok_or_else(|| format!("no running replica of `{process}`"))?;
        node.engine().read_in(&container, path)
    }

    async fn writes(&self, target: &TargetRow) -> Option<u64> {
        self.nodes
            .get(&target.id)
            .map(|node| u64::from(node.applies()))
    }
}

macro_rules! scenarios {
    ($($name:ident),* $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                assert_scenario(&NodeHarness::new(), stringify!($name)).await;
            }
        )*
    };
}

scenarios!(
    deploy_one_process,
    deploy_a_whole_workload,
    update_the_image,
    update_configuration_only,
    scale_up_and_down,
    failing_health_check_is_not_ready,
    crash_loop_is_degraded,
    rollback_to_the_previous_release,
    destroy_leaves_nothing,
    apply_is_idempotent_by_key,
    unreachable_is_paused_not_failed,
    runs_need_the_jobs_capability,
    one_off_runs_end_with_their_exit_code,
    runs_inside_a_ready_replica,
    host_tasks_run_on_the_server,
    logs_stream_is_bounded_and_resumes,
    exec_round_trip,
    metrics_are_present,
    named_volumes_outlive_their_consumers,
);

#[tokio::test]
async fn named_skips_match_the_capabilities() {
    assert_skips(&NodeHarness::new()).await;
}
