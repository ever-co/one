//! The [`ProvisionerBackends`] slot: backend plugins register here, the `provisioner` plugin reads.

use std::sync::{Arc, PoisonError, RwLock};

use serde::Serialize;

use crate::{Isolation, ProviderKind, ProvisionError, Provisioner, TargetConfig};

/// The operations of [`Provisioner`], for [`BackendRegistration::implemented`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operation {
    /// `create`.
    Create,
    /// `start`.
    Start,
    /// `stop`.
    Stop,
    /// `snapshot`.
    Snapshot,
    /// `restore`.
    Restore,
    /// `resize`.
    Resize,
    /// `destroy`.
    Destroy,
    /// `status`.
    Status,
    /// `attach_volume`.
    AttachVolume,
    /// `isolate_network`.
    IsolateNetwork,
    /// `deliver_enrollment`.
    DeliverEnrollment,
    /// `wait`.
    Wait,
    /// `resolve_image`.
    ResolveImage,
    /// `find_by_labels`.
    FindByLabels,
    /// `capacity`.
    Capacity,
    /// `verify`.
    Verify,
    /// `price`.
    Price,
}

impl Operation {
    /// The method's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Snapshot => "snapshot",
            Self::Restore => "restore",
            Self::Resize => "resize",
            Self::Destroy => "destroy",
            Self::Status => "status",
            Self::AttachVolume => "attach_volume",
            Self::IsolateNetwork => "isolate_network",
            Self::DeliverEnrollment => "deliver_enrollment",
            Self::Wait => "wait",
            Self::ResolveImage => "resolve_image",
            Self::FindByLabels => "find_by_labels",
            Self::Capacity => "capacity",
            Self::Verify => "verify",
            Self::Price => "price",
        }
    }
}

/// Builds the [`Provisioner`] for one target of a backend.
pub trait BackendFactory: Send + Sync + 'static {
    /// The backend for this target (two Hetzner targets are two instances).
    ///
    /// # Errors
    /// [`ProvisionError::InvalidRequest`] when the target's settings do not fit the backend.
    fn for_target(&self, target: &TargetConfig) -> Result<Arc<dyn Provisioner>, ProvisionError>;
}

/// A backend plugin's entry in the slot.
#[derive(Clone)]
pub struct BackendRegistration {
    /// The backend name targets and policies use (`k8s`, `hetzner`, `proxmox`).
    pub name: String,
    /// Its kind.
    pub kind: ProviderKind,
    /// The plugin that registered it.
    pub plugin: &'static str,
    /// The isolation modes this installation's backend offers by default (a Kubernetes target's
    /// own modes come from its `verify()`).
    pub isolation_modes: Vec<Isolation>,
    /// The operations it implements; the API answers `501 not_implemented` for the rest.
    pub implemented: Vec<Operation>,
    /// Builds a backend per target.
    pub factory: Arc<dyn BackendFactory>,
}

impl std::fmt::Debug for BackendRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendRegistration")
            .field("name", &self.name)
            .field("plugin", &self.plugin)
            .field("isolation_modes", &self.isolation_modes)
            .field("implemented", &self.implemented)
            .finish_non_exhaustive()
    }
}

/// What the slot says about one backend (for listings and the boot log).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BackendInfo {
    /// The backend name.
    pub name: String,
    /// The plugin that registered it.
    pub plugin: &'static str,
    /// The isolation modes it offers.
    pub isolation_modes: Vec<Isolation>,
    /// The operations it implements.
    pub implemented: Vec<&'static str>,
}

/// The backends this installation has, filled by the backend plugins at `init`.
#[derive(Clone, Default)]
pub struct ProvisionerBackends {
    inner: Arc<RwLock<Vec<BackendRegistration>>>,
}

impl std::fmt::Debug for ProvisionerBackends {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvisionerBackends")
            .field("backends", &self.list())
            .finish()
    }
}

impl ProvisionerBackends {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a backend, replacing one with the same name.
    pub fn register(&self, registration: BackendRegistration) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|b| b.name != registration.name);
        list.push(registration);
    }

    /// A backend by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<BackendRegistration> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|b| b.name == name)
            .cloned()
    }

    /// Whether the named backend is registered and implements the operation.
    #[must_use]
    pub fn implements(&self, name: &str, operation: Operation) -> bool {
        self.get(name)
            .is_some_and(|b| b.implemented.contains(&operation))
    }

    /// One line for logs: `hetzner [vm], k8s [sandbox]`, or `none`.
    #[must_use]
    pub fn describe(&self) -> String {
        let list = self.list();
        if list.is_empty() {
            return "none".to_owned();
        }
        list.iter()
            .map(|b| {
                let modes: Vec<&str> = b.isolation_modes.iter().map(|m| m.as_str()).collect();
                format!("{} [{}]", b.name, modes.join(", "))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Every registered backend, by name.
    #[must_use]
    pub fn list(&self) -> Vec<BackendInfo> {
        let mut list: Vec<BackendInfo> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|b| BackendInfo {
                name: b.name.clone(),
                plugin: b.plugin,
                isolation_modes: b.isolation_modes.clone(),
                implemented: b.implemented.iter().map(|o| o.as_str()).collect(),
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }
}
