//! What a workload needs of a target, and which of it a target's capabilities do not cover (spec
//! 024 decision 9): the check a placement is validated with before anything is applied.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::Capabilities;
use crate::workload::{Exposure, Protocol, Workload};

/// What a workload needs of the place it runs, read off the workload itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent yes-or-no needs, one per capability key"
)]
pub struct Requirements {
    /// A process has a TCP port other processes or the edge reach.
    pub tcp: bool,
    /// A process has a UDP port other processes or the edge reach.
    pub udp: bool,
    /// The workload has a route.
    pub http: bool,
    /// Something is reached from outside the environment: a route, or a public port.
    pub public_ingress: bool,
    /// A process mounts a volume, or the workload names one.
    pub volumes: bool,
    /// The most replicas any process asks for (an autoscale policy's `max` counts).
    pub replicas: u32,
    /// A process scales by load (spec 028 / H07 decision 18).
    #[serde(default)]
    pub autoscaling: bool,
    /// A process asks for GPUs (spec 026 / H05 decision 10a).
    #[serde(default)]
    pub gpu: bool,
    /// A process needs privilege: a privileged container, host devices, or a capability outside
    /// the allow-list (spec 026 / H05 decisions 11, 11a).
    #[serde(default)]
    pub privileged: bool,
    /// The workload carries objects an operator runs (spec 035 / H14): on a target that applies
    /// them, the operator claims its storage from the cluster's storage classes.
    #[serde(default)]
    pub operator: bool,
}

impl Requirements {
    /// The requirements of `workload`.
    #[must_use]
    pub fn of(workload: &Workload) -> Self {
        let mut needs = Self {
            http: !workload.routes.is_empty(),
            public_ingress: !workload.routes.is_empty(),
            volumes: !workload.volumes.is_empty(),
            operator: !workload.cluster_objects.is_empty(),
            ..Self::default()
        };
        for process in &workload.processes {
            needs.replicas = needs.replicas.max(process.replicas);
            if let Some(policy) = &process.autoscale {
                needs.autoscaling = true;
                needs.replicas = needs.replicas.max(policy.max);
            }
            needs.volumes |= !process.mounts.is_empty();
            needs.gpu |= process.resources.gpu.is_some();
            needs.privileged |= process
                .runtime
                .as_ref()
                .is_some_and(crate::runtime_options::RuntimeOptions::needs_privilege);
            for port in &process.ports {
                if port.expose == Exposure::None {
                    continue;
                }
                match port.protocol {
                    Protocol::Tcp => needs.tcp = true,
                    Protocol::Udp => needs.udp = true,
                }
                needs.public_ingress |= port.expose == Exposure::Public;
            }
        }
        needs
    }
}

/// One thing a workload needs that a target cannot do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Unmet {
    /// The capability key (`protocols.udp`, `volumes`, `max_replicas`).
    pub capability: String,
    /// Why it matters, for a person.
    pub message: String,
}

impl Capabilities {
    /// What `needs` asks for that these capabilities do not cover; empty when the target can run
    /// the workload. Each entry names the capability key.
    #[must_use]
    pub fn unmet(&self, needs: &Requirements) -> Vec<Unmet> {
        let mut out = Vec::new();
        let mut miss = |capability: &str, message: String| {
            out.push(Unmet {
                capability: capability.to_owned(),
                message,
            });
        };
        if needs.tcp && !self.protocols.tcp {
            miss(
                "protocols.tcp",
                "the workload has a TCP port and the target carries no TCP".to_owned(),
            );
        }
        if needs.udp && !self.protocols.udp {
            miss(
                "protocols.udp",
                "the workload has a UDP port and the target carries no UDP".to_owned(),
            );
        }
        if needs.http && !self.protocols.http {
            miss(
                "protocols.http",
                "the workload has a route and the target carries no HTTP".to_owned(),
            );
        }
        if needs.public_ingress && !self.public_ingress {
            miss(
                "public_ingress",
                "the workload is reached from outside and the target has no public ingress"
                    .to_owned(),
            );
        }
        if needs.gpu && !self.gpu {
            miss(
                "gpu",
                "the workload asks for GPUs and the target has none".to_owned(),
            );
        }
        if needs.privileged && !self.privileged_allowed {
            miss(
                "privileged_allowed",
                "the workload needs privilege (a privileged container, host devices or a capability outside the allow-list) and the target does not allow it".to_owned(),
            );
        }
        // Spec 035 / H14: an operator's workload on a cluster stores through its storage classes
        // (the operator makes the claims), so a cluster with one serves it.
        let operator_storage = needs.operator && !self.storage_classes.is_empty();
        if needs.volumes && !self.volumes.any() && !operator_storage {
            miss(
                "volumes",
                "the workload mounts a volume and the target has no persistent storage".to_owned(),
            );
        }
        if needs.autoscaling && !self.autoscaling {
            miss(
                "autoscaling",
                "a process scales by load and the target cannot scale replicas by load".to_owned(),
            );
        }
        if let Some(max) = self.max_replicas
            && needs.replicas > max
        {
            miss(
                "max_replicas",
                format!(
                    "a process asks for {} replicas and the target runs at most {max}",
                    needs.replicas
                ),
            );
        }
        out
    }
}
