//! The volume seam (spec 034 / H13 decision 3), beside [`crate::workload_target`].
//!
//! A volume is created and grown as desired state: the `volume` resource compiles to a workload
//! with one named volume and H03's rollout applies it like any other. What is **not** desired
//! state goes through a [`VolumeTarget`]: reading a volume ([`VolumeTarget::inspect`],
//! [`VolumeTarget::locate`]), snapshots and restores, streams for moves, clones and backups (spec
//! H15), key rotation, and deleting the data, which only `volumes.destroy` does (decision 33).
//!
//! **What a kind cannot do it says twice**, as for workload targets: the verb answers
//! [`TargetError::Unsupported`] and [`VolumeCapabilities`] says it is absent. The base verbs
//! (`inspect`, `locate`, `delete`) have no default body; the others default to `Unsupported`.
//!
//! **Idempotency** rides on the ids One chooses: a snapshot is named by its `snap_…` id before it
//! is taken and a transfer by its `xfer_…` id, so a retried call finds its own earlier effect.
//! Deleting a volume or a snapshot that is gone is a success.
//!
//! **Keys never travel here.** An encrypted volume's key reaches the node that holds it just in
//! time over the link (decision 19), never as an argument of these verbs; a transfer ticket's
//! secret is redacted from every `Debug` print, and One stores only its hash.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::OneError;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use utoipa::ToSchema;

use crate::workload::{Encryption, Process, VolumeKind, Workload};
use crate::workload_target::{
    Capabilities, IdempotencyKey, TargetCx, TargetError, TargetKind, TargetRow, Unmet,
};

/// What holds a volume's data (plan §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum VolumeDriver {
    /// A directory in a node's storage pool (decision 6).
    Dir,
    /// A sparse image file on a loop device, optionally LUKS2 (decision 6).
    Image,
    /// A Kubernetes `PersistentVolumeClaim` (decision 15).
    Pvc,
    /// The in-memory fake.
    Fake,
}

impl VolumeDriver {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dir => "dir",
            Self::Image => "image",
            Self::Pvc => "pvc",
            Self::Fake => "fake",
        }
    }
}

/// Who may mount a volume at once (decision 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum VolumeAccess {
    /// One process, one replica.
    Exclusive,
    /// Any processes and replicas on the volume's node.
    #[default]
    Node,
    /// Any node (`ReadWriteMany` classes only; refused on node targets).
    Shared,
}

impl VolumeAccess {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exclusive => "exclusive",
            Self::Node => "node",
            Self::Shared => "shared",
        }
    }
}

/// Where a volume's life stands (plan §1; H01's phases are derived from it, decision 35).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum VolumeState {
    /// Recorded, not created yet.
    #[default]
    Pending,
    /// Being created.
    Creating,
    /// Created and usable.
    Available,
    /// Encrypted and closed: its key has not been leased since the node started (decision 20).
    Locked,
    /// Growing online.
    Resizing,
    /// A snapshot is being taken.
    Snapshotting,
    /// Its content is being replaced from a snapshot.
    Restoring,
    /// Being copied to another place.
    Moving,
    /// Detached and kept: a moved volume's source, a scaled-down replica's volume.
    Retained,
    /// Its data is being deleted.
    Deleting,
    /// Its data is gone.
    Deleted,
    /// The last operation failed; the reason is kept with it.
    Failed,
}

impl VolumeState {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Creating => "creating",
            Self::Available => "available",
            Self::Locked => "locked",
            Self::Resizing => "resizing",
            Self::Snapshotting => "snapshotting",
            Self::Restoring => "restoring",
            Self::Moving => "moving",
            Self::Retained => "retained",
            Self::Deleting => "deleting",
            Self::Deleted => "deleted",
            Self::Failed => "failed",
        }
    }

    /// Why a file session (spec H18) cannot open the volume now, or `None` when it can (decision
    /// 31): a locked, moving, restoring or deleting volume answers with its state, and so does one
    /// that does not exist yet, is gone, or failed.
    #[must_use]
    pub const fn files_refusal(self) -> Option<&'static str> {
        match self {
            Self::Available | Self::Resizing | Self::Snapshotting | Self::Retained => None,
            Self::Locked => {
                Some("the volume is locked: its node has not received its key since it started")
            }
            Self::Moving => Some("the volume is being moved"),
            Self::Restoring => Some("the volume is being restored"),
            Self::Deleting | Self::Deleted => Some("the volume is being deleted"),
            Self::Pending | Self::Creating => Some("the volume is not created yet"),
            Self::Failed => Some("the volume's last operation failed"),
        }
    }
}

/// The volume a verb acts on, as One knows it (a row of `p_volumes.volumes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VolumeRef {
    /// The `volume` resource (`res_…`).
    pub id: String,
    /// The replica, for a per-replica volume's child (decision 5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<u32>,
    /// Its name on the target: [`VolumeRef::engine_name`], or an adopted volume's own name.
    pub external_name: String,
    /// What holds it.
    pub driver: VolumeDriver,
    /// The node pool, or the Kubernetes storage class (decision 7: one field, two meanings).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// The node target it lives on (node volumes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The namespace its claim lives in (Kubernetes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Its size.
    pub size_gib: u32,
    /// Who may mount it at once.
    #[serde(default)]
    pub access: VolumeAccess,
    /// Encrypted at rest.
    #[serde(default)]
    pub encrypted: bool,
    /// The version of its key (0 when not encrypted).
    #[serde(default)]
    pub key_version: u32,
}

