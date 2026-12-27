//! Volumes on a node (spec 034 / H13): the `volume.*` commands under the prefix H13 reserved
//! ([`crate::command::EXTENSIONS`]), their payloads and answers, and the usage levels the agent
//! reports.
//!
//! A volume's data on a node is named `ever-<volume id>` (spec H05 decision 4). The `dir` driver
//! in the **default pool** is the engine's own named volume of that name under the engine's data
//! root (decision 7: the default pool is the data root), labelled so it is One's; volumes in
//! registered pools and the `image` driver come with the privileged helper (decision 8). An apply
//! never deletes a volume (decision 9): only [`VOLUME_DELETE`] does, and it refuses while a
//! container mounts it.

use serde::{Deserialize, Serialize};

/// `volume.create`: payload [`VolumeCreate`], answer [`VolumeOnNode`]. Creating one that exists
/// answers it as it is (idempotent).
pub const VOLUME_CREATE: &str = "volume.create";
/// `volume.inspect`: payload [`VolumeName`], answer [`VolumeOnNode`] with its usage, or
/// `not_found`.
pub const VOLUME_INSPECT: &str = "volume.inspect";
/// `volume.list`: no payload, answer `{ "volumes": [VolumeOnNode] }` (One's volumes only).
pub const VOLUME_LIST: &str = "volume.list";
/// `volume.delete`: payload [`VolumeName`], answer `{ "deleted": bool }` (`false`: it was gone).
/// Refused (`conflict`) while a container mounts it.
pub const VOLUME_DELETE: &str = "volume.delete";
/// `volume.pools`: no payload, answer `{ "pools": [Pool] }`.
pub const VOLUME_POOLS: &str = "volume.pools";
/// `volume.rekey`: payload [`VolumeRotate`], answer [`VolumeRotation`] (`done`). Replaces an
/// encrypted volume's key slot online (decision 21): the key of `to_version` added, that of
/// `from_version` removed, both leased by version. Idempotent: run again, it finishes or confirms.
pub const VOLUME_REKEY: &str = "volume.rekey";
/// `volume.reencrypt`: payload [`VolumeRotate`], answer [`VolumeRotation`]. Re-encrypts an
/// encrypted volume under a new master key online, at most `rate_mibps`, then replaces its key
/// slot (decision 21). A re-encryption outlasts a command, so the first ask starts it and answers
/// `running`; asked again, it answers `running` until it has finished (`done`), or says why it
/// failed once, and the ask after that starts it again.
pub const VOLUME_REENCRYPT: &str = "volume.reencrypt";

/// `volume.snapshot`: payload [`VolumeSnapshotAsk`], answer [`VolumeSnapshotOnNode`]. Takes the
/// volume's `native` snapshot (decision 25): a copy by reference of an `image` volume's file, its
/// filesystem frozen for the moment it takes; idempotent by the snapshot's id. A pool that cannot
/// copy by reference, or a `dir` volume, refuses (`unsupported`): its snapshot is an archive.
pub const VOLUME_SNAPSHOT: &str = "volume.snapshot";
/// `volume.snapshot_delete`: payload [`VolumeSnapshotAsk`], answer `{ "deleted": true }`; a
/// snapshot already gone is fine.
pub const VOLUME_SNAPSHOT_DELETE: &str = "volume.snapshot_delete";
/// `volume.restore`: payload [`VolumeSnapshotAsk`], answer [`VolumeOnNode`] (open again). Replaces
/// the volume's content with its snapshot (decision 26, into the same volume), a `native` one or
/// an `archive` ([`VolumeSnapshotAsk::kind`]): refused (`conflict`) while a running container
/// mounts it, so its consumers are stopped first.
pub const VOLUME_RESTORE: &str = "volume.restore";
/// `volume.wipe`: payload [`VolumeName`], answer [`VolumeOnNode`] (open). Empties the volume in
/// place (decision 27, `volumes.reset`): every file in it removed, the volume kept with its
/// driver, size and key (an `image` volume opened first, its filesystem emptied). Refused
/// (`conflict`) while a running container mounts it, so its consumers are stopped first; an empty
/// volume is a success.
pub const VOLUME_WIPE: &str = "volume.wipe";

/// The commands this module defines.
pub const COMMANDS: [&str; 11] = [
    VOLUME_CREATE,
    VOLUME_INSPECT,
    VOLUME_LIST,
    VOLUME_DELETE,
    VOLUME_POOLS,
    VOLUME_REKEY,
    VOLUME_REENCRYPT,
    VOLUME_SNAPSHOT,
    VOLUME_SNAPSHOT_DELETE,
    VOLUME_RESTORE,
    VOLUME_WIPE,
];

