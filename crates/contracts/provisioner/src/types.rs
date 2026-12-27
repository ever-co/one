//! The types of the backend trait (provisioning spec §3.1). Provider-neutral: a backend plugin
//! translates them into its own API's calls.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

pub use ever_one_platform_api::provisioner::{
    CapacityReport, Isolation, VerifyCheck, VerifyReport,
};

/// Which kind of backend a target runs on (PS §3.1). In this contract "provider" means the machine
/// backend, never an Ever Ops provider (that is a tenant).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProviderKind {
    /// Kubernetes (PS §3.8): a `gVisor` pod per instance by default, `KubeVirt` VMs on request.
    Kubernetes,
    /// Hetzner Cloud (PS §3.5).
    Hetzner,
    /// Proxmox VE (PS §3.6).
    Proxmox,
    /// Ever Nodes (PS §3.7); not built at launch.
    Nodes,
    /// Another cloud (PS §3.9), by its plugin's name (`digitalocean`, `aws`, `gcp`).
    Cloud(String),
}

impl ProviderKind {
    /// The backend's name on the wire and in target policies (`k8s`, `hetzner`, `proxmox`,
    /// `nodes`, or the cloud's name).
    #[must_use]
    pub fn backend(&self) -> &str {
        match self {
            Self::Kubernetes => "k8s",
            Self::Hetzner => "hetzner",
            Self::Proxmox => "proxmox",
            Self::Nodes => "nodes",
            Self::Cloud(name) => name,
        }
    }

    /// The kind a backend name stands for; `None` for an invalid name.
    #[must_use]
    pub fn from_backend(name: &str) -> Option<Self> {
        Some(match name {
            "k8s" => Self::Kubernetes,
            "hetzner" => Self::Hetzner,
            "proxmox" => Self::Proxmox,
            "nodes" => Self::Nodes,
            "auto" => return None,
            other if valid_backend_name(other) => Self::Cloud(other.to_owned()),
            _ => return None,
        })
    }

    /// Whether every machine of this kind is a VM guest (everything but Kubernetes' `sandbox`).
    #[must_use]
    pub const fn always_vm(&self) -> bool {
        !matches!(self, Self::Kubernetes)
    }
}

/// `[a-z][a-z0-9-]{0,31}`: the shape of a backend name.
#[must_use]
pub fn valid_backend_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// `<job_id>.<step>`: an opaque key of 1–64 printable ASCII characters. Same key + same request =
/// same result (PS §3.3).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    /// A key, if it is 1–64 printable ASCII characters.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let ok =
            !key.is_empty() && key.len() <= 64 && key.bytes().all(|b| (0x21..=0x7e).contains(&b));
        ok.then(|| Self(key.to_owned()))
    }

    /// The key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `key` when it is a valid key, else the hex SHA-256 of it (64 printable characters, always valid).
    #[must_use]
    pub fn or_digest(key: &str) -> Self {
        Self::new(key).unwrap_or_else(|| {
            use sha2::Digest as _;
            let digest = sha2::Sha256::digest(key.as_bytes());
            Self(digest.iter().fold(String::with_capacity(64), |mut s, b| {
                s.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
                s.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
                s
            }))
        })
    }
}

/// A value that is written once and never logged, returned or stored (the enrollment token).
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// Wraps a secret.
    #[must_use]
    pub const fn new(secret: String) -> Self {
        Self(secret)
    }

    /// The secret, for the one place that renders it (user-data, a Kubernetes Secret).
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

/// Labels on every backend resource (PS §1), already in the backend-neutral key form.
pub type Labels = BTreeMap<String, String>;

/// A machine on its backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineRef {
    /// The backend.
    pub provider: ProviderKind,
    /// The backend's id: a server id, a VMID or a Kubernetes object UID.
    pub provider_id: String,
    /// Ever One's id (`mch_…`).
    pub machine_id: String,
}

/// A provider-neutral size (PS §9.1), resolved by the plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineSize {
    /// The class.
    pub class: SizeClass,
    /// Virtual CPUs.
    pub vcpu: u16,
    /// Memory in GB.
    pub ram_gb: u16,
    /// Dedicated (not shared) CPUs.
    pub dedicated_cpu: bool,
    /// Root disk in GB.
    pub root_disk_gb: u32,
}

/// The size classes of PS §9.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SizeClass {
    /// 2 vCPU / 4 GB.
    Small,
    /// 4 vCPU / 8 GB (the default for Engineer and Senior tiers).
    Standard,
    /// 4 dedicated vCPU / 16 GB (Lead tier).
    Heavy,
    /// 8 dedicated vCPU / 32 GB (on request).
    XHeavy,
}