impl VolumeRef {
    /// The name One gives a volume's data on a target: `ever-<id>`, or `ever-<id>-<replica>` for a
    /// per-replica child (spec H05 decision 4, decision 5).
    #[must_use]
    pub fn engine_name(id: &str, replica: Option<u32>) -> String {
        match replica {
            Some(n) => format!("ever-{id}-{n}"),
            None => format!("ever-{id}"),
        }
    }
}

/// A process that mounts a volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ConsumerMount {
    /// The consuming resource (`res_…`).
    pub resource: String,
    /// The process.
    pub process: String,
    /// Where it is mounted.
    pub path: String,
    /// Mounted read-only.
    #[serde(default)]
    pub read_only: bool,
}

/// What [`VolumeTarget::inspect`] reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VolumeInfo {
    /// Its state on the target.
    pub state: VolumeState,
    /// Its size on the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Bytes in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_bytes: Option<u64>,
    /// Inodes in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_inodes: Option<u64>,
    /// The node that holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The key version it opens with (encrypted volumes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_version: Option<u32>,
    /// The processes mounting it now.
    #[serde(default)]
    pub consumers: Vec<ConsumerMount>,
}

/// A volume a target holds, as [`VolumeTarget::list`] answers it: only the ones carrying One's
/// label (decision 34's adoption lists the others).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ListedVolume {
    /// Its name on the target.
    pub external_name: String,
    /// The `volume` resource its label names (`res_…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// Its size, when the target says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Encrypted at rest.
    #[serde(default)]
    pub encrypted: bool,
}

/// Where a volume lives, for spec H18's file browser (decision 31).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VolumeLocation {
    /// The target (`tgt_…`).
    pub target: String,
    /// The node that holds it (node volumes; on Kubernetes, the consumer pod's node).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The engine volume's name (nodes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_name: Option<String>,
    /// The claim's name (Kubernetes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pvc: Option<String>,
    /// The claim's namespace (Kubernetes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// The processes mounting it now.
    #[serde(default)]
    pub consumers: Vec<ConsumerMount>,
    /// The uid that owns its root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_uid: Option<u32>,
    /// Its state: a file session refuses the ones [`VolumeState::files_refusal`] names.
    pub state: VolumeState,
}

/// How a snapshot is held (decision 25).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotKind {
    /// A reflink copy of an image file.
    Native,
    /// A tar.zst of the content in the pool's `.snapshots/` directory.
    Archive,
    /// A CSI `VolumeSnapshot`.
    Csi,
}

/// Where a snapshot is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotLocation {
    /// On the volume's node.
    Node,
    /// In the volume's cluster.
    Cluster,
    /// In a storage destination (an export).
    Storage,
}

/// How consistent a snapshot is (decision 25).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Consistency {
    /// What a power cut would leave.
    #[default]
    Crash,
    /// The application's own hooks ran around it.
    App,
}

/// Why a snapshot was taken (decision 25): a person, or an operation that takes one first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotReason {
    /// Asked for; kept until deleted.
    Manual,
    /// Before a grow.
    PreGrow,
    /// Before a restore.
    PreRestore,
    /// Before a move.
    PreMove,
    /// Before a reset.
    PreReset,
    /// Before a release that touches a consumer's mounts.
    PreRelease,
}

impl SnapshotReason {
    /// Whether it is an automatic snapshot (expires after 30 days).
    #[must_use]
    pub const fn automatic(self) -> bool {
        !matches!(self, Self::Manual)
    }
}

/// What [`VolumeTarget::snapshot`] is asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotSpec {
    /// The snapshot's id (`snap_…`), chosen by One before it is taken.
    pub id: String,
    /// How consistent it must be (`app` hooks run in a consumer around it).
    #[serde(default)]
    pub consistency: Consistency,
    /// Why it is taken.
    pub reason: SnapshotReason,
}

/// A snapshot a target took.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    /// `snap_…`.
    pub id: String,
    /// How it is held.
    pub kind: SnapshotKind,
    /// Where it is kept.
    pub location: SnapshotLocation,
    /// The target's own name for it (a path, a `VolumeSnapshot`'s name).
    pub location_ref: String,
    /// Its size, when the target knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// How consistent it is.
    #[serde(default)]
    pub consistency: Consistency,
    /// The key version it is encrypted under (encrypted volumes' snapshots stay encrypted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_version: Option<u32>,
}

/// What [`VolumeTarget::restore`] is asked for (decision 26).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RestoreSpec {
    /// The snapshot to restore from.
    pub snapshot: Snapshot,
    /// A new volume to restore into (a clone); `None` replaces the volume's own content, after
    /// the caller stopped its consumers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub into: Option<VolumeRef>,
}

