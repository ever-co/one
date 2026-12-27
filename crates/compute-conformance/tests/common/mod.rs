//! The fake's harness, shared by the suite's run on the fake and by the controls.

#![allow(dead_code, reason = "each test file uses its own part of the harness")]

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_compute_conformance::{Harness, Images};
use ever_one_deploy_api::volume_target::VolumeTarget;
use ever_one_deploy_api::workload_target::{Subject, TargetKind, TargetRow, WorkloadTarget};
use ever_one_plugin_deploy_fake::workload::{Profile, WorkloadFake};
use serde_json::{Value, json};

/// The in-memory target under one fault profile.
pub(crate) struct FakeHarness {
    pub(crate) fake: WorkloadFake,
    profile: Profile,
    capabilities: Option<Value>,
    skips: Vec<&'static str>,
}

impl FakeHarness {
    /// The fake with everything it can do, under `profile`.
    pub(crate) fn with(profile: Profile) -> Self {
        Self {
            fake: WorkloadFake::new(),
            profile,
            capabilities: None,
            skips: Vec::new(),
        }
    }

    /// A fake target that claims neither `logs`, `exec`, `metrics` nor volumes, with those
    /// scenarios named as skips.
    pub(crate) fn without_optional_verbs() -> Self {
        Self {
            capabilities: Some(json!({
                "arch": ["x86_64"],
                "protocols": { "tcp": true, "http": true },
                "max_replicas": 1,
            })),
            skips: vec![
                "logs_stream_is_bounded_and_resumes",
                "exec_round_trip",
                "metrics_are_present",
                "named_volumes_outlive_their_consumers",
                "one_off_runs_end_with_their_exit_code",
                "runs_inside_a_ready_replica",
                "host_tasks_run_on_the_server",
            ],
            ..Self::with(Profile::Normal)
        }
    }

    /// The same target with another skip list.
    pub(crate) fn skipping(mut self, skips: Vec<&'static str>) -> Self {
        self.skips = skips;
        self
    }
}

#[async_trait]
impl Harness for FakeHarness {
    fn adapter(&self) -> Arc<dyn WorkloadTarget> {
        Arc::new(self.fake.clone())
    }

    async fn target(&self, scenario: &str) -> Result<TargetRow, String> {
        let mut target = TargetRow::new(
            format!("tgt_{}", ulid::Ulid::new().to_string().to_lowercase()),
            TargetKind::Fake,
            scenario,
        );
        // The same scenario draws the same failures every run: a red run repeats.
        let seed = scenario.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        target.config = json!({ "seed": seed });
        if let Some(capabilities) = &self.capabilities {
            target.config["capabilities"] = capabilities.clone();
        }
        self.fake.set_profile(&target.id, self.profile);
        Ok(target)
    }

    fn images(&self) -> Images {
        Images::placeholders()
    }

    async fn set_reachable(&self, target: &TargetRow, reachable: bool) -> Result<(), String> {
        self.fake.set_reachable(&target.id, reachable);
        Ok(())
    }

    fn skips(&self) -> Vec<&'static str> {
        self.skips.clone()
    }

    async fn writes(&self, target: &TargetRow) -> Option<u64> {
        Some(self.fake.effects(&target.id).writes())
    }

    fn volumes(&self) -> Option<Arc<dyn VolumeTarget>> {
        Some(Arc::new(self.fake.clone()))
    }

    async fn write_file(
        &self,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        path: &str,
        content: &[u8],
    ) -> Result<(), String> {
        self.fake
            .write_file(&target.id, subject, process, path, content)
    }

    async fn read_file(
        &self,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        self.fake.read_file(&target.id, subject, process, path)
    }
}