impl SizeClass {
    /// The PS §9.1 default for the class.
    #[must_use]
    pub const fn default_size(self) -> MachineSize {
        let (vcpu, ram_gb, dedicated_cpu, root_disk_gb) = match self {
            Self::Small => (2, 4, false, 40),
            Self::Standard => (4, 8, false, 160),
            Self::Heavy => (4, 16, true, 160),
            Self::XHeavy => (8, 32, true, 240),
        };
        MachineSize {
            class: self,
            vcpu,
            ram_gb,
            dedicated_cpu,
            root_disk_gb,
        }
    }
}

/// Where a machine may go: the chosen target and the residency's locations, in fallback order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    /// The target (`tgt_…` or a platform slug).
    pub target: String,
    /// The region (PS §8.6 location group).
    pub region: String,
    /// The allowed locations, in order.
    pub locations: Vec<String>,
    /// A spread group (Hetzner placement group), if any.
    pub spread_group: Option<String>,
}

/// The provider-edge egress allowlist (PS §6.3): exact names, no wildcards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressAllowlist {
    /// Monotonic version; an older one is refused.
    pub version: u64,
    /// Exact host names.
    pub hosts: Vec<String>,
    /// Ports (443, 80).
    pub ports: Vec<u16>,
    /// The caller's Ed25519 signature over the caller sets.
    pub signature: Vec<u8>,
}

/// The provider-edge network state of one machine (PS §3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetworkMode {
    /// Normal operation.
    Allowlisted(EgressAllowlist),
    /// `:quarantine`: tailnet to the recorder and log shipping only.
    Quarantine,
    /// `:revoke`: nothing in or out at the provider edge.
    DenyAll,
}

/// A pinned image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    /// `ever-agent-base-YYYY.MM[.N]` (PS §1).
    pub version: String,
    /// The backend's image id (snapshot id, template VMID, OCI digest).
    pub provider_image: String,
}

/// How an image is chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageSelector {
    /// The image family.
    pub family: String,
    /// A pinned version, or the channel's current one.
    pub version: Option<String>,
    /// `stable` or `canary`.
    pub channel: String,
    /// The image format the backend needs.
    pub format: ImageFormat,
}

/// Image formats per backend (PS §4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    /// A Hetzner snapshot.
    HetznerSnapshot,
    /// A Proxmox template.
    ProxmoxTemplate,
    /// A qcow2 disk.
    Qcow2,
    /// A `KubeVirt` containerDisk (`vm` mode).
    ContainerDisk,
    /// An OCI image (`sandbox` pods).
    Oci,
}

/// The cloud-init document (PS §5.1), validated and at most 4 KiB. It carries the enrollment token,
/// so `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct UserData(pub String);

impl std::fmt::Debug for UserData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UserData(<{} bytes, redacted>)", self.0.len())
    }
}

/// The data volume a backend creates with the machine (`agv-<short10>`, PS §8.1): Hetzner creates the
/// volume and attaches it at server creation, Proxmox adds the disk after the clone (PS §3.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataVolume {
    /// `agv-<short10>`.
    pub name: String,
    /// Size in GB.
    pub size_gb: u32,
    /// PS §1 labels with `one.ever.co/role=agent-volume`.
    pub labels: Labels,
}

/// A volume on the backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeRef {
    /// The backend's id.
    pub provider_id: String,
    /// `agv-<short10>`.
    pub name: String,
}

/// What `create` makes.
#[derive(Clone, Debug)]
pub struct CreateMachine {
    /// Ever One's id.
    pub machine_id: String,
    /// The caller's instance id (opaque).
    pub instance_id: String,
    /// `ag-<short10>`.
    pub hostname: String,
    /// Provider-neutral size.
    pub size: MachineSize,
    /// From `resolve_image`.
    pub image: ImageRef,
    /// Region and locations.
    pub placement: Placement,
    /// The effective isolation of PS §2C step 1.
    pub isolation: Isolation,
    /// Base sets + profile + the caller's signed sets.
    pub egress: EgressAllowlist,
    /// The cloud-init document (Hetzner, other clouds).
    pub user_data: UserData,
    /// `enroll.toml` itself, for backends that deliver it another way (Proxmox: the guest agent,
    /// PS §5.3; Kubernetes: a Secret). Write-only.
    pub enroll_toml: SecretString,
    /// PS §1 labels.
    pub labels: Labels,
    /// The data volume to create with the machine, if it has none yet.
    pub data_volume: Option<DataVolume>,
    /// Existing volumes to attach at create (a hibernated machine's kept volume).
    pub volumes: Vec<VolumeRef>,
    /// Start it (default true).
    pub start: bool,
}