/// Why data is streamed (plan §1, `p_volumes.transfers.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TransferMode {
    /// A volume moves to another place (decision 28).
    Move,
    /// A copy into a new volume (decision 29).
    Clone,
    /// A restore from a stream (spec H15).
    Restore,
    /// An archive for storage (spec 019's format; H01's export before destroy, H15's backups).
    Export,
}

/// How the stream travels (decision 30).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TransferPath {
    /// Agent to agent over mTLS with node certificates and the ticket.
    #[default]
    Direct,
    /// Through One's link, capped (50 MiB/s), when neither side reaches the other.
    Relay,
}

/// What a stream carries out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum StreamSource {
    /// The volume as it is now (a move's first pass runs while consumers serve).
    Live,
    /// A snapshot, by its `location_ref`.
    Snapshot(String),
}

/// The other end of a stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StreamPeer {
    /// Its target (`tgt_…`).
    pub target: String,
    /// Its node, when the peer is a node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The address it is reached at (`host:port`), once the receiver listens (direct path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

/// What [`VolumeTarget::stream_out`] and [`VolumeTarget::stream_in`] are asked for (decision 30).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StreamSpec {
    /// The transfer (`xfer_…`), chosen by One.
    pub transfer: String,
    /// Why.
    pub mode: TransferMode,
    /// What is carried (read by the sender).
    pub source: StreamSource,
    /// The other end.
    pub peer: StreamPeer,
    /// How it travels.
    #[serde(default)]
    pub path: TransferPath,
    /// The pass: 1 copies every file; 2 copies what changed since pass 1's manifest, and the
    /// deletions (decision 28).
    #[serde(default = "first_pass")]
    pub pass: u32,
    /// The last file the receiver acknowledged: a broken stream resumes after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_after: Option<String>,
}

const fn first_pass() -> u32 {
    1
}

/// A transfer's one-time ticket (decision 30): a 32-byte secret, bound to one volume, source and
/// destination, valid for an hour. Both agents get it once; One keeps only
/// [`StreamTicket::secret_hash`]. `Debug` never prints the secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamTicket {
    /// The transfer it opens (`xfer_…`).
    pub transfer: String,
    /// The secret, hex.
    pub secret: String,
    /// When it stops opening anything (Unix seconds).
    pub expires_unix: i64,
}

impl std::fmt::Debug for StreamTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamTicket")
            .field("transfer", &self.transfer)
            .field("secret", &"<redacted>")
            .field("expires_unix", &self.expires_unix)
            .finish()
    }
}

impl StreamTicket {
    /// `sha256:<hex>` of the secret: what One stores (`p_volumes.transfers.ticket_hash`).
    #[must_use]
    pub fn secret_hash(&self) -> String {
        format!(
            "sha256:{}",
            hex::encode(Sha256::digest(self.secret.as_bytes()))
        )
    }
}

/// A started stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StreamHandle {
    /// The transfer.
    pub transfer: String,
    /// How it travels.
    pub path: TransferPath,
    /// Where the receiver listens (`host:port`, direct path), for the sender's [`StreamPeer`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

/// What [`VolumeTarget::rekey`] is asked for (decision 21): the key slot of `from_version` is
/// replaced by `to_version`'s, online. Both keys reach the node by lease, never here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RekeySpec {
    /// The key version that opens the volume now.
    pub from_version: u32,
    /// The new key version.
    pub to_version: u32,
}

/// What [`VolumeTarget::reencrypt`] is asked for (decision 21): the volume's master key is
/// replaced online, throttled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReencryptSpec {
    /// The key version that opens the volume now.
    pub from_version: u32,
    /// The new key version.
    pub to_version: u32,
    /// At most this many MiB per second (50 by default).
    #[serde(default = "fifty")]
    pub rate_mibps: u32,
}

const fn fifty() -> u32 {
    50
}

/// What a target's volumes can do beyond the base verbs. Every key absent is a verb that answers
/// [`TargetError::Unsupported`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per verb, as the capability document lists them"
)]
pub struct VolumeCapabilities {
    /// The drivers it holds volumes with.
    #[serde(default)]
    pub drivers: Vec<VolumeDriver>,
    /// The snapshot kinds it takes (empty: no snapshots).
    #[serde(default)]
    pub snapshots: Vec<SnapshotKind>,
    /// Restores from its snapshots.
    #[serde(default)]
    pub restore: bool,
    /// Streams in and out (moves, clones, backups).
    #[serde(default)]
    pub streams: bool,
    /// Key slot rotation.
    #[serde(default)]
    pub rekey: bool,
    /// Master key re-encryption.
    #[serde(default)]
    pub reencrypt: bool,
    /// Empties a volume in place (decision 27's reset).
    #[serde(default)]
    pub wipe: bool,
}

/// One adapter's volume verbs (decision 3): async and object-safe, beside its
/// [`crate::workload_target::WorkloadTarget`].
#[async_trait]
pub trait VolumeTarget: Send + Sync {
    /// The kind this adapter serves.
    fn kind(&self) -> TargetKind;