/// What [`VOLUME_SNAPSHOT`] and [`VOLUME_SNAPSHOT_DELETE`] are asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeSnapshotAsk {
    /// The volume's engine name.
    pub name: String,
    /// The snapshot's id (`snap_…`), chosen by One.
    pub snapshot: String,
    /// How the node keeps it, for [`VOLUME_RESTORE`] (left out for a `native` one, so the ask
    /// reads as before; an agent from before refuses an `archive` one as a payload it does not
    /// know).
    #[serde(default, skip_serializing_if = "NodeSnapshotKind::is_native")]
    pub kind: NodeSnapshotKind,
}

/// How a node keeps a snapshot (decision 25).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeSnapshotKind {
    /// The `image` volume's file copied by reference.
    #[default]
    Native,
    /// The volume's tree packed into an archive: a `dir` volume, or a pool that
    /// cannot copy by reference.
    Archive,
}

impl NodeSnapshotKind {
    /// Whether it is [`NodeSnapshotKind::Native`] (what an answer leaves out, so a native
    /// snapshot's answer reads as it did before archives).
    #[must_use]
    pub const fn is_native(&self) -> bool {
        matches!(self, Self::Native)
    }
}

/// A snapshot as the node took it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeSnapshotOnNode {
    /// The volume's engine name.
    pub name: String,
    /// The snapshot's id.
    pub snapshot: String,
    /// Where it is on the node (its file).
    pub location_ref: String,
    /// Its size, as its file's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Whether this call took it (`false`: it was there).
    #[serde(default)]
    pub created: bool,
    /// How it is kept.
    #[serde(default, skip_serializing_if = "NodeSnapshotKind::is_native")]
    pub kind: NodeSnapshotKind,
}

/// What [`VOLUME_REKEY`] and [`VOLUME_REENCRYPT`] are asked for: the encrypted volume, and the key
/// versions of the rotation under way (the node leases both keys by version).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeRotate {
    /// Its engine name.
    pub name: String,
    /// The key version that opens it now.
    pub from_version: u32,
    /// The key version that will.
    pub to_version: u32,
    /// The re-encryption's rate, MiB per second ([`VOLUME_REENCRYPT`] only; 50 by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_mibps: Option<u32>,
}

/// Where a rotation is on the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RotationState {
    /// Under way (a re-encryption): ask again.
    Running,
    /// Finished: only the key of `to_version` opens the volume.
    Done,
}

/// The answer to [`VOLUME_REKEY`] and [`VOLUME_REENCRYPT`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeRotation {
    /// The volume's engine name.
    pub name: String,
    /// The key version it rotates to.
    pub to_version: u32,
    /// Where the rotation is.
    pub state: RotationState,
}

/// The key of [`VolumeFacts`] in a node's `Facts.extra`.
pub const FACT: &str = "volumes";

/// What a node's agent can hold: One claims the `image` driver, encryption and IO
/// limits for its server from these, so decision 6's defaults ask only for what works there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeFacts {
    /// The drivers: `dir`, and `image` where the agent runs the volume helper.
    #[serde(default)]
    pub drivers: Vec<NodeDriver>,
    /// Encrypted `image` volumes (the helper has `cryptsetup`).
    #[serde(default)]
    pub encryption: bool,
    /// IO limits on `image` volumes.
    #[serde(default)]
    pub io_limits: bool,
}

/// The label naming a volume's id on its engine volume.
pub const VOLUME_LABEL: &str = "ever.volume";

/// The name of the default pool: the engine's data root (decision 7).
pub const DEFAULT_POOL: &str = "default";

/// The longest engine volume name the agent takes.
pub const NAME_MAX: usize = 128;

/// Usage at or above this share of the size raises `volume.usage_high` (decision 10).
pub const HIGH_PCT: u64 = 80;
/// Usage at or above this share raises `volume.full`.
pub const FULL_PCT: u64 = 95;

/// How a node volume holds its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeDriver {
    /// A directory (in the default pool, the engine's named volume).
    #[default]
    Dir,
    /// A sparse image file on a loop device (the privileged helper; later).
    Image,
}

/// `volume.create`'s payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeCreate {
    /// The volume's id (`res_…`, or `<id>-<replica>` for a per-replica child).
    pub id: String,
    /// Its engine name, `ever-<id>`.
    pub name: String,
    /// Its driver.
    #[serde(default)]
    pub driver: NodeDriver,
    /// The pool (decision 7); the default pool when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// Its size in MiB: enforced by the `image` driver, advisory for `dir` (decision 6).
    pub size_mib: u32,
    /// What One calls it in the workload that asked for it, echoed back by `observe` so One can
    /// say the workload's volume is held (absent for a bare `volume.create`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<VolumePart>,
    /// Whether it is encrypted (decision 19): an `image` volume with LUKS2, whose key the node
    /// leases from One (`secret.value`, kind `volume_key`) and holds in memory only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub encrypted: bool,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_false(b: &bool) -> bool {
    !*b
}

