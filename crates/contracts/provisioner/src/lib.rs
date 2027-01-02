//! `ever-one-provisioner-api` — the provisioner's backend seam (spec 014; provisioning spec §3.1).
//!
//! Every place a machine can run is a *target* of a *backend* (Kubernetes, Hetzner, Proxmox, later
//! other clouds and Ever Nodes). Each backend is a plugin (`provisioner-k8s`,
//! `provisioner-hetzner`, `provisioner-proxmox`, …) that implements [`Provisioner`] and registers a
//! [`BackendRegistration`] into the [`ProvisionerBackends`] slot. The `provisioner` plugin chooses
//! a target by the tenant's target policy and asks that target's backend for a [`Provisioner`]
//! through the registration's [`BackendFactory`]. Plugins never depend on each other: they meet
//! here.
//!
//! This crate is internal to Ever One. Callers (Ever Ops first) never link it; they speak the
//! Provisioner API (`ever-one-platform-api`).
//!
//! Every method of [`Provisioner`] has a default that answers [`ProvisionError::NotImplemented`],
//! so a backend lists what it really implements in [`BackendRegistration::implemented`] and the API
//! answers `501 not_implemented` for the rest (spec 014 decision 9). Spec 015 implements the
//! Hetzner and Proxmox backends.
//!
//! Shared by every backend so they cannot drift: [`labels`] (PS §1 names, labels, Proxmox tags, the
//! idempotency label of PS §3.3), [`cloudinit`] (the one document a machine is given, PS §5.1) and
//! [`rules`] (the `destroy` preconditions of PS §3.2).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod cloudinit;
mod error;
pub mod export;
mod inference_costs;
pub mod labels;
mod registry;
pub mod rules;
mod types;

use std::time::Duration;

use async_trait::async_trait;

pub use error::{HttpRow, PROTECTED_REASONS, ProvisionError};
pub use export::{
    ExportGate, ExportGates, ExportQuery, ExportVerdict, RefuseUnverified, VerifiedExport,
};
pub use inference_costs::{InferenceCostSources, InferenceCosts, InferenceHour};
pub use registry::{
    BackendFactory, BackendInfo, BackendRegistration, Operation, ProvisionerBackends,
};
pub use types::{
    CapacityReport, CostBasis, CreateMachine, DataVolume, DestroyReason, DestroyReceipt,
    DestroyRequest, DestroyTarget, EgressAllowlist, EnrollmentDelivery, IdempotencyKey,
    ImageFormat, ImageRef, ImageSelector, Isolation, LabelSelector, Labels, Machine, MachineRef,
    MachineSize, MachineState, MachineStatus, NetworkMode, OpHandle, OpOutcome, Placement,
    PriceQuote, ProviderKind, ProviderResource, ResizeTarget, RestoreRequest, SecretString,
    SizeClass, Snapshot, SnapshotKind, SnapshotRef, SnapshotRequest, StopMode, TargetConfig,
    UserData, VerifyCheck, VerifyReport, VolumeAttach, VolumeAttachment, VolumeRef,
    valid_backend_name,
};

/// Shorthand for a backend result.
pub type ProvisionResult<T> = Result<T, ProvisionError>;

fn not_implemented<T>(kind: &ProviderKind, operation: Operation) -> ProvisionResult<T> {
    Err(ProvisionError::NotImplemented(format!(
        "{} on the {} backend",
        operation.as_str(),
        kind.backend()
    )))
}