    /// What `target`'s volumes can do.
    fn capabilities(&self, target: &TargetRow) -> VolumeCapabilities;

    /// The volume's state, size, usage, node, key version and consumers.
    ///
    /// # Errors
    /// [`TargetError::Invalid`] when the target holds no such volume; reachability failures.
    async fn inspect(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
    ) -> Result<VolumeInfo, TargetError>;

    /// Where the volume lives, for a file session (decision 31). A volume in a state a session
    /// refuses still answers, with that state.
    ///
    /// # Errors
    /// [`TargetError::Invalid`] when the target holds no such volume; reachability failures.
    async fn locate(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
    ) -> Result<VolumeLocation, TargetError>;

    /// Deletes the volume's data and the snapshots kept beside it (decision 33). Only
    /// `volumes.destroy` calls it. Idempotent by `key`; a volume already gone is a success.
    ///
    /// # Errors
    /// [`TargetError::Invalid`] while a process mounts it; reachability failures.
    async fn delete(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        key: IdempotencyKey,
    ) -> Result<(), TargetError>;

    /// Takes a snapshot (decision 25). A snapshot already taken under `spec.id` is answered again.
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter takes snapshots.
    async fn snapshot(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        spec: &SnapshotSpec,
    ) -> Result<Snapshot, TargetError> {
        let _ = (cx, target, volume, spec);
        Err(TargetError::unsupported("volume.snapshot"))
    }

    /// Restores a snapshot into the volume (its consumers stopped) or into a new one (decision 26).
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter restores.
    async fn restore(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        spec: &RestoreSpec,
    ) -> Result<(), TargetError> {
        let _ = (cx, target, volume, spec);
        Err(TargetError::unsupported("volume.restore"))
    }

    /// Empties the volume in place (decision 27, `volumes.reset`; its consumers stopped): every
    /// file in it removed, the volume itself kept with its driver, size and key. An empty volume
    /// is a success, so a step run again asks again.
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter wipes; [`TargetError::Invalid`] while a
    /// process mounts it.
    async fn wipe(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
    ) -> Result<(), TargetError> {
        let _ = (cx, target, volume);
        Err(TargetError::unsupported("volume.wipe"))
    }

    /// The volumes carrying One's label that the target holds (the reconcile's orphan report,
    /// plan §4: listed, never deleted).
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter lists; reachability failures.
    async fn list(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
    ) -> Result<Vec<ListedVolume>, TargetError> {
        let _ = (cx, target);
        Err(TargetError::unsupported("volume.list"))
    }

    /// Deletes a snapshot; one already gone is a success.
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter takes snapshots.
    async fn delete_snapshot(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        snapshot: &Snapshot,
    ) -> Result<(), TargetError> {
        let _ = (cx, target, volume, snapshot);
        Err(TargetError::unsupported("volume.delete_snapshot"))
    }

    /// Starts sending the volume (or a snapshot of it) as a tar.zst stream with a per-file SHA-256
    /// manifest (decision 30) to `spec.peer`, opened with `ticket`.
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter streams.
    async fn stream_out(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        spec: &StreamSpec,
        ticket: &StreamTicket,
    ) -> Result<StreamHandle, TargetError> {
        let _ = (cx, target, volume, spec, ticket);
        Err(TargetError::unsupported("volume.stream_out"))
    }

    /// Starts receiving a stream into the volume (new or stopped), accepting only `ticket`.
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter streams.
    async fn stream_in(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        spec: &StreamSpec,
        ticket: &StreamTicket,
    ) -> Result<StreamHandle, TargetError> {
        let _ = (cx, target, volume, spec, ticket);
        Err(TargetError::unsupported("volume.stream_in"))
    }

    /// Replaces the volume's key slot online (decision 21).
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter encrypts volumes itself.
    async fn rekey(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        spec: RekeySpec,
    ) -> Result<(), TargetError> {
        let _ = (cx, target, volume, spec);
        Err(TargetError::unsupported("volume.rekey"))
    }

    /// Re-encrypts the volume under a new master key online, throttled (decision 21).
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter encrypts volumes itself.
    async fn reencrypt(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        spec: ReencryptSpec,
    ) -> Result<(), TargetError> {
        let _ = (cx, target, volume, spec);
        Err(TargetError::unsupported("volume.reencrypt"))
    }
}

