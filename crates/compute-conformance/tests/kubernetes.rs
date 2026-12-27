//! The Kubernetes target adapter (spec 028 / H07) through the compute conformance suite, on a
//! real cluster: the kube-sandbox (`tools/kube-sandbox/up.sh`, its `sandbox.env` named by
//! `KUBE_SANDBOX_ENV`). Built only with the feature `kube-sandbox`:
//!
//! ```text
//! KUBE_SANDBOX_ENV=tools/kube-sandbox/.state/<name>/sandbox.env \
//!   cargo test -p ever-one-compute-conformance --features kube-sandbox --test kubernetes
//! ```

#![cfg(feature = "kube-sandbox")]
#![allow(
    clippy::expect_used,
    reason = "a harness without its sandbox cannot run"
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_compute_conformance::{Harness, Images, Patience};
use ever_one_deploy_api::workload_target::{TargetRow, WorkloadTarget};
use ever_one_plugin_kubernetes::adapter::KubernetesTarget;
use ever_one_plugin_kubernetes::testing::Sandbox;
use tokio::sync::OnceCell;

static SANDBOX: OnceCell<Sandbox> = OnceCell::const_new();

struct Kube;

async fn sandbox() -> &'static Sandbox {
    SANDBOX
        .get_or_init(|| async {
            Sandbox::from_env()
                .await
                .expect("KUBE_SANDBOX_ENV names a running kube-sandbox")
        })
        .await
}

#[async_trait]
impl Harness for Kube {
    fn adapter(&self) -> Arc<dyn WorkloadTarget> {
        let sandbox = SANDBOX
            .get()
            .expect("the sandbox is set up by `target`")
            .clone();
        Arc::new(KubernetesTarget::new(Arc::new(sandbox)))
    }

    async fn target(&self, scenario: &str) -> Result<TargetRow, String> {
        Ok(sandbox().await.target(&format!("tgt_sandbox_{scenario}")))
    }

    fn images(&self) -> Images {
        let (v1, v2) = SANDBOX.get().expect("the sandbox").images();
        Images { v1, v2 }
    }

    async fn set_reachable(&self, target: &TargetRow, reachable: bool) -> Result<(), String> {
        sandbox().await.set_reachable(&target.id, reachable);
        Ok(())
    }

    fn skips(&self) -> Vec<&'static str> {
        // Volumes on clusters (claims, snapshots) and one-off runs on clusters (spec 040, with
        // H07's renderer) are not run here.
        vec![
            "named_volumes_outlive_their_consumers",
            "one_off_runs_end_with_their_exit_code",
            "runs_inside_a_ready_replica",
            "host_tasks_run_on_the_server",
        ]
    }

    fn patience(&self) -> Patience {
        // Pods start in seconds; the metrics API reports a new pod within a minute or two.
        Patience {
            attempts: 300,
            pause: Duration::from_secs(1),
        }
    }
}

ever_one_compute_conformance::compute_conformance!(Kube);