/// A fresh enrollment token for `:rejoin` (IA §3.3).
#[derive(Clone, Debug)]
pub struct EnrollmentDelivery {
    /// The caller's instance id.
    pub instance_id: String,
    /// Write-only.
    pub token: SecretString,
    /// When it stops working.
    pub expires_at: OffsetDateTime,
    /// The rendered `enroll.toml` (PS §5.1) carrying the token. Write-only.
    pub enroll_toml: SecretString,
}

/// How `stop` stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopMode {
    /// ACPI shutdown, then the caller decides.
    Graceful {
        /// How long to wait.
        timeout: Duration,
    },
    /// Power off.
    Force,
}

/// A provider snapshot's kind (client data is exported by the runtime, never snapshotted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotKind {
    /// The root disk, for image builds.
    Root,
    /// A running machine, for an incident.
    Forensic,
}

/// What `snapshot` takes.
#[derive(Clone, Debug)]
pub struct SnapshotRequest {
    /// The kind.
    pub kind: SnapshotKind,
    /// A description.
    pub description: String,
    /// Labels.
    pub labels: Labels,
}

/// A snapshot on the backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotRef {
    /// The backend's id.
    pub provider_id: String,
}

/// A snapshot the backend made.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Where it is.
    pub r#ref: SnapshotRef,
    /// When.
    pub created_at: OffsetDateTime,
}

/// What `restore` does.
#[derive(Clone, Debug)]
pub enum RestoreRequest {
    /// A new machine from a snapshot (image builds, forensics).
    NewMachineFromSnapshot {
        /// The snapshot.
        snapshot: SnapshotRef,
        /// The machine to create.
        create: Box<CreateMachine>,
    },
    /// Roll back in place (Proxmox only).
    InPlace {
        /// The machine.
        machine: MachineRef,
        /// The snapshot.
        snapshot: SnapshotRef,
    },
}

/// What `resize` changes.
#[derive(Clone, Debug)]
pub enum ResizeTarget {
    /// The machine's size (applied at the next start on some backends).
    Machine {
        /// The machine.
        machine: MachineRef,
        /// The new size.
        size: MachineSize,
    },
    /// A volume (grow only).
    Volume {
        /// The volume.
        volume: VolumeRef,
        /// The new size.
        size_gb: u32,
    },
}

/// What `destroy` deletes.
#[derive(Clone, Debug)]
pub enum DestroyTarget {
    /// A machine.
    Machine(MachineRef),
    /// A volume.
    Volume(VolumeRef),
    /// A snapshot.
    Snapshot(SnapshotRef),
}

/// Why something is destroyed (PS §3.2 decides which reasons need an export and approvals).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DestroyReason {
    /// Provisioning failed before any client workspace existed.
    ProvisionFailed,
    /// An eval runner.
    EvalRunner,
    /// The old machine of an image upgrade.
    UpgradeOldMachine,
    /// 72 h hibernation (VM backends delete the server, keep the volume).
    Hibernate,
    /// Engagement end.
    Offboarding,
    /// Retention wipe.
    Wipe,
    /// Trial end.
    Trial,
    /// Incident.
    Incident,
}

/// A destroy request.
#[derive(Clone, Debug)]
pub struct DestroyRequest {
    /// What.
    pub target: DestroyTarget,
    /// Why.
    pub reason: DestroyReason,
    /// The caller's `approval_refs`; two distinct ones for a prod archive destroy.
    pub approval_ids: Vec<String>,
    /// The verified export (required for Hibernate, Offboarding, Trial, Incident).
    pub export_ref: Option<String>,
}

/// A volume operation.
#[derive(Clone, Debug)]
pub enum VolumeAttach {
    /// Create, then attach.
    CreateAndAttach {
        /// `agv-<short10>`.
        name: String,
        /// Size.
        size_gb: u32,
        /// Location.
        location: String,
        /// Labels.
        labels: Labels,
    },
    /// Attach an existing volume.
    Attach(VolumeRef),
    /// Detach.
    Detach(VolumeRef),
    /// Move to another machine.
    Move {
        /// The volume.
        volume: VolumeRef,
        /// The new holder.
        to: MachineRef,
    },
}