/// Where a workload's volumes cannot go (spec 034 / H13 decisions 4, 7, 12, 19-23): the rules a
/// placement checks beside [`Capabilities::unmet`], each naming the rule. Empty when every volume
/// fits `kind`'s target with `capabilities`.
#[must_use]
pub fn placement_problems(
    kind: TargetKind,
    capabilities: &Capabilities,
    workload: &Workload,
) -> Vec<Unmet> {
    let mut out = Vec::new();
    let mut miss = |capability: &str, message: String| {
        out.push(Unmet {
            capability: capability.to_owned(),
            message,
        });
    };
    let node_kind = matches!(kind, TargetKind::Node | TargetKind::NodePool);
    for volume in &workload.volumes {
        let name = &volume.name;
        match volume.kind {
            VolumeKind::Bind if !capabilities.bind_mounts => miss(
                "bind_mounts",
                if kind == TargetKind::Kubernetes {
                    format!(
                        "`{name}` mounts a host path, which a cluster's pod security forbids: use a \
                         volume (a claim) instead"
                    )
                } else {
                    format!("`{name}` mounts a host path, which only your own servers allow")
                },
            ),
            VolumeKind::Named => {
                let access = volume.access.unwrap_or_default();
                if access == VolumeAccess::Shared {
                    if node_kind {
                        miss(
                            "volumes.access",
                            format!(
                                "`{name}` is shared across nodes, which a server's volumes are not: \
                                 use `node` or `exclusive` access"
                            ),
                        );
                    } else if !volume
                        .class
                        .as_ref()
                        .is_some_and(|c| capabilities.rwx_classes.contains(c))
                    {
                        miss(
                            "rwx_classes",
                            format!(
                                "`{name}` is shared, so its class must be one many nodes can write \
                                 at once ({})",
                                listed(&capabilities.rwx_classes)
                            ),
                        );
                    }
                }
                if let Some(class) = &volume.class
                    && !capabilities.storage_classes.contains(class)
                {
                    miss(
                        "storage_classes",
                        format!(
                            "`{name}` names the class `{class}`, which the target does not have ({})",
                            listed(&capabilities.storage_classes)
                        ),
                    );
                }
                if volume.encryption == Some(Encryption::Required)
                    && !capabilities.volume_encryption
                {
                    miss(
                        "volume_encryption",
                        format!(
                            "`{name}` must be encrypted at rest and the target cannot encrypt it"
                        ),
                    );
                }
                if volume.io_limits.is_some_and(|l| l.any()) && !capabilities.volume_io_limits {
                    miss(
                        "volume_io_limits",
                        format!("`{name}` has IO limits and the target cannot apply them"),
                    );
                }
                let consumers: Vec<&Process> = workload
                    .processes
                    .iter()
                    .filter(|p| p.mounts.iter().any(|m| &m.volume == name))
                    .collect();
                let replicas = |p: &Process| p.autoscale.as_ref().map_or(p.replicas, |a| a.max);
                if access == VolumeAccess::Exclusive
                    && (consumers.len() > 1 || consumers.iter().any(|p| replicas(p) > 1))
                {
                    miss(
                        "volumes.access",
                        format!("`{name}` is exclusive: one process with one replica mounts it"),
                    );
                }
                if volume.per_replica && consumers.len() > 1 {
                    miss(
                        "volumes.per_replica",
                        format!("`{name}` is per replica: one process mounts it"),
                    );
                }
            }
            VolumeKind::Bind | VolumeKind::File | VolumeKind::Tmpfs => {}
        }
    }
    out
}

fn listed(names: &[String]) -> String {
    if names.is_empty() {
        "it lists none".to_owned()
    } else {
        format!("it has {}", names.join(", "))
    }
}

/// The keys of encrypted volumes (spec 034 / H13 decision 19): made on the first lease, kept sealed
/// by the `volumes` plugin, and leased just in time to the node that holds the volume over the
/// node's `secret.value` ask (H04's lease), never stored on a node.
#[async_trait]
pub trait VolumeKeyStore: Send + Sync {
    /// The key of the encrypted `volume` resource `resource` of `workspace` (`size_gib` large),
    /// made and sealed on the first lease; the same key on every lease after.
    ///
    /// # Errors
    /// Storage or sealing failures.
    async fn lease(
        &self,
        workspace: ever_one_core::WorkspaceId,
        resource: &str,
        size_gib: u32,
    ) -> Result<String, OneError>;

    /// The key of `version` of the volume: the current one, or the next one of a rotation under
    /// way (decision 21); `None` for any other version, or a volume without a key.
    ///
    /// # Errors
    /// Storage or sealing failures.
    async fn lease_version(
        &self,
        workspace: ever_one_core::WorkspaceId,
        resource: &str,
        version: u32,
    ) -> Result<Option<String>, OneError>;

    /// The rotation under way (decision 21), if any: what a node that opens the volume meanwhile
    /// asks for, since the rekey may have removed the current key's slot already.
    ///
    /// # Errors
    /// Storage failures.
    async fn rotation(
        &self,
        workspace: ever_one_core::WorkspaceId,
        resource: &str,
    ) -> Result<Option<KeyRotation>, OneError>;

    /// Starts a key rotation (decision 21): the next key, made and sealed beside the current one.
    /// Called again while one is under way, it answers that one, so a retried rotation asks the
    /// node for the same key.
    ///
    /// # Errors
    /// A volume without a key yet (`not_found`); storage or sealing failures.
    async fn begin_rotation(
        &self,
        workspace: ever_one_core::WorkspaceId,
        resource: &str,
    ) -> Result<KeyRotation, OneError>;