/// One target's backend (PS §3.1): an instance per target, built by the backend's
/// [`BackendFactory`] from the target's settings and credentials. The semantics of each method
/// (preconditions, idempotency, timeouts) are PS §3.2; the error mapping PS §3.4.
#[async_trait]
pub trait Provisioner: Send + Sync + 'static {
    /// Which backend this is.
    fn kind(&self) -> ProviderKind;

    /// Creates (and by default starts) a machine.
    async fn create(&self, req: CreateMachine, idem: IdempotencyKey) -> ProvisionResult<Machine> {
        let _ = (req, idem);
        not_implemented(&self.kind(), Operation::Create)
    }

    /// Powers a machine on.
    async fn start(&self, m: &MachineRef, idem: IdempotencyKey) -> ProvisionResult<OpHandle> {
        let _ = (m, idem);
        not_implemented(&self.kind(), Operation::Start)
    }

    /// Powers a machine off (Kubernetes: replicas 0 / `runStrategy: Halted`).
    async fn stop(
        &self,
        m: &MachineRef,
        mode: StopMode,
        idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        let _ = (m, mode, idem);
        not_implemented(&self.kind(), Operation::Stop)
    }

    /// Takes a provider snapshot (root or forensic; never client data).
    async fn snapshot(
        &self,
        m: &MachineRef,
        req: SnapshotRequest,
        idem: IdempotencyKey,
    ) -> ProvisionResult<Snapshot> {
        let _ = (m, req, idem);
        not_implemented(&self.kind(), Operation::Snapshot)
    }

    /// Restores from a snapshot.
    async fn restore(&self, req: RestoreRequest, idem: IdempotencyKey) -> ProvisionResult<Machine> {
        let _ = (req, idem);
        not_implemented(&self.kind(), Operation::Restore)
    }

    /// Resizes a machine or grows a volume.
    async fn resize(
        &self,
        target: ResizeTarget,
        idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        let _ = (target, idem);
        not_implemented(&self.kind(), Operation::Resize)
    }

    /// Destroys a machine, volume or snapshot (export-before-destroy is checked by the caller of
    /// this method and again by the backend, PS §3.2).
    async fn destroy(
        &self,
        req: DestroyRequest,
        idem: IdempotencyKey,
    ) -> ProvisionResult<DestroyReceipt> {
        let _ = (req, idem);
        not_implemented(&self.kind(), Operation::Destroy)
    }

    /// Reads a machine's status (`Missing` on 404).
    async fn status(&self, m: &MachineRef) -> ProvisionResult<MachineStatus> {
        let _ = m;
        not_implemented(&self.kind(), Operation::Status)
    }

    /// Creates, attaches, detaches or moves a volume; never formats it.
    async fn attach_volume(
        &self,
        m: Option<&MachineRef>,
        op: VolumeAttach,
        idem: IdempotencyKey,
    ) -> ProvisionResult<VolumeAttachment> {
        let _ = (m, op, idem);
        not_implemented(&self.kind(), Operation::AttachVolume)
    }

    /// Sets the provider-edge network state: allowlist, quarantine or deny-all.
    async fn isolate_network(
        &self,
        m: &MachineRef,
        mode: NetworkMode,
        idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        let _ = (m, mode, idem);
        not_implemented(&self.kind(), Operation::IsolateNetwork)
    }

    /// Puts a fresh enrollment token where the machine's enroll step finds it (`:rejoin`).
    async fn deliver_enrollment(
        &self,
        m: &MachineRef,
        e: EnrollmentDelivery,
        idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        let _ = (m, e, idem);
        not_implemented(&self.kind(), Operation::DeliverEnrollment)
    }

    /// Waits for an operation.
    async fn wait(&self, op: &OpHandle, timeout: Duration) -> ProvisionResult<OpOutcome> {
        let _ = (op, timeout);
        not_implemented(&self.kind(), Operation::Wait)
    }

    /// Resolves an image for this backend's format.
    async fn resolve_image(&self, sel: &ImageSelector) -> ProvisionResult<ImageRef> {
        let _ = sel;
        not_implemented(&self.kind(), Operation::ResolveImage)
    }

    /// Lists resources carrying the labels (reconciliation).
    async fn find_by_labels(
        &self,
        selector: &LabelSelector,
    ) -> ProvisionResult<Vec<ProviderResource>> {
        let _ = selector;
        not_implemented(&self.kind(), Operation::FindByLabels)
    }

    /// Whether the target can take a machine of the size.
    async fn capacity(
        &self,
        placement: &Placement,
        size: &MachineSize,
    ) -> ProvisionResult<CapacityReport> {
        let _ = (placement, size);
        not_implemented(&self.kind(), Operation::Capacity)
    }

    /// Connectivity, permission and isolation probes (PS §2C); writes nothing outside its probes.
    async fn verify(&self, target: &TargetConfig) -> ProvisionResult<VerifyReport> {
        let _ = target;
        not_implemented(&self.kind(), Operation::Verify)
    }

    /// The target's price for one size (PS §2C `cost_model`).
    async fn price(
        &self,
        size: &MachineSize,
        placement: &Placement,
        isolation: Isolation,
    ) -> ProvisionResult<PriceQuote> {
        let _ = (size, placement, isolation);
        not_implemented(&self.kind(), Operation::Price)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        BackendFactory, BackendRegistration, Isolation, Operation, ProviderKind, ProvisionError,
        Provisioner, ProvisionerBackends, TargetConfig,
    };

    struct Scaffold;

    impl Provisioner for Scaffold {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Hetzner
        }
    }

    struct Factory;

    impl BackendFactory for Factory {
        fn for_target(
            &self,
            _target: &TargetConfig,
        ) -> Result<Arc<dyn Provisioner>, ProvisionError> {
            Ok(Arc::new(Scaffold))
        }
    }

    /// A scaffold backend answers `not_implemented` for every method, naming the operation.
    #[tokio::test]
    async fn a_scaffold_backend_answers_not_implemented() {
        let backend: Arc<dyn Provisioner> = Arc::new(Scaffold);
        let target = TargetConfig {
            target_id: "hetzner-eu".into(),
            config: serde_json::json!({}),
            credentials: None,
        };
        let error = backend.verify(&target).await.expect_err("not implemented");
        assert_eq!(
            error,
            ProvisionError::NotImplemented("verify on the hetzner backend".into())
        );
        assert_eq!(error.http().status, 501);
        assert!(!error.retryable());
    }

    #[test]
    fn backend_names_round_trip_and_refuse_auto() {
        for kind in [
            ProviderKind::Kubernetes,
            ProviderKind::Hetzner,
            ProviderKind::Proxmox,
            ProviderKind::Nodes,
            ProviderKind::Cloud("digitalocean".into()),
        ] {
            assert_eq!(ProviderKind::from_backend(kind.backend()), Some(kind));
        }
        assert_eq!(ProviderKind::from_backend("auto"), None);
        assert_eq!(ProviderKind::from_backend("Hetzner"), None);
        assert_eq!(ProviderKind::from_backend(""), None);
        assert!(ProviderKind::Hetzner.always_vm());
        assert!(!ProviderKind::Kubernetes.always_vm());
        assert_eq!(
            Isolation::default(),
            Isolation::Sandbox,
            "sandbox by default"
        );
    }

    #[test]
    fn the_registry_registers_replaces_and_lists_by_name() {
        let backends = ProvisionerBackends::new();
        assert_eq!(backends.list(), [] as [crate::registry::BackendInfo; 0]);
        backends.register(BackendRegistration {
            name: "hetzner".into(),
            kind: ProviderKind::Hetzner,
            plugin: "provisioner-hetzner",
            isolation_modes: vec![Isolation::Vm],
            implemented: Vec::new(),
            factory: Arc::new(Factory),
        });
        backends.register(BackendRegistration {
            name: "hetzner".into(),
            kind: ProviderKind::Hetzner,
            plugin: "provisioner-hetzner",
            isolation_modes: vec![Isolation::Vm],
            implemented: vec![Operation::Status],
            factory: Arc::new(Factory),
        });
        let list = backends.list();
        assert_eq!(list.len(), 1, "the same name replaces");
        assert_eq!(list[0].implemented, vec!["status"]);
        assert!(backends.get("hetzner").is_some());
        assert!(backends.get("k8s").is_none());
        assert!(!backends.implements("hetzner", Operation::Create));
        assert!(backends.implements("hetzner", Operation::Status));
    }
}