/// A backend's in-flight operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpHandle {
    /// The backend's action id (hcloud action id, PVE UPID, a Kubernetes object version).
    pub provider_op_id: String,
    /// The node, where the backend has nodes.
    pub node: Option<String>,
    /// When it started.
    pub started_at: OffsetDateTime,
}

/// How an operation ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpOutcome {
    /// Done.
    Succeeded,
    /// Failed.
    Failed {
        /// The backend's code.
        code: String,
        /// The backend's message.
        message: String,
    },
}

/// The backend's machine states (PS §3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MachineState {
    /// Being created.
    Creating,
    /// Starting.
    Starting,
    /// Running.
    Running,
    /// Stopping.
    Stopping,
    /// Off.
    Off,
    /// Rebuilding.
    Rebuilding,
    /// Migrating.
    Migrating,
    /// Being deleted.
    Deleting,
    /// The backend answers 404.
    Missing,
    /// Anything else.
    Unknown,
}

/// A machine's status on the backend.
#[derive(Clone, Debug)]
pub struct MachineStatus {
    /// State.
    pub state: MachineState,
    /// Location.
    pub location: String,
    /// The backend's size name.
    pub size_name: String,
    /// The backend's image id.
    pub image_id: String,
    /// Delete protection on.
    pub protection: bool,
    /// Attached volumes.
    pub volumes: Vec<VolumeRef>,
    /// The backend's own status text.
    pub provider_raw: String,
}

/// A machine the backend created.
#[derive(Clone, Debug)]
pub struct Machine {
    /// Where it is.
    pub r#ref: MachineRef,
    /// Its status.
    pub status: MachineStatus,
    /// Public IPv4, if any.
    pub ipv4: Option<IpAddr>,
    /// Public IPv6, if any.
    pub ipv6: Option<IpAddr>,
    /// When.
    pub created_at: OffsetDateTime,
    /// Labels.
    pub labels: Labels,
}

/// A finished destroy.
#[derive(Clone, Debug)]
pub struct DestroyReceipt {
    /// What was destroyed.
    pub target: DestroyTarget,
    /// True only after a follow-up read answered 404 / absent.
    pub provider_confirmed_absent: bool,
    /// When that read happened.
    pub checked_at: OffsetDateTime,
}

/// A volume's attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeAttachment {
    /// The volume.
    pub volume: VolumeRef,
    /// The holder, if attached.
    pub machine: Option<MachineRef>,
    /// Where the guest sees it, when the backend says.
    pub device_hint: Option<String>,
}

/// A label selector for reconciliation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LabelSelector(pub Labels);

/// A resource the backend holds with Ever One's labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderResource {
    /// `server`, `volume`, `vm`, `pod`, `pvc`, …
    pub kind: String,
    /// The backend's id.
    pub provider_id: String,
    /// Its labels.
    pub labels: Labels,
}

/// How a target's cost is known (PS §2C `cost_model`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostBasis {
    /// The backend's price API.
    ProviderPricing,
    /// The target's rate card.
    RateCard,
    /// A tenant-owned target the tenant pays directly (amounts 0).
    TenantPaid,
}

/// One size's price on one target (PS §3.1 `price()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriceQuote {
    /// EUR per running hour.
    pub eur_per_hour_running: Decimal,
    /// EUR per stopped hour (Hetzner bills a stopped server in full, A5).
    pub eur_per_hour_stopped: Decimal,
    /// EUR per GB-month of volume.
    pub eur_per_gb_month_volume: Decimal,
    /// EUR per month for a primary IPv4.
    pub eur_per_month_ipv4: Decimal,
    /// How it is known.
    pub basis: CostBasis,
    /// The price source's reference.
    pub price_ref: String,
    /// When it was read.
    pub valid_at: OffsetDateTime,
}

/// A target as a backend needs it to act: its settings and the credentials it runs on (PS §2C).
/// Credentials never leave the provisioner; `Debug` redacts them.
#[derive(Clone)]
pub struct TargetConfig {
    /// `tgt_…` or a platform slug.
    pub target_id: String,
    /// The backend's settings (`config` of PS §2C's `TargetSpec`).
    pub config: serde_json::Value,
    /// The backend's credentials (`credentials` of PS §2C's `TargetSpec`), write-only.
    pub credentials: Option<serde_json::Value>,
}

impl std::fmt::Debug for TargetConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TargetConfig")
            .field("target_id", &self.target_id)
            .field("config", &self.config)
            .field(
                "credentials",
                &self.credentials.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}