/// A workload's name for a node volume and the hash of its definition (spec 034 / H13): what
/// `observe` answers back for the workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumePart {
    /// The workload volume's name.
    pub name: String,
    /// The hash of its definition, as One computes it.
    pub hash: String,
}

/// A volume named on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeName {
    /// Its engine name.
    pub name: String,
}

/// A volume as the node holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts the node reports, one key each on the wire"
)]
pub struct VolumeOnNode {
    /// Its engine name.
    pub name: String,
    /// The volume id its label names, when it is One's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Its driver.
    pub driver: NodeDriver,
    /// Its pool.
    pub pool: String,
    /// Where its data is on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mountpoint: Option<String>,
    /// Whether this call created it (`volume.create`).
    #[serde(default)]
    pub created: bool,
    /// Bytes in use, when measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_bytes: Option<u64>,
    /// Files and directories in use, when measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_inodes: Option<u64>,
    /// Whether the measurement stopped at its bound (more entries than it reads).
    #[serde(default)]
    pub partial: bool,
    /// The containers mounting it now, by name.
    #[serde(default)]
    pub mounted_by: Vec<String>,
    /// Whether it is encrypted (decision 19).
    #[serde(default, skip_serializing_if = "is_false")]
    pub encrypted: bool,
    /// An encrypted volume the agent has not opened since it started, for want of its key: One
    /// was not linked, or did not give it (decision 20). The agent opens it as soon as the key
    /// comes; until then nothing starts on it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
}

/// A storage pool of the node (decision 7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    /// Its name (`default` for the engine's data root).
    pub name: String,
    /// Its path on the host.
    pub path: String,
    /// Its filesystem, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_type: Option<String>,
    /// Its size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_bytes: Option<u64>,
    /// Its free space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
    /// Whether it copies files by reference (fast snapshots); `None` until probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reflink: Option<bool>,
    /// Whether it enforces sizes by project quota; `None` until probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_quota: Option<bool>,
    /// The pool a volume without one goes to.
    #[serde(default)]
    pub default: bool,
}

/// How full a volume is (decision 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageLevel {
    /// Below [`HIGH_PCT`].
    Normal,
    /// At or above [`HIGH_PCT`]: `volume.usage_high`.
    High,
    /// At or above [`FULL_PCT`]: `volume.full`.
    Full,
}

impl UsageLevel {
    /// The level of `used` bytes in a volume of `size_mib`.
    #[must_use]
    pub fn of(used: u64, size_mib: u32) -> Self {
        let size = u64::from(size_mib).saturating_mul(1024 * 1024);
        if size == 0 {
            return Self::Normal;
        }
        let pct = used.saturating_mul(100) / size;
        if pct >= FULL_PCT {
            Self::Full
        } else if pct >= HIGH_PCT {
            Self::High
        } else {
            Self::Normal
        }
    }

    /// The event a volume raises when it reaches this level, when it raises one.
    #[must_use]
    pub const fn event(self) -> Option<&'static str> {
        match self {
            Self::Normal => None,
            Self::High => Some("volume.usage_high"),
            Self::Full => Some("volume.full"),
        }
    }
}