    /// Ends the rotation to `to_version` once the node holds it: the next key becomes the
    /// current one and the old is gone. Called again after the end, it changes nothing.
    ///
    /// # Errors
    /// No rotation to `to_version` (`conflict`); storage failures.
    async fn end_rotation(
        &self,
        workspace: ever_one_core::WorkspaceId,
        resource: &str,
        to_version: u32,
    ) -> Result<(), OneError>;
}

/// A key rotation under way (decision 21): the version that opens the volume now and the one
/// that will.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct KeyRotation {
    /// The current version.
    pub from_version: u32,
    /// The next version.
    pub to_version: u32,
}

/// Where the `volumes` plugin puts its [`VolumeKeyStore`]; empty without the plugin, and then no
/// volume key is leased.
#[derive(Clone, Default)]
pub struct VolumeKeys {
    inner: ever_one_core::BoundSlot<dyn VolumeKeyStore>,
}

ever_one_core::single_provider_slot!(VolumeKeys, inner, dyn VolumeKeyStore);

impl std::fmt::Debug for VolumeKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeKeys")
            .field("filled", &self.get().is_some())
            .finish()
    }
}

impl VolumeKeys {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Fills the slot.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn register(&self, store: Arc<dyn VolumeKeyStore>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(store)
    }

    /// The store, if a plugin filled the slot.
    #[must_use]
    pub fn get(&self) -> Option<Arc<dyn VolumeKeyStore>> {
        self.inner.get()
    }
}

/// The registry of volume adapters, one per [`TargetKind`].
#[derive(Clone, Default)]
pub struct VolumeTargets {
    inner: Arc<RwLock<BTreeMap<TargetKind, Arc<dyn VolumeTarget>>>>,
}

impl std::fmt::Debug for VolumeTargets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeTargets")
            .field("kinds", &self.kinds())
            .finish()
    }
}

impl VolumeTargets {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an adapter (replacing the one registered for the same kind).
    pub fn register(&self, adapter: Arc<dyn VolumeTarget>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(adapter.kind(), adapter);
    }