/// Whether `name` is an engine volume name the agent takes: `ever-` and the id's characters
/// (`[A-Za-z0-9_-]`), at most [`NAME_MAX`].
#[must_use]
pub fn valid_name(name: &str) -> bool {
    name.len() <= NAME_MAX
        && name.strip_prefix("ever-").is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

/// Host paths a bind volume never reaches, nor anything under them (spec 034 / H13 decision 12):
/// the list One checks at plan (`deploy::mount_paths::BIND_DENY`, kept equal by a test of the node
/// target), checked again by the node on the path with its links resolved.
pub const BIND_DENY: [&str; 11] = [
    "/",
    "/etc",
    "/proc",
    "/sys",
    "/dev",
    "/boot",
    "/run",
    "/var/run",
    "/var/lib/docker",
    "/var/lib/containers",
    "/var/lib/ever-one",
];

/// Why the resolved host path `path` may not be bind-mounted, or `None` when it may. `path` is
/// absolute and normal (no `.`, `..`, empty step or link: the node resolved it); `extra` adds the
/// node's own places (its engine's data root and socket, its state). `/` itself is denied, not
/// everything under it.
#[must_use]
pub fn bind_denied(path: &str, extra: &[&str]) -> Option<String> {
    if !path.starts_with('/') {
        return Some(format!("the host path `{path}` is not an absolute path"));
    }
    let within = |deny: &str| {
        let deny = deny.trim_end_matches('/');
        if deny.is_empty() {
            return path == "/";
        }
        path == deny
            || path
                .strip_prefix(deny)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    BIND_DENY
        .iter()
        .copied()
        .chain(extra.iter().copied())
        .find(|deny| within(deny))
        .map(|deny| {
            if deny.trim_end_matches('/') == path || (deny == "/" && path == "/") {
                format!("the host path `{path}` may not be bind-mounted")
            } else {
                format!("the host path `{path}` is under `{deny}`, which may not be bind-mounted")
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_commands_are_h13s() {
        for name in COMMANDS {
            assert_eq!(crate::command::owner_of(name), Some("H13"), "{name}");
        }
    }

    /// Decision 21's node payloads: the rate is the re-encryption's only, and the answer's state
    /// is one word.
    #[test]
    fn a_rotation_is_asked_by_versions_and_answered_by_state() {
        let ask: VolumeRotate = serde_json::from_value(serde_json::json!({
            "name": "ever-res_v", "from_version": 1, "to_version": 2,
        }))
        .unwrap();
        assert_eq!(
            (ask.from_version, ask.to_version, ask.rate_mibps),
            (1, 2, None)
        );
        assert!(
            serde_json::from_value::<VolumeRotate>(serde_json::json!({
                "name": "ever-res_v", "from_version": 1, "to_version": 2, "key": "k",
            }))
            .is_err(),
            "a key never travels in the command"
        );
        let answer = VolumeRotation {
            name: "ever-res_v".into(),
            to_version: 2,
            state: RotationState::Running,
        };
        assert_eq!(
            serde_json::to_value(&answer).unwrap(),
            serde_json::json!({ "name": "ever-res_v", "to_version": 2, "state": "running" })
        );
    }

    #[test]
    fn usage_levels_follow_decision_10() {
        let mib = 1024 * 1024;
        assert_eq!(UsageLevel::of(0, 100), UsageLevel::Normal);
        assert_eq!(UsageLevel::of(79 * mib, 100), UsageLevel::Normal);
        assert_eq!(UsageLevel::of(80 * mib, 100), UsageLevel::High);
        assert_eq!(UsageLevel::of(95 * mib, 100), UsageLevel::Full);
        assert_eq!(UsageLevel::of(500 * mib, 100), UsageLevel::Full);
        assert_eq!(
            UsageLevel::of(1, 0),
            UsageLevel::Normal,
            "no size, no level"
        );
        assert_eq!(UsageLevel::High.event(), Some("volume.usage_high"));
        assert_eq!(UsageLevel::Full.event(), Some("volume.full"));
        assert_eq!(UsageLevel::Normal.event(), None);
    }

    #[test]
    fn only_ones_names_are_taken() {
        assert!(valid_name("ever-res_01hx") && valid_name("ever-res_1-2"));
        for bad in ["data", "ever-", "ever-../etc", "ever-a b", "ever-a/b", ""] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(!valid_name(&format!("ever-{}", "a".repeat(NAME_MAX))));
    }

    #[test]
    fn payloads_read_as_written() {
        let ask: VolumeCreate = serde_json::from_value(serde_json::json!({
            "id": "res_1", "name": "ever-res_1", "size_mib": 1024
        }))
        .unwrap();
        assert_eq!((ask.driver, ask.pool), (NodeDriver::Dir, None));
        assert!(
            serde_json::from_value::<VolumeCreate>(serde_json::json!({
                "id": "res_1", "name": "ever-res_1", "size_mib": 1, "extra": true
            }))
            .is_err()
        );
    }

    #[test]
    fn bind_paths_are_denied_with_everything_under_them_but_the_root_alone() {
        for path in [
            "/",
            "/etc",
            "/etc/shadow",
            "/var/run/docker.sock",
            "/var/lib/ever-one/x",
        ] {
            assert!(bind_denied(path, &[]).is_some(), "{path}");
        }
        assert!(
            bind_denied("/srv/data", &["/srv"]).is_some(),
            "the node's own"
        );
        assert!(bind_denied("relative", &[]).is_some());
        // Controls: a sibling with a shared prefix, and any path outside the list.
        for path in ["/srv/data", "/etcetera", "/var/lib/dockerish", "/home/me"] {
            assert_eq!(bind_denied(path, &[]), None, "{path}");
        }
        assert!(bind_denied("/etc/x", &[]).unwrap().contains("under `/etc`"));
    }
}