    /// The adapter for `kind`.
    #[must_use]
    pub fn get(&self, kind: TargetKind) -> Option<Arc<dyn VolumeTarget>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&kind)
            .cloned()
    }

    /// The adapter for `kind`, or the refusal a caller answers with.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] when no adapter holds volumes on `kind` targets here.
    pub fn require(&self, kind: TargetKind) -> Result<Arc<dyn VolumeTarget>, OneError> {
        self.get(kind).ok_or_else(|| {
            OneError::NotConfigured(format!("no adapter holds volumes on `{kind}` targets here"))
        })
    }

    /// Every kind with an adapter.
    #[must_use]
    pub fn kinds(&self) -> Vec<TargetKind> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The smallest adapter: the base verbs only.
    struct Bare;

    #[async_trait]
    impl VolumeTarget for Bare {
        fn kind(&self) -> TargetKind {
            TargetKind::Fake
        }

        fn capabilities(&self, _target: &TargetRow) -> VolumeCapabilities {
            VolumeCapabilities::default()
        }

        async fn inspect(
            &self,
            _cx: &TargetCx,
            _target: &TargetRow,
            _volume: &VolumeRef,
        ) -> Result<VolumeInfo, TargetError> {
            Err(TargetError::Invalid("no such volume".into()))
        }

        async fn locate(
            &self,
            _cx: &TargetCx,
            target: &TargetRow,
            volume: &VolumeRef,
        ) -> Result<VolumeLocation, TargetError> {
            Ok(VolumeLocation {
                target: target.id.clone(),
                node: volume.node.clone(),
                engine_name: Some(volume.external_name.clone()),
                pvc: None,
                namespace: None,
                consumers: Vec::new(),
                owner_uid: None,
                state: VolumeState::Locked,
            })
        }

        async fn delete(
            &self,
            _cx: &TargetCx,
            _target: &TargetRow,
            _volume: &VolumeRef,
            _key: IdempotencyKey,
        ) -> Result<(), TargetError> {
            Ok(())
        }
    }

    fn row() -> TargetRow {
        serde_json::from_value(json!({
            "id": "tgt_1", "workspace": null, "kind": "fake", "name": "fake-1"
        }))
        .unwrap()
    }

    fn volume() -> VolumeRef {
        VolumeRef {
            id: "res_1".into(),
            replica: None,
            external_name: VolumeRef::engine_name("res_1", None),
            driver: VolumeDriver::Fake,
            class: None,
            node: Some("tgt_node".into()),
            namespace: None,
            size_gib: 10,
            access: VolumeAccess::default(),
            encrypted: false,
            key_version: 0,
        }
    }

    #[tokio::test]
    async fn verbs_an_adapter_lacks_answer_unsupported() {
        let adapter: Arc<dyn VolumeTarget> = Arc::new(Bare);
        let (cx, target, volume) = (TargetCx::new(), row(), volume());
        let spec = SnapshotSpec {
            id: "snap_1".into(),
            consistency: Consistency::Crash,
            reason: SnapshotReason::Manual,
        };
        let err = adapter
            .snapshot(&cx, &target, &volume, &spec)
            .await
            .unwrap_err();
        assert_eq!(err, TargetError::unsupported("volume.snapshot"));
        assert_eq!(
            adapter.wipe(&cx, &target, &volume).await.unwrap_err(),
            TargetError::unsupported("volume.wipe")
        );
        assert_eq!(
            adapter.list(&cx, &target).await.unwrap_err(),
            TargetError::unsupported("volume.list")
        );
        let keys = RekeySpec {
            from_version: 1,
            to_version: 2,
        };
        assert_eq!(
            adapter
                .rekey(&cx, &target, &volume, keys)
                .await
                .unwrap_err()
                .code(),
            "unsupported"
        );
        // Its capabilities say the same.
        let caps = adapter.capabilities(&target);
        assert!(caps.snapshots.is_empty() && !caps.rekey && !caps.streams);
        // Control: a base verb answers.
        let at = adapter.locate(&cx, &target, &volume).await.unwrap();
        assert_eq!(at.engine_name.as_deref(), Some("ever-res_1"));
        assert!(
            at.state.files_refusal().is_some(),
            "a locked volume says so"
        );
    }

    #[test]
    fn the_registry_names_its_kinds() {
        let targets = VolumeTargets::new();
        assert!(targets.require(TargetKind::Node).is_err());
        targets.register(Arc::new(Bare));
        assert_eq!(targets.kinds(), vec![TargetKind::Fake]);
        assert!(targets.get(TargetKind::Fake).is_some());
        assert!(format!("{targets:?}").contains("Fake"));
    }

    #[test]
    fn names_on_the_wire() {
        assert_eq!(VolumeRef::engine_name("res_9", Some(2)), "ever-res_9-2");
        assert_eq!(json!(SnapshotReason::PreRelease), json!("pre-release"));
        assert_eq!(json!(VolumeState::Snapshotting), json!("snapshotting"));
        assert_eq!(
            json!(VolumeAccess::Exclusive),
            json!(VolumeAccess::Exclusive.as_str())
        );
        assert_eq!(
            json!(VolumeDriver::Image),
            json!(VolumeDriver::Image.as_str())
        );
        assert_eq!(
            json!(StreamSource::Snapshot("p".into())),
            json!({ "snapshot": "p" })
        );
        assert_eq!(json!(StreamSource::Live), json!("live"));
        assert!(SnapshotReason::PreMove.automatic() && !SnapshotReason::Manual.automatic());
        for state in [
            VolumeState::Pending,
            VolumeState::Creating,
            VolumeState::Available,
            VolumeState::Locked,
            VolumeState::Resizing,
            VolumeState::Snapshotting,
            VolumeState::Restoring,
            VolumeState::Moving,
            VolumeState::Retained,
            VolumeState::Deleting,
            VolumeState::Deleted,
            VolumeState::Failed,
        ] {
            assert_eq!(json!(state), json!(state.as_str()));
        }
        // A stream spec without a pass is a first pass.
        let spec: StreamSpec = serde_json::from_value(json!({
            "transfer": "xfer_1", "mode": "move", "source": "live",
            "peer": { "target": "tgt_2" }
        }))
        .unwrap();
        assert_eq!((spec.pass, spec.path), (1, TransferPath::Direct));
    }

    #[test]
    fn file_sessions_open_only_settled_volumes() {
        for state in [
            VolumeState::Locked,
            VolumeState::Moving,
            VolumeState::Restoring,
            VolumeState::Deleting,
        ] {
            assert!(state.files_refusal().is_some(), "{state:?}");
        }
        // Control.
        assert_eq!(VolumeState::Available.files_refusal(), None);
    }

    const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

    /// `web` (`replicas`) mounts `data` (`volume`), beside the other volumes in `more`.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the callers write the JSON inline"
    )]
    fn consumer(volume: serde_json::Value, replicas: u32, more: serde_json::Value) -> Workload {
        let mut volumes = vec![volume];
        volumes.extend(more.as_array().cloned().unwrap_or_default());
        serde_json::from_value(json!({
            "processes": [{
                "name": "web",
                "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": DIGEST },
                "replicas": replicas,
                "mounts": [{ "volume": "data", "path": "/data" }]
            }],
            "volumes": volumes
        }))
        .unwrap()
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "the callers write the JSON inline"
    )]
    fn caps(value: serde_json::Value) -> Capabilities {
        Capabilities::parse(&value).unwrap()
    }

    fn keys(problems: &[Unmet]) -> Vec<&str> {
        problems.iter().map(|u| u.capability.as_str()).collect()
    }

    /// A-H13-11 (contract half): each refusal names its rule; a valid placement passes.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one table of refusals and one of controls: splitting them hides the pairing"
    )]
    fn volumes_are_placed_only_where_their_rules_hold() {
        let node = caps(json!({ "volumes": "local", "storage_classes": ["default"] }));
        let cluster = caps(json!({
            "volumes": "network", "storage_classes": ["standard", "nfs"], "rwx_classes": ["nfs"]
        }));
        let data = |extra: serde_json::Value| {
            let mut v = json!({ "name": "data", "volume_id": "res_1" });
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            v
        };
        for (kind, capabilities, workload, rule) in [
            (
                TargetKind::Node,
                &node,
                consumer(data(json!({ "access": "exclusive" })), 2, json!([])),
                "volumes.access",
            ),
            (
                TargetKind::Node,
                &node,
                consumer(data(json!({ "access": "shared" })), 1, json!([])),
                "volumes.access",
            ),
            (
                TargetKind::Kubernetes,
                &cluster,
                consumer(
                    data(json!({ "access": "shared", "class": "standard" })),
                    1,
                    json!([]),
                ),
                "rwx_classes",
            ),
            (
                TargetKind::Node,
                &node,
                consumer(data(json!({ "class": "fast" })), 1, json!([])),
                "storage_classes",
            ),
            (
                TargetKind::Node,
                &node,
                consumer(data(json!({ "encryption": "required" })), 1, json!([])),
                "volume_encryption",
            ),
            (
                TargetKind::Node,
                &node,
                consumer(
                    data(json!({ "io_limits": { "read_mbps": 10 } })),
                    1,
                    json!([]),
                ),
                "volume_io_limits",
            ),
            (
                TargetKind::Kubernetes,
                &cluster,
                consumer(
                    data(json!({})),
                    1,
                    json!([{ "name": "host", "kind": "bind", "host_path": "/srv" }]),
                ),
                "bind_mounts",
            ),
        ] {
            let problems = placement_problems(kind, capabilities, &workload);
            assert_eq!(keys(&problems), [rule], "{problems:?}");
            assert!(
                problems[0].message.contains('`'),
                "names the volume: {problems:?}"
            );
        }
        // Autoscaling to more than one replica breaks `exclusive` too.
        let mut scaled = consumer(data(json!({ "access": "exclusive" })), 1, json!([]));
        scaled.processes[0].autoscale =
            serde_json::from_value(json!({ "min": 1, "max": 3, "cpu_target_pct": 70 })).unwrap();
        assert_eq!(
            keys(&placement_problems(TargetKind::Node, &node, &scaled)),
            ["volumes.access"]
        );

        // Controls: the same volumes where their rules hold.
        for (kind, capabilities, workload) in [
            (
                TargetKind::Node,
                &node,
                consumer(data(json!({ "access": "exclusive" })), 1, json!([])),
            ),
            (
                TargetKind::Node,
                &node,
                consumer(data(json!({ "class": "default" })), 3, json!([])),
            ),
            (
                TargetKind::Kubernetes,
                &cluster,
                consumer(
                    data(json!({ "access": "shared", "class": "nfs" })),
                    3,
                    json!([]),
                ),
            ),
            (
                TargetKind::Node,
                &caps(
                    json!({ "volumes": "local", "volume_encryption": true, "volume_io_limits": true, "bind_mounts": true }),
                ),
                consumer(
                    data(json!({ "encryption": "required", "io_limits": { "read_mbps": 10 } })),
                    1,
                    json!([{ "name": "host", "kind": "bind", "host_path": "/srv" }]),
                ),
            ),
        ] {
            assert_eq!(
                placement_problems(kind, capabilities, &workload),
                Vec::new(),
                "{workload:?}"
            );
        }
    }

    #[test]
    fn a_named_volume_is_named_by_its_volume_id_once_resolved() {
        let mut volume =
            crate::workload::WorkloadVolume::named("data", Some("db-data".into()), None);
        assert_eq!(
            volume.data_name("res_app").as_deref(),
            Some("ever-res_app-data")
        );
        let mut of = crate::workload::WorkloadVolume::named("db-data", None, Some(10 * 1024));
        of.access = Some(VolumeAccess::Exclusive);
        of.class = Some("fast".into());
        volume.take_settings("res_vol", &of);
        assert_eq!(volume.data_name("res_app").as_deref(), Some("ever-res_vol"));
        assert_eq!(
            (
                volume.name.as_str(),
                volume.size_mib,
                volume.access,
                volume.class.as_deref()
            ),
            (
                "data",
                Some(10 * 1024),
                Some(VolumeAccess::Exclusive),
                Some("fast")
            )
        );
        // Kinds that hold no data have no data name.
        let tmpfs: crate::workload::WorkloadVolume =
            serde_json::from_value(json!({ "name": "scratch", "kind": "tmpfs" })).unwrap();
        assert_eq!(tmpfs.data_name("res_app"), None);
    }

    #[test]
    fn a_ticket_never_prints_its_secret() {
        let ticket = StreamTicket {
            transfer: "xfer_1".into(),
            secret: "c0ffee".repeat(10),
            expires_unix: 1,
        };
        let printed = format!("{ticket:?}");
        assert!(
            !printed.contains("c0ffee") && printed.contains("<redacted>"),
            "{printed}"
        );
        let hash = ticket.secret_hash();
        assert!(hash.starts_with("sha256:") && hash.len() == 71, "{hash}");
        assert!(!hash.contains("c0ffee"));
    }
}
