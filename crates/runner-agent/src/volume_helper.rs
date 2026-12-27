//! The volume helper (spec 034 / H13 decisions 6, 8 and 24; plan §3 `helper` and
//! `drivers::image`): the privileged steps of the `image` driver, one operation per run.
//!
//! An `image` volume is a sparse file `<pool>/ever-<id>.img` of the requested size with ext4
//! inside, attached to a loop device and mounted at `/var/lib/ever-one/volumes/<id>` with
//! `discard`. Making the file, the filesystem, the loop device and the mount need privileges the
//! long-running agent does not hold, so they run here: in a one-shot privileged container of the
//! agent's own image (`ever-node volume-helper '<op as JSON>'`, one answer as JSON on stdout), or
//! in-process in the binary packaging. Each operation is idempotent: run again, it finds what the
//! last run left and finishes it. None of them ever formats a file that is already there, so a
//! volume's data is never wiped by a retry; only [`HelperOp::Delete`] removes it.
//!
//! An encrypted image (decision 19) has LUKS2 on its loop device and the filesystem
//! on the opened mapping `/dev/mapper/ever-<id>`, which is what is mounted and what IO limits
//! throttle. Its keys reach `cryptsetup` only as files on a tmpfs, removed after the step; the
//! container gets them on its standard input.
//!
//! The host is reached through [`Host`], so the operations are tested against a fake host on any
//! platform; [`SystemHost`] runs the real tools (`losetup`, `cryptsetup`, `mkfs.ext4`, `mount`,
//! `umount`, `resize2fs`) on Linux.

use serde::{Deserialize, Serialize};

/// Where `image` volumes are mounted on the host, one directory per volume id.
pub const VOLUMES_DIR: &str = "/var/lib/ever-one/volumes";

const MIB: u64 = 1024 * 1024;

/// One operation of the helper. The paths are the host's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum HelperOp {
    /// Makes the image (sparse, ext4) unless it is there, then opens it.
    Create {
        /// The image file (`<pool>/ever-<id>.img`).
        image: String,
        /// Where it is mounted.
        mountpoint: String,
        /// Its size, in MiB.
        size_mib: u64,
        /// Whether it is encrypted (decision 19): LUKS2 under the filesystem, formatted
        /// with [`Keys::current`]. An image already there must be what this says.
        #[serde(default, skip_serializing_if = "is_false")]
        encrypted: bool,
    },
    /// Attaches the image to a loop device and mounts it, unless it is already.
    Open {
        /// The image file.
        image: String,
        /// Where it is mounted.
        mountpoint: String,
    },
    /// Unmounts the image and detaches its loop device, if it is mounted or attached.
    Close {
        /// The image file.
        image: String,
        /// Where it is mounted.
        mountpoint: String,
    },
    /// Grows the image online to `size_mib` (decision 24: never shrinks), opening it first.
    Grow {
        /// The image file.
        image: String,
        /// Where it is mounted.
        mountpoint: String,
        /// The new size, in MiB.
        size_mib: u64,
    },
    /// Closes the image and removes it with its mount point: the volume's data is gone.
    Delete {
        /// The image file.
        image: String,
        /// Where it is mounted.
        mountpoint: String,
    },
    /// Replaces the encrypted image's key slot online (decision 21): the next key added, the
    /// current one removed. Both keys come in [`Keys`], never in the operation.
    Rekey {
        /// The image file.
        image: String,
        /// Where it is mounted.
        mountpoint: String,
    },
    /// Re-encrypts the image's master key online, then replaces its key slot as [`Self::Rekey`]
    /// does. The caller throttles it (the container's IO limits).
    Reencrypt {
        /// The image file.
        image: String,
        /// Where it is mounted.
        mountpoint: String,
    },
    /// Copies the image by reference (decision 25's `native` snapshot, a reflink) to
    /// `<pool>/.snapshots/<image's name>/<snapshot>.img`, its filesystem frozen for the moment
    /// the copy takes while it is mounted; a snapshot already there is answered as it is. An
    /// encrypted image's copy stays encrypted under its key. A pool that cannot copy by reference
    /// refuses ([`NO_REFLINK`]).
    Snapshot {
        /// The image file.
        image: String,
        /// Where it is mounted.
        mountpoint: String,
        /// The snapshot's id (`snap_…`).
        snapshot: String,
    },
    /// Replaces the image with its snapshot `snapshot` (decision 26, into the same volume): the
    /// image closed (its consumers stopped first), the snapshot copied by reference over it
    /// through a `.restoring` file renamed when whole. The caller opens it again. An encrypted
    /// snapshot is the image's header and data as they were: it opens with the key it was taken
    /// under.
    Restore {
        /// The image file.
        image: String,
        /// Where it is mounted.
        mountpoint: String,
        /// The snapshot's id (`snap_…`).
        snapshot: String,
    },
    /// Removes the snapshot `snapshot` of the image, a copy or an archive; one already gone is
    /// fine.
    DeleteSnapshot {
        /// The image file.
        image: String,
        /// Where it is mounted.
        mountpoint: String,
        /// The snapshot's id (`snap_…`).
        snapshot: String,
    },
    /// Archives the directory `source` to `<pool>/.snapshots/<name>/<snapshot>.tar.zst`
    /// (decision 25's `archive` snapshot: a `dir` volume's data, or the mount point
    /// of an open `image` volume whose pool cannot copy by reference), encrypted under the
    /// volume's current key when one is given; one already there is answered as it is.
    Archive {
        /// The pool its snapshots are kept in.
        pool: String,
        /// The volume's engine name (`ever-<id>`).
        name: String,
        /// What is archived.
        source: String,
        /// `source` must be a mount point (an `image` volume's): the empty directory under it is
        /// never archived for the volume.
        #[serde(default, skip_serializing_if = "is_false")]
        mounted: bool,
        /// The snapshot's id (`snap_…`).
        snapshot: String,
    },
    /// Removes the archive `snapshot` of the volume `name` (a `dir` volume's); one already gone is
    /// fine.
    DeleteArchive {
        /// The pool its snapshots are kept in.
        pool: String,
        /// The volume's engine name (`ever-<id>`).
        name: String,
        /// The snapshot's id (`snap_…`).
        snapshot: String,
    },
    /// Replaces the tree at `into` with the archive `snapshot` of the volume `name` (decision 26,
    /// into the same volume): everything there removed, then the archive unpacked and
    /// checked against its manifest, an encrypted one opened with the volume's current key. Its
    /// consumers are stopped first; a restore that stopped half-way is run again.
    RestoreArchive {
        /// The pool its snapshots are kept in.
        pool: String,
        /// The volume's engine name (`ever-<id>`).
        name: String,
        /// The volume's tree.
        into: String,
        /// `into` must be a mount point (an `image` volume's, open): the empty directory under it
        /// is never the volume.
        #[serde(default, skip_serializing_if = "is_false")]
        mounted: bool,
        /// The snapshot's id (`snap_…`).
        snapshot: String,
    },
    /// Empties the tree at `into`, the volume `name`'s (decision 27, `volumes.reset`):
    /// everything in it removed, `into` itself kept. Its consumers are stopped first; a wipe that
    /// stopped half-way is run again.
    Wipe {
        /// The pool the volume's snapshots are kept in (the helper's container binds it).
        pool: String,
        /// The volume's engine name (`ever-<id>`).
        name: String,
        /// The volume's tree.
        into: String,
        /// `into` must be a mount point (an `image` volume's, open): the empty directory under it
        /// is never the volume.
        #[serde(default, skip_serializing_if = "is_false")]
        mounted: bool,
    },
}

/// What the helper says when the pool cannot copy files by reference, so a `native` snapshot
/// cannot be taken there (decision 25: an archive instead).
pub const NO_REFLINK: &str = "does not copy files by reference";

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_false(b: &bool) -> bool {
    !*b
}

/// The keys an operation on an encrypted image needs, held in memory and handed to
/// `cryptsetup` through files on a tmpfs that are removed after the step. In a container they
/// come on its standard input (`--keys-stdin`, one line of JSON), never in its command line.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Keys {
    /// The key that opens the image now.
    pub current: Option<String>,
    /// A rotation's next key.
    pub next: Option<String>,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keys")
            .field("current", &self.current.as_ref().map(|_| "<redacted>"))
            .field("next", &self.next.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Keys {
    /// Whether there is no key at all.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.current.is_none() && self.next.is_none()
    }

    /// The keys as one line of JSON, for the helper container's standard input.
    #[must_use]
    pub fn to_line(&self) -> String {
        serde_json::json!({ "current": self.current, "next": self.next }).to_string()
    }

    /// The keys from what [`Keys::to_line`] wrote.
    ///
    /// # Errors
    /// The line is not that JSON (the message never repeats the line).
    pub fn from_line(line: &str) -> Result<Self, String> {
        serde_json::from_str(line.trim())
            .map_err(|_| "the keys on standard input are not the helper's JSON".to_owned())
    }
}

/// What the helper says when an encrypted image is to be opened without its key: the agent then
/// holds the volume `locked` until One gives it the key.
pub const NEEDS_KEY: &str = "its key is needed to open it";

/// Whether the helper's error `why` is [`NEEDS_KEY`].
#[must_use]
pub fn needs_key(why: &str) -> bool {
    why.contains(NEEDS_KEY)
}

/// How a key slot derives its key from the key file. The keys are 512 random bits (never a
/// person's passphrase), so a costly derivation would add nothing but memory and time at every
/// open: PBKDF2 at its fewest iterations.
const PBKDF: [&str; 4] = ["--pbkdf", "pbkdf2", "--pbkdf-force-iterations", "1000"];

impl HelperOp {
    /// The operation's name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Create { .. } => "create",
            Self::Open { .. } => "open",
            Self::Close { .. } => "close",
            Self::Grow { .. } => "grow",
            Self::Delete { .. } => "delete",
            Self::Rekey { .. } => "rekey",
            Self::Reencrypt { .. } => "reencrypt",
            Self::Snapshot { .. } => "snapshot",
            Self::Restore { .. } => "restore",
            Self::DeleteSnapshot { .. } => "delete_snapshot",
            Self::Archive { .. } => "archive",
            Self::DeleteArchive { .. } => "delete_archive",
            Self::RestoreArchive { .. } => "restore_archive",
            Self::Wipe { .. } => "wipe",
        }
    }

    /// The image file and the mount point it names; for an archive, its pool and what it reads.
    #[must_use]
    pub fn paths(&self) -> (&str, &str) {
        match self {
            Self::Create {
                image, mountpoint, ..
            }
            | Self::Open { image, mountpoint }
            | Self::Close { image, mountpoint }
            | Self::Grow {
                image, mountpoint, ..
            }
            | Self::Delete { image, mountpoint }
            | Self::Rekey { image, mountpoint }
            | Self::Reencrypt { image, mountpoint }
            | Self::Snapshot {
                image, mountpoint, ..
            }
            | Self::Restore {
                image, mountpoint, ..
            }
            | Self::DeleteSnapshot {
                image, mountpoint, ..
            } => (image, mountpoint),
            Self::Archive { pool, source, .. } => (pool, source),
            Self::RestoreArchive { pool, into, .. } | Self::Wipe { pool, into, .. } => (pool, into),
            Self::DeleteArchive { pool, .. } => (pool, pool),
        }
    }

    /// The directory the operation writes in, which its container binds: the image's pool.
    ///
    /// # Errors
    /// An image path without a parent directory.
    pub fn pool(&self) -> Result<&str, String> {
        match self {
            Self::Archive { pool, .. }
            | Self::DeleteArchive { pool, .. }
            | Self::RestoreArchive { pool, .. }
            | Self::Wipe { pool, .. } => Ok(pool),
            _ => {
                let (image, _) = self.paths();
                std::path::Path::new(image)
                    .parent()
                    .and_then(|p| p.to_str())
                    .filter(|p| p.len() > 1)
                    .ok_or_else(|| format!("the image `{image}` has no pool directory"))
            }
        }
    }
}

/// What the helper says after an operation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperAnswer {
    /// The device that is mounted: the image's loop device, or the mapping of an encrypted one;
    /// none once closed or deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The loop device under an encrypted image's mapping (what its re-encryption reads and
    /// writes, so what throttles it); none for an unencrypted one, whose `device` it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_device: Option<String>,
    /// Where it is mounted; none once closed or deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mountpoint: Option<String>,
    /// The image file's size, in MiB (0 once deleted); a snapshot's, for a snapshot.
    pub size_mib: u64,
    /// The snapshot's file ([`HelperOp::Snapshot`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// Whether this run made the image.
    #[serde(default)]
    pub created: bool,
}

/// What the helper does on the host. [`SystemHost`] is the real one.
pub trait Host {
    /// Runs `program` with `args`; its standard output, or what went wrong.
    ///
    /// # Errors
    /// The program could not run, or it exited with a failure (its standard error).
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String>;

    /// The size of the file at `path`, if there is one.
    fn size(&self, path: &str) -> Option<u64>;

    /// Whether the file at `path` starts with a LUKS header.
    fn is_luks(&self, path: &str) -> bool;

    /// Makes the file at `path` `bytes` long: a new file is sparse, a longer one grows sparse.
    ///
    /// # Errors
    /// The file could not be made or resized.
    fn set_len(&self, path: &str, bytes: u64) -> Result<(), String>;

    /// The mount table, as `/proc/mounts` prints it.
    fn mounts(&self) -> String;

    /// Makes the directory `path` and its parents.
    ///
    /// # Errors
    /// It could not be made.
    fn mkdir(&self, path: &str) -> Result<(), String>;

    /// Removes the file at `path`; nothing there is fine.
    ///
    /// # Errors
    /// It is there and could not be removed.
    fn remove_file(&self, path: &str) -> Result<(), String>;

    /// Removes the empty directory `path`; nothing there is fine.
    ///
    /// # Errors
    /// It is there and could not be removed.
    fn remove_dir(&self, path: &str) -> Result<(), String>;

    /// The files in the directory `dir`, by path; none when it is not there.
    fn files_in(&self, dir: &str) -> Vec<String>;

    /// Archives the directory `source` to the new file `to` ([`crate::volume_archive`]),
    /// encrypted under `key` when there is one: the archive's size.
    ///
    /// # Errors
    /// `source` is not a directory or not readable; `to` could not be written (what was written
    /// is then not an archive).
    fn archive(&self, source: &str, to: &str, key: Option<&str>) -> Result<u64, String>;

    /// Replaces the tree in the directory `into` with the archive `from`
    /// ([`crate::volume_archive::unpack`]), opened with `key` when it is encrypted: everything in
    /// `into` removed first.
    ///
    /// # Errors
    /// `into` is not a directory; a wrong key; a broken or tampered archive (what was written is
    /// then not the volume, and a rerun starts again); a failing disk.
    fn unarchive(&self, from: &str, into: &str, key: Option<&str>) -> Result<(), String>;

    /// Removes everything in the directory `into` ([`crate::volume_archive::empty`]), which
    /// stays.
    ///
    /// # Errors
    /// `into` is not a directory; an entry could not be removed.
    fn wipe(&self, into: &str) -> Result<(), String>;

    /// Whether `key` opens the encrypted archive `file`.
    fn archive_opens(&self, file: &str, key: &str) -> bool;

    /// Writes the encrypted archive `from`, opened with `keys.0`, to the new file `to` encrypted
    /// under `keys.1` ([`crate::volume_archive::rekey`]).
    ///
    /// # Errors
    /// `keys.0` does not open it; a broken archive; `to` could not be written.
    fn rekey_archive(&self, from: &str, to: &str, keys: (&str, &str)) -> Result<(), String>;

    /// Writes `keys` to files on a tmpfs (refusing any other place), for `cryptsetup`'s
    /// `--key-file`: their paths, `current` then `next`, in a directory of their own. The
    /// directory goes with [`Host::forget_keys`].
    ///
    /// # Errors
    /// No tmpfs, or the files could not be written.
    fn write_keys(&self, keys: &Keys) -> Result<KeyFiles, String>;

    /// Removes the key files of `files`.
    fn forget_keys(&self, files: &KeyFiles);

    /// Freezes (`freeze`) or thaws the filesystem mounted at `mountpoint`, as the host mounts
    /// it, with `fsfreeze`'s long options (which every `fsfreeze` has).
    ///
    /// # Errors
    /// Nothing is mounted there as the helper reaches it, `fsfreeze` is missing, or it failed.
    fn freeze(&self, mountpoint: &str, freeze: bool) -> Result<(), String> {
        let flag = if freeze { "--freeze" } else { "--unfreeze" };
        self.run("fsfreeze", &[flag, mountpoint]).map(|_| ())
    }
}

/// Where [`Host::write_keys`] put the keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyFiles {
    /// Their directory.
    pub dir: String,
    /// The current key's file.
    pub current: Option<String>,
    /// The next key's file.
    pub next: Option<String>,
}

/// The host the helper runs on: its tools, files and mount table.
///
/// In a container ([`SystemHost::through_host_namespace`]) the mounts are made where
/// the host sees them: `mount`, `umount` and the mount point's directory run in the host's mount
/// namespace (`nsenter -t 1 -m`, the container sharing the host's processes), and the mount table
/// read is PID 1's. Nothing then depends on mount propagation, which a host may not offer. The
/// loop device and the filesystem are made in the container (the devices are the host's).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemHost {
    host_namespace: bool,
}

/// The programs that act on mounts, run in the host's mount namespace from a container. That
/// includes `resize2fs`: it grows a mounted filesystem online through its mount, and in the
/// container's own namespace it sees no mount, takes the device for unmounted and fails to open it
/// exclusively ("Device or resource busy"), as CI's `node-sandbox` step found.
///
/// Not `fsfreeze`: the host may have none (CI's engine host has none), and the helper's own
/// reaches the host's mount through PID 1's root ([`Host::freeze`]).
const IN_HOST_NAMESPACE: [&str; 5] = ["mount", "umount", "mkdir", "rmdir", "resize2fs"];

/// Whether `path` is the root of a mount: its device is not its parent's. A path that does not
/// reach the mount is then never frozen, which would freeze the filesystem under it instead.
#[cfg(unix)]
fn is_mount_root(path: &str) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let path = std::path::Path::new(path);
    match (
        std::fs::metadata(path),
        path.parent().map(std::fs::metadata),
    ) {
        (Ok(it), Some(Ok(parent))) => it.dev() != parent.dev(),
        _ => false,
    }
}

/// No mounts to freeze off Unix.
#[cfg(not(unix))]
const fn is_mount_root(_path: &str) -> bool {
    false
}

impl SystemHost {
    /// The host this process runs on directly (the binary packaging).
    #[must_use]
    pub const fn here() -> Self {
        Self {
            host_namespace: false,
        }
    }

    /// The host of the container this process runs in, reached through its mount namespace
    /// (`--privileged --pid=host`).
    #[must_use]
    pub const fn through_host_namespace() -> Self {
        Self {
            host_namespace: true,
        }
    }
}

impl Host for SystemHost {
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let mut command = if self.host_namespace && IN_HOST_NAMESPACE.contains(&program) {
            let mut c = std::process::Command::new("nsenter");
            c.args(["-t", "1", "-m", "--", program]);
            c
        } else {
            std::process::Command::new(program)
        };
        if program == "cryptsetup" {
            // Its lock directory (bound from the host in a container, so helpers serialize).
            let _ = std::fs::create_dir_all("/run/cryptsetup");
            if self.host_namespace {
                // No udev in the container: the device-mapper library makes the device nodes
                // itself, in the host's `/dev` it binds.
                command.env("DM_DISABLE_UDEV", "1");
            }
        }
        let out = command.args(args).output().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("`{program}` is not installed where the volume helper runs ({e})")
            } else {
                format!("`{program}` could not run: {e}")
            }
        })?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else if self.host_namespace
            && IN_HOST_NAMESPACE.contains(&program)
            && out.status.code() == Some(127)
        {
            // `nsenter` found no such program in the host's mount namespace.
            Err(format!(
                "the host has no `{program}`, which the volume helper runs in its mount namespace: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        } else {
            Err(format!(
                "`{program} {}` failed ({}): {}",
                args.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    fn size(&self, path: &str) -> Option<u64> {
        std::fs::metadata(path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|m| m.len())
    }

    fn is_luks(&self, path: &str) -> bool {
        use std::io::Read as _;
        let mut head = [0_u8; 6];
        std::fs::File::open(path)
            .and_then(|mut f| f.read_exact(&mut head))
            .is_ok()
            && head == *b"LUKS\xba\xbe"
    }

    fn set_len(&self, path: &str, bytes: u64) -> Result<(), String> {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .and_then(|f| f.set_len(bytes))
            .map_err(|e| format!("`{path}`: {e}"))
    }

    fn freeze(&self, mountpoint: &str, freeze: bool) -> Result<(), String> {
        // From a container the mount is the host's: PID 1's root resolves in the host's mount
        // namespace, so the helper's own `fsfreeze` freezes it there (spec 034 §8: the privileged
        // steps run in the helper).
        let at = if self.host_namespace {
            format!("/proc/1/root{mountpoint}")
        } else {
            mountpoint.to_owned()
        };
        if !is_mount_root(&at) {
            return Err(format!(
                "nothing is mounted at `{mountpoint}` where the volume helper reaches it, so its \
                 filesystem is not frozen"
            ));
        }
        let flag = if freeze { "--freeze" } else { "--unfreeze" };
        self.run("fsfreeze", &[flag, &at]).map(|_| ())
    }

    fn mounts(&self) -> String {
        let table = if self.host_namespace {
            "/proc/1/mounts"
        } else {
            "/proc/mounts"
        };
        std::fs::read_to_string(table).unwrap_or_default()
    }

    fn mkdir(&self, path: &str) -> Result<(), String> {
        if self.host_namespace {
            return self.run("mkdir", &["-p", path]).map(|_| ());
        }
        std::fs::create_dir_all(path).map_err(|e| format!("`{path}`: {e}"))
    }

    fn remove_file(&self, path: &str) -> Result<(), String> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("`{path}`: {e}")),
            _ => Ok(()),
        }
    }

    fn write_keys(&self, keys: &Keys) -> Result<KeyFiles, String> {
        // This process's own mount table: the key files are in its namespace, on a tmpfs.
        let table = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        let dir = std::path::PathBuf::from(format!(
            "/dev/shm/ever-helper-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let mut files = KeyFiles {
            dir: dir.to_string_lossy().into_owned(),
            ..KeyFiles::default()
        };
        for (name, key, slot) in [
            ("current", keys.current.as_ref(), &mut files.current),
            ("next", keys.next.as_ref(), &mut files.next),
        ] {
            if let Some(key) = key {
                let path = crate::desired::write_secret_file(&dir, &table, name, key.as_bytes())?;
                *slot = Some(path.to_string_lossy().into_owned());
            }
        }
        Ok(files)
    }

    fn forget_keys(&self, files: &KeyFiles) {
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    fn archive(&self, source: &str, to: &str, key: Option<&str>) -> Result<u64, String> {
        // In a container, the host's tree as its first process sees it, so the mounts made in
        // the host's namespace are there whatever the container's propagation.
        let from = if self.host_namespace {
            format!("/proc/1/root{source}")
        } else {
            source.to_owned()
        };
        let file = std::fs::File::create(to).map_err(|e| format!("`{to}`: {e}"))?;
        let (_, out) = crate::volume_archive::pack(
            std::path::Path::new(&from),
            key,
            std::io::BufWriter::new(file),
        )
        .map_err(|e| format!("the archive of `{source}`: {e}"))?;
        let file = out
            .into_inner()
            .map_err(|e| format!("`{to}`: {}", e.error()))?;
        file.sync_all().map_err(|e| format!("`{to}`: {e}"))?;
        Ok(file.metadata().map_or(0, |m| m.len()))
    }

    fn unarchive(&self, from: &str, into: &str, key: Option<&str>) -> Result<(), String> {
        // As for `archive`: the host's tree, mounts included.
        let tree = if self.host_namespace {
            format!("/proc/1/root{into}")
        } else {
            into.to_owned()
        };
        let tree = std::path::Path::new(&tree);
        let file = std::fs::File::open(from).map_err(|e| format!("`{from}`: {e}"))?;
        crate::volume_archive::empty(tree).map_err(|e| format!("emptying `{into}`: {e}"))?;
        crate::volume_archive::unpack(std::io::BufReader::new(file), key, tree)
            .map_err(|e| format!("restoring `{into}` from `{from}`: {e}"))?;
        // What was written is on the disk before the restore says it is done.
        #[cfg(target_os = "linux")]
        {
            let dir = std::fs::File::open(tree).map_err(|e| format!("`{into}`: {e}"))?;
            nix::unistd::syncfs(&dir).map_err(|e| format!("syncing `{into}`: {e}"))?;
        }
        Ok(())
    }

    fn wipe(&self, into: &str) -> Result<(), String> {
        // As for `archive`: the host's tree, mounts included.
        let tree = if self.host_namespace {
            format!("/proc/1/root{into}")
        } else {
            into.to_owned()
        };
        let tree = std::path::Path::new(&tree);
        crate::volume_archive::empty(tree).map_err(|e| format!("emptying `{into}`: {e}"))?;
        // Gone from the disk before the wipe says it is done.
        #[cfg(target_os = "linux")]
        {
            let dir = std::fs::File::open(tree).map_err(|e| format!("`{into}`: {e}"))?;
            nix::unistd::syncfs(&dir).map_err(|e| format!("syncing `{into}`: {e}"))?;
        }
        Ok(())
    }

    fn archive_opens(&self, file: &str, key: &str) -> bool {
        std::fs::File::open(file)
            .is_ok_and(|f| crate::volume_archive::opens(std::io::BufReader::new(f), key))
    }

    fn rekey_archive(&self, from: &str, to: &str, keys: (&str, &str)) -> Result<(), String> {
        let input = std::fs::File::open(from).map_err(|e| format!("`{from}`: {e}"))?;
        let output = std::fs::File::create(to).map_err(|e| format!("`{to}`: {e}"))?;
        let out = crate::volume_archive::rekey(
            std::io::BufReader::new(input),
            keys.0,
            keys.1,
            std::io::BufWriter::new(output),
        )
        .map_err(|e| format!("rekeying `{from}`: {e}"))?;
        let file = out
            .into_inner()
            .map_err(|e| format!("`{to}`: {}", e.error()))?;
        file.sync_all().map_err(|e| format!("`{to}`: {e}"))
    }

    fn files_in(&self, dir: &str) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                    .filter_map(|e| e.path().to_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn remove_dir(&self, path: &str) -> Result<(), String> {
        if self.host_namespace {
            // Gone already is fine; `rmdir` says so in its own words.
            return match self.run("rmdir", &[path]) {
                Err(e) if !e.contains("No such file") => Err(e),
                _ => Ok(()),
            };
        }
        match std::fs::remove_dir(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("`{path}`: {e}")),
            _ => Ok(()),
        }
    }
}

/// Why `path` is not a path the helper acts on: not absolute, a `..` or `.` step, or a character
/// a tool's arguments or the mount table could misread.
fn path_problem(what: &str, path: &str) -> Option<String> {
    if !path.starts_with('/') || path.len() < 2 {
        return Some(format!("the {what} `{path}` is not an absolute path"));
    }
    if path.split('/').any(|s| s == ".." || s == ".") {
        return Some(format!("the {what} `{path}` has a `.` or `..` step"));
    }
    if path
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return Some(format!(
            "the {what} `{path}` has a space, a backslash or a control character"
        ));
    }
    None
}

/// Runs `op` on `host`, without keys.
///
/// # Errors
/// What a person reads: a path or size the helper refuses, a shrink, or the step that failed.
pub fn run(host: &dyn Host, op: &HelperOp) -> Result<HelperAnswer, String> {
    run_with(host, op, &Keys::default())
}

/// Runs `op` on `host` with `keys` (an encrypted image's).
///
/// # Errors
/// See [`run`]; an operation on an encrypted image without the keys it needs ([`NEEDS_KEY`] to
/// open one).
pub fn run_with(host: &dyn Host, op: &HelperOp, keys: &Keys) -> Result<HelperAnswer, String> {
    if let Some(answer) = on_a_tree(host, op, keys) {
        return answer;
    }
    let (image, mountpoint) = op.paths();
    if let Some(why) =
        path_problem("image", image).or_else(|| path_problem("mount point", mountpoint))
    {
        return Err(why);
    }
    if !std::path::Path::new(image)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("img"))
    {
        return Err(format!("the image `{image}` is not an `.img` file"));
    }
    mapper_name(image)?;
    match op {
        HelperOp::Create {
            size_mib,
            encrypted,
            ..
        } => create(host, image, mountpoint, *size_mib, *encrypted, keys),
        HelperOp::Open { .. } => open(host, image, mountpoint, false, keys).map(|(_, a)| a),
        HelperOp::Close { .. } => {
            close(host, image, mountpoint)?;
            Ok(HelperAnswer {
                size_mib: host.size(image).unwrap_or(0) / MIB,
                ..HelperAnswer::default()
            })
        }
        HelperOp::Grow { size_mib, .. } => grow(host, image, mountpoint, *size_mib, keys),
        HelperOp::Delete { .. } => {
            close(host, image, mountpoint)?;
            if host.is_luks(image) {
                // The key slots wiped first: what is left of the file on the disk stays unreadable.
                host.run("cryptsetup", &["luksErase", "-q", image])?;
            }
            host.remove_file(image)?;
            host.remove_dir(mountpoint)?;
            Ok(HelperAnswer::default())
        }
        HelperOp::Snapshot { snapshot: id, .. } => snapshot(host, image, mountpoint, id),
        HelperOp::Restore { snapshot: id, .. } => restore(host, image, mountpoint, id),
        HelperOp::DeleteSnapshot { snapshot: id, .. } => {
            let at = snapshot_path(image, id)?;
            let archived = snapshot_file(op.pool()?, &mapper_name(image)?, id, ARCHIVE)?;
            for file in [&at, &archived] {
                host.remove_file(&format!("{file}.partial"))?;
                host.remove_file(file)?;
            }
            Ok(HelperAnswer::default())
        }
        HelperOp::Archive { .. }
        | HelperOp::DeleteArchive { .. }
        | HelperOp::RestoreArchive { .. }
        | HelperOp::Wipe { .. } => Err(format!("`{}` is not an image's operation", op.name())),
        HelperOp::Rekey { .. } => with_keys(host, image, keys, |files| {
            rekey(host, &header_device(host, image)?, files)?;
            rekey_snapshots(host, image, files, keys)
        }),
        HelperOp::Reencrypt { .. } => with_keys(host, image, keys, |files| {
            // `cryptsetup` re-encrypts a block device, not a file: the image's loop device,
            // attached for the step unless it is already, and detached again if it was not.
            let attached = device_of(host, image)?;
            let device = match &attached {
                Some(device) => device.clone(),
                None => attach(host, image)?,
            };
            // Online while the image is open: the mapping is named, so the data stays readable.
            let name = mapper_name(image)?;
            let online = active(host, &name).is_some();
            let done = reencrypt(host, &device, online.then_some(name.as_str()), files);
            if attached.is_none() {
                let _ = host.run("losetup", &["-d", &device]);
            }
            done?;
            rekey_snapshots(host, image, files, keys)
        }),
    }
}

/// The operations on a volume's tree and its archives rather than on an image; `None` for an
/// image's.
fn on_a_tree(host: &dyn Host, op: &HelperOp, keys: &Keys) -> Option<Result<HelperAnswer, String>> {
    Some(match op {
        HelperOp::Archive {
            pool,
            name,
            source,
            mounted,
            snapshot: id,
        } => archive(host, pool, name, source, *mounted, id, keys),
        HelperOp::DeleteArchive {
            pool,
            name,
            snapshot: id,
        } => snapshot_file(pool, name, id, ARCHIVE).and_then(|at| {
            host.remove_file(&format!("{at}.partial"))?;
            host.remove_file(&at)?;
            Ok(HelperAnswer::default())
        }),
        HelperOp::RestoreArchive {
            pool,
            name,
            into,
            mounted,
            snapshot: id,
        } => restore_archive(host, pool, name, into, *mounted, id, keys),
        HelperOp::Wipe {
            pool,
            name,
            into,
            mounted,
        } => wipe(host, pool, name, into, *mounted),
        _ => return None,
    })
}

/// A native snapshot's file extension.
const NATIVE: &str = "img";

/// An archive's.
const ARCHIVE: &str = "tar.zst";

/// Where the snapshot `id` of `image` is kept: `<pool>/.snapshots/<image's name>/<id>.img`.
fn snapshot_path(image: &str, id: &str) -> Result<String, String> {
    let pool = std::path::Path::new(image)
        .parent()
        .and_then(|p| p.to_str())
        .filter(|p| p.len() > 1)
        .ok_or_else(|| format!("the image `{image}` has no pool directory"))?;
    snapshot_file(pool, &mapper_name(image)?, id, NATIVE)
}

/// Where the snapshot `id` of the volume `name` is kept in `pool`, as a file of extension `ext`:
/// `<pool>/.snapshots/<name>/<id>.<ext>`.
fn snapshot_file(pool: &str, name: &str, id: &str, ext: &str) -> Result<String, String> {
    if let Some(why) = path_problem("pool", pool) {
        return Err(why);
    }
    let named = name.strip_prefix("ever-").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 80
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    });
    if !named {
        return Err(format!(
            "`{name}` is not a volume's engine name (`ever-<id>`)"
        ));
    }
    let well_formed = id.strip_prefix("snap_").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 60
            && rest
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    });
    if !well_formed {
        return Err(format!(
            "`{id}` is not a snapshot id (`snap_` and lowercase letters or digits)"
        ));
    }
    Ok(format!("{pool}/.snapshots/{name}/{id}.{ext}"))
}

/// An `archive` snapshot (decision 25): the tree at `source` packed to a `.partial`
/// file, renamed when whole, so an archive that is there is complete. Encrypted under the
/// volume's current key when `keys` has one. Consistent per file as far as the volume's writers
/// let it be: no freeze holds a whole tree still for as long as a copy of every file takes.
fn archive(
    host: &dyn Host,
    pool: &str,
    name: &str,
    source: &str,
    mounted: bool,
    id: &str,
    keys: &Keys,
) -> Result<HelperAnswer, String> {
    if let Some(why) = path_problem("archived directory", source) {
        return Err(why);
    }
    let at = snapshot_file(pool, name, id, ARCHIVE)?;
    let answer = |bytes: u64, created: bool| HelperAnswer {
        size_mib: bytes / MIB,
        snapshot: Some(at.clone()),
        created,
        ..HelperAnswer::default()
    };
    if let Some(bytes) = host.size(&at) {
        return Ok(answer(bytes, false));
    }
    if mounted && mounted_at(host, source).is_none() {
        return Err(format!(
            "`{source}` is not mounted: the volume `{name}` is archived only while it is open"
        ));
    }
    let dir = at.rsplit_once('/').map(|(d, _)| d).unwrap_or_default();
    host.mkdir(dir)?;
    let partial = format!("{at}.partial");
    host.remove_file(&partial)?;
    if let Err(why) = host.archive(source, &partial, keys.current.as_deref()) {
        let _ = host.remove_file(&partial);
        return Err(why);
    }
    host.run("mv", &["-f", &partial, &at])?;
    Ok(answer(host.size(&at).unwrap_or(0), true))
}

/// The tree at `into` replaced by the archive `id` of the volume `name` (decision 26),
/// opened with the volume's current key when it is encrypted. Everything there is removed first:
/// a restore that stopped half-way leaves a volume that is neither, and running it again starts
/// over (One takes a snapshot before a restore, decision 25).
fn restore_archive(
    host: &dyn Host,
    pool: &str,
    name: &str,
    into: &str,
    mounted: bool,
    id: &str,
    keys: &Keys,
) -> Result<HelperAnswer, String> {
    if let Some(why) = path_problem("restored directory", into) {
        return Err(why);
    }
    let at = snapshot_file(pool, name, id, ARCHIVE)?;
    let Some(bytes) = host.size(&at) else {
        return Err(format!("the volume `{name}` has no archive `{id}`"));
    };
    if mounted && mounted_at(host, into).is_none() {
        return Err(format!(
            "`{into}` is not mounted: the volume `{name}` is restored only while it is open"
        ));
    }
    host.unarchive(&at, into, keys.current.as_deref())?;
    Ok(HelperAnswer {
        size_mib: bytes / MIB,
        snapshot: Some(at),
        ..HelperAnswer::default()
    })
}

/// The tree at `into`, the volume `name`'s, emptied (decision 27, `volumes.reset`):
/// everything in it removed, `into` itself kept. `pool` and `name` are checked as for its
/// snapshots, and a mount point that is not mounted (an `image` volume closed) is refused, so the
/// empty directory under it is never taken for the volume.
fn wipe(
    host: &dyn Host,
    pool: &str,
    name: &str,
    into: &str,
    mounted: bool,
) -> Result<HelperAnswer, String> {
    if let Some(why) = path_problem("wiped directory", into) {
        return Err(why);
    }
    // The same checks as a snapshot's place: a pool, and a volume's engine name.
    snapshot_file(pool, name, "snap_wipe", ARCHIVE)?;
    if mounted && mounted_at(host, into).is_none() {
        return Err(format!(
            "`{into}` is not mounted: the volume `{name}` is wiped only while it is open"
        ));
    }
    host.wipe(into)?;
    Ok(HelperAnswer::default())
}

/// A `native` snapshot of `image` (decision 25): a copy by reference, taken with the filesystem
/// frozen while it is mounted, so it is what a power cut would leave (`crash` consistency). The
/// copy goes to a `.partial` file first and is renamed when whole, so a snapshot that is there is
/// complete; the filesystem is thawed whatever the copy did.
fn snapshot(
    host: &dyn Host,
    image: &str,
    mountpoint: &str,
    id: &str,
) -> Result<HelperAnswer, String> {
    let at = snapshot_path(image, id)?;
    let answer = |bytes: u64, created: bool| HelperAnswer {
        size_mib: bytes / MIB,
        snapshot: Some(at.clone()),
        created,
        ..HelperAnswer::default()
    };
    if let Some(bytes) = host.size(&at) {
        return Ok(answer(bytes, false));
    }
    if host.size(image).is_none() {
        return Err(format!("the image `{image}` does not exist"));
    }
    let dir = at.rsplit_once('/').map(|(d, _)| d).unwrap_or_default();
    host.mkdir(dir)?;
    let partial = format!("{at}.partial");
    host.remove_file(&partial)?;
    let frozen = mounted_at(host, mountpoint).is_some();
    if frozen {
        host.freeze(mountpoint, true).map_err(|why| {
            format!("the volume's filesystem could not be frozen for its snapshot: {why}")
        })?;
    }
    let copied = host.run("cp", &["--reflink=always", image, &partial]);
    if frozen {
        // Thawed whatever the copy did: a filesystem left frozen stops every write to it.
        let thawed = host.freeze(mountpoint, false);
        if copied.is_ok() {
            thawed?;
        }
    }
    if let Err(why) = copied {
        let _ = host.remove_file(&partial);
        return Err(format!(
            "the pool of `{image}` {NO_REFLINK}, so a native snapshot cannot be taken there ({why})"
        ));
    }
    host.run("mv", &["-f", &partial, &at])?;
    Ok(answer(host.size(&at).unwrap_or(0), true))
}

/// The image replaced by its snapshot `id` (decision 26): closed, the snapshot copied by
/// reference to a `.restoring` file, renamed over the image when whole, so a restore that stopped
/// half-way leaves the image as it was and a rerun starts again.
fn restore(
    host: &dyn Host,
    image: &str,
    mountpoint: &str,
    id: &str,
) -> Result<HelperAnswer, String> {
    let at = snapshot_path(image, id)?;
    if host.size(&at).is_none() {
        return Err(format!("`{image}` has no snapshot `{id}`"));
    }
    close(host, image, mountpoint)?;
    let restoring = format!("{image}.restoring");
    host.remove_file(&restoring)?;
    if let Err(why) = host.run("cp", &["--reflink=always", &at, &restoring]) {
        let _ = host.remove_file(&restoring);
        return Err(format!(
            "the pool of `{image}` {NO_REFLINK}, so its snapshot cannot be restored by reference \
             ({why})"
        ));
    }
    host.run("mv", &["-f", &restoring, image])?;
    Ok(HelperAnswer {
        size_mib: host.size(image).unwrap_or(0) / MIB,
        ..HelperAnswer::default()
    })
}

/// The device-mapper name of `image`'s opened encryption: its file name without `.img`
/// (`ever-<id>`).
fn mapper_name(image: &str) -> Result<String, String> {
    let stem = std::path::Path::new(image)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if stem.is_empty()
        || !stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "the image `{image}`'s name is not one a device can take (letters, digits, `-`, `_`, `.`)"
        ));
    }
    Ok(stem.to_owned())
}

/// The device `image`'s LUKS header is read and written through: its loop device while it is
/// attached (so `cryptsetup` locks the one device an open mapping uses), else the file.
fn header_device(host: &dyn Host, image: &str) -> Result<String, String> {
    Ok(device_of(host, image)?.unwrap_or_else(|| image.to_owned()))
}

/// The device the active mapping `name` is on, if it is active.
fn active(host: &dyn Host, name: &str) -> Option<String> {
    let status = host.run("cryptsetup", &["status", name]).ok()?;
    Some(
        status
            .lines()
            .find_map(|l| l.trim().strip_prefix("device:"))
            .map(str::trim)
            .unwrap_or_default()
            .to_owned(),
    )
}

/// Runs `step` with both keys written to a tmpfs, removing them whatever happens; the answer is
/// the image's size.
fn with_keys(
    host: &dyn Host,
    image: &str,
    keys: &Keys,
    step: impl FnOnce(&KeyFiles) -> Result<(), String>,
) -> Result<HelperAnswer, String> {
    if keys.current.is_none() || keys.next.is_none() {
        return Err("a key rotation needs the current key and the next one".into());
    }
    if !host.is_luks(image) {
        return Err(format!("the image `{image}` is not encrypted"));
    }
    let files = host.write_keys(keys)?;
    let done = step(&files);
    host.forget_keys(&files);
    done?;
    Ok(HelperAnswer {
        size_mib: host.size(image).unwrap_or(0) / MIB,
        ..HelperAnswer::default()
    })
}

/// Runs `step` with each key file in turn, the current key's first (a rotation under way may have
/// removed its slot already), until one works; the keys are removed whatever happens.
///
/// # Errors
/// [`NEEDS_KEY`] without a key; else what the last try said.
fn with_any_key(
    host: &dyn Host,
    image: &str,
    keys: &Keys,
    mut step: impl FnMut(&str) -> Result<String, String>,
) -> Result<(), String> {
    if keys.is_empty() {
        return Err(format!("the image `{image}` is encrypted: {NEEDS_KEY}"));
    }
    let files = host.write_keys(keys)?;
    let mut done = Err(String::new());
    for file in [files.current.as_deref(), files.next.as_deref()]
        .into_iter()
        .flatten()
    {
        done = step(file);
        if done.is_ok() {
            break;
        }
    }
    host.forget_keys(&files);
    done.map(|_| ())
}

/// Whether the key in `file` opens the LUKS header on `device`.
fn opens(host: &dyn Host, device: &str, file: &str) -> bool {
    host.run(
        "cryptsetup",
        &["open", "--test-passphrase", "--key-file", file, device],
    )
    .is_ok()
}

/// Replaces the key slot of the header on `device`: the next key added unless it opens already,
/// then the current one removed while it still opens; so a rotation that stopped half-way is
/// finished by a rerun. The next key must open and the current one must not, at the end.
fn rekey(host: &dyn Host, device: &str, files: &KeyFiles) -> Result<(), String> {
    let (current, next) = (
        files.current.as_deref().unwrap_or_default(),
        files.next.as_deref().unwrap_or_default(),
    );
    if !opens(host, device, next) {
        let mut args = vec!["luksAddKey", "-q"];
        args.extend(PBKDF);
        args.extend(["--key-file", current, device, next]);
        host.run("cryptsetup", &args)?;
    }
    if opens(host, device, current) {
        host.run("cryptsetup", &["luksRemoveKey", "-q", device, current])?;
    }
    if !opens(host, device, next) || opens(host, device, current) {
        return Err(format!(
            "after the rotation of `{device}`, the next key must open it and the old one must not"
        ));
    }
    Ok(())
}

/// Re-encrypts the LUKS2 header and data on the block device `device` with the current key
/// (online, naming the mapping `active_name`, while the image is open), then replaces the key
/// slot. The next key is added only once the re-encryption has finished, so a
/// next key that opens means it has: a replay only finishes the slots, never re-encrypts again.
/// Otherwise a re-encryption that stopped half-way resumes where it stopped.
fn reencrypt(
    host: &dyn Host,
    device: &str,
    active_name: Option<&str>,
    files: &KeyFiles,
) -> Result<(), String> {
    let (current, next) = (
        files.current.as_deref().unwrap_or_default(),
        files.next.as_deref().unwrap_or_default(),
    );
    if !opens(host, device, next) {
        let mut args = vec!["reencrypt", "-q"];
        args.extend(PBKDF);
        args.extend(["--key-file", current]);
        if let Some(name) = active_name {
            args.extend(["--active-name", name]);
        }
        args.push(device);
        host.run("cryptsetup", &args)?;
    }
    rekey(host, device, files)
}

/// The image's snapshots rekeyed with it, so each keeps opening with the
/// volume's key and stays restorable. A native one's key slot is replaced as the image's was: its
/// header is its own (a re-encryption of the image changed only the image's master key), so only
/// its slot changes. An archive's age layer is written again under the next key, to a `.partial`
/// file renamed over it when whole. One the next key opens already is done (a rerun); one that
/// neither key opens is from before an earlier rotation and is left as it is (it was not
/// restorable already).
fn rekey_snapshots(
    host: &dyn Host,
    image: &str,
    files: &KeyFiles,
    keys: &Keys,
) -> Result<(), String> {
    let dir = snapshot_path(image, "snap_0")?;
    let dir = dir.rsplit_once('/').map(|(d, _)| d).unwrap_or_default();
    let current = files.current.as_deref().unwrap_or_default();
    let mut snapshots = host.files_in(dir);
    snapshots.sort();
    // Only those the current key opens: the others are rekeyed already (the next key opens
    // them) or from before an earlier rotation (no key of this one does).
    for snapshot in snapshots.iter().filter(|s| {
        std::path::Path::new(s)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("img"))
            && host.is_luks(s)
    }) {
        if opens(host, snapshot, current) {
            rekey(host, snapshot, files)?;
        }
    }
    let (Some(from), Some(to)) = (keys.current.as_deref(), keys.next.as_deref()) else {
        return Ok(());
    };
    let suffix = format!(".{ARCHIVE}");
    for archive in snapshots.iter().filter(|s| s.ends_with(&suffix)) {
        if host.archive_opens(archive, from) {
            let partial = format!("{archive}.partial");
            host.remove_file(&partial)?;
            if let Err(why) = host.rekey_archive(archive, &partial, (from, to)) {
                let _ = host.remove_file(&partial);
                return Err(why);
            }
            host.run("mv", &["-f", &partial, archive])?;
        }
    }
    Ok(())
}

fn bytes(size_mib: u64) -> Result<u64, String> {
    if size_mib == 0 {
        return Err("a volume's size is 1 MiB or more".into());
    }
    size_mib
        .checked_mul(MIB)
        .ok_or_else(|| format!("{size_mib} MiB is more than a file can hold"))
}

/// ext4 on `target`: no reserved blocks (the volume is all the app's), the inode tables and
/// journal initialised lazily so a large volume is ready at once.
fn mkfs(host: &dyn Host, target: &str) -> Result<String, String> {
    host.run(
        "mkfs.ext4",
        &[
            "-q",
            "-F",
            "-m",
            "0",
            "-E",
            "lazy_itable_init=1,lazy_journal_init=1",
            target,
        ],
    )
}

fn create(
    host: &dyn Host,
    image: &str,
    mountpoint: &str,
    size_mib: u64,
    encrypted: bool,
    keys: &Keys,
) -> Result<HelperAnswer, String> {
    let size = bytes(size_mib)?;
    // A file already there is the volume (a retry, or a reboot): it is opened, never formatted.
    let created = host.size(image).is_none();
    if created {
        if encrypted && keys.current.is_none() {
            return Err(format!(
                "the encrypted image `{image}` is made with its key, and none was given"
            ));
        }
        host.set_len(image, size)?;
        let made = if encrypted {
            format_encrypted(host, image, keys)
        } else {
            mkfs(host, image).map(|_| ())
        };
        if let Err(why) = made {
            // A file without a filesystem would be taken as the volume next time: it goes.
            if encrypted {
                let _ = close(host, image, mountpoint);
            }
            let _ = host.remove_file(image);
            return Err(why);
        }
    } else if encrypted != host.is_luks(image) {
        return Err(format!(
            "the image `{image}` is there {}, and the volume asks for it {}",
            if encrypted {
                "unencrypted"
            } else {
                "encrypted"
            },
            if encrypted {
                "encrypted"
            } else {
                "unencrypted"
            },
        ));
    }
    open(host, image, mountpoint, created, keys).map(|(_, a)| a)
}

/// LUKS2 on a new image's loop device with the current key, opened, and ext4 on the mapping.
fn format_encrypted(host: &dyn Host, image: &str, keys: &Keys) -> Result<(), String> {
    let name = mapper_name(image)?;
    let device = attach(host, image)?;
    let first = Keys {
        current: keys.current.clone(),
        next: None,
    };
    with_any_key(host, image, &first, |key| {
        let mut args = vec!["luksFormat", "--type", "luks2", "-q"];
        args.extend(PBKDF);
        args.extend(["--key-file", key, &device]);
        host.run("cryptsetup", &args)?;
        unlock_with(host, &device, &name, key)
    })?;
    mkfs(host, &format!("/dev/mapper/{name}")).map(|_| ())
}

/// Opens the LUKS2 header on `device` as the mapping `name` with the key in `key`, passing the
/// filesystem's discards down (the image stays sparse).
fn unlock_with(host: &dyn Host, device: &str, name: &str, key: &str) -> Result<String, String> {
    host.run(
        "cryptsetup",
        &[
            "open",
            "--type",
            "luks2",
            "--allow-discards",
            "--key-file",
            key,
            device,
            name,
        ],
    )
}

/// The loop device `image` is attached to, if any.
fn device_of(host: &dyn Host, image: &str) -> Result<Option<String>, String> {
    let out = host.run(
        "losetup",
        &["--noheadings", "--output", "NAME", "-j", image],
    )?;
    Ok(out
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("/dev/"))
        .map(str::to_owned))
}

/// `image`'s loop device, attached unless it is.
fn attach(host: &dyn Host, image: &str) -> Result<String, String> {
    let device = match device_of(host, image)? {
        Some(device) => device,
        None => host
            .run("losetup", &["--find", "--show", image])?
            .trim()
            .to_owned(),
    };
    if !device.starts_with("/dev/") {
        return Err(format!(
            "`losetup` gave no loop device for `{image}` (got `{device}`)"
        ));
    }
    Ok(device)
}

/// The device mounted at `mountpoint`, if any.
fn mounted_at(host: &dyn Host, mountpoint: &str) -> Option<String> {
    host.mounts().lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let (device, at) = (parts.next()?, parts.next()?);
        (at.replace("\\040", " ") == mountpoint).then(|| device.to_owned())
    })
}

/// Attaches, unlocks (an encrypted image) and mounts `image`, unless each is done: its loop
/// device and the answer, whose device is what is mounted (the mapping of an encrypted image).
fn open(
    host: &dyn Host,
    image: &str,
    mountpoint: &str,
    created: bool,
    keys: &Keys,
) -> Result<(String, HelperAnswer), String> {
    let size = host
        .size(image)
        .ok_or_else(|| format!("the image `{image}` does not exist"))?;
    let loop_device = attach(host, image)?;
    let device = if host.is_luks(image) {
        let name = mapper_name(image)?;
        match active(host, &name) {
            Some(on) if on == loop_device => {}
            Some(on) => {
                return Err(format!(
                    "`{name}` is open on `{on}`, not on the image's `{loop_device}`"
                ));
            }
            None => with_any_key(host, image, keys, |key| {
                unlock_with(host, &loop_device, &name, key)
            })?,
        }
        format!("/dev/mapper/{name}")
    } else {
        loop_device.clone()
    };
    match mounted_at(host, mountpoint) {
        Some(there) if there == device => {}
        Some(there) => {
            return Err(format!(
                "`{mountpoint}` already has `{there}` mounted, not the volume's `{device}`"
            ));
        }
        None => {
            host.mkdir(mountpoint)?;
            host.run("mount", &["-o", "discard", &device, mountpoint])?;
        }
    }
    let under = (device != loop_device).then(|| loop_device.clone());
    Ok((
        loop_device,
        HelperAnswer {
            device: Some(device),
            loop_device: under,
            mountpoint: Some(mountpoint.to_owned()),
            size_mib: size / MIB,
            created,
            snapshot: None,
        },
    ))
}

fn close(host: &dyn Host, image: &str, mountpoint: &str) -> Result<(), String> {
    let loop_device = device_of(host, image)?;
    let mapped = if host.is_luks(image) {
        let name = mapper_name(image)?;
        active(host, &name).map(|_| name)
    } else {
        None
    };
    let ours = mapped
        .as_ref()
        .map(|name| format!("/dev/mapper/{name}"))
        .or_else(|| loop_device.clone());
    if let Some(there) = mounted_at(host, mountpoint) {
        if ours.as_deref().is_some_and(|d| d != there) {
            return Err(format!(
                "`{mountpoint}` has `{there}` mounted, not the volume's device"
            ));
        }
        host.run("umount", &[mountpoint])?;
    }
    if let Some(name) = mapped {
        host.run("cryptsetup", &["close", &name])?;
    }
    if let Some(device) = loop_device {
        host.run("losetup", &["-d", &device])?;
    }
    Ok(())
}

fn grow(
    host: &dyn Host,
    image: &str,
    mountpoint: &str,
    size_mib: u64,
    keys: &Keys,
) -> Result<HelperAnswer, String> {
    let wanted = bytes(size_mib)?;
    let now = host
        .size(image)
        .ok_or_else(|| format!("the image `{image}` does not exist"))?;
    if wanted < now {
        return Err(format!(
            "a volume only grows: `{image}` is {} MiB, {size_mib} MiB is smaller",
            now / MIB
        ));
    }
    let (loop_device, open) = open(host, image, mountpoint, false, keys)?;
    if keys.is_empty() && host.is_luks(image) {
        // Before the file grows, so that it never grows without the key that finishes it.
        return Err(format!(
            "the image `{image}` is encrypted: {NEEDS_KEY} and resize it"
        ));
    }
    let device = open.device.clone().unwrap_or_default();
    if wanted > now {
        host.set_len(image, wanted)?;
    }
    // The loop device takes the file's size, then the mapping of an encrypted image (its key
    // reloads the table), then the filesystem takes the device's, online. Each step is a no-op
    // once done, so the same size finishes a grow that stopped after the file grew.
    host.run("losetup", &["-c", &loop_device])?;
    if host.is_luks(image) {
        let name = mapper_name(image)?;
        with_any_key(host, image, keys, |key| {
            host.run("cryptsetup", &["resize", "--key-file", key, &name])
        })?;
    }
    host.run("resize2fs", &[&device])?;
    Ok(HelperAnswer { size_mib, ..open })
}

/// The helper's answer as one line of JSON on standard output, or `{"error": …}`; the process
/// exit code that goes with it.
#[must_use]
pub fn answer_line(result: &Result<HelperAnswer, String>) -> (String, i32) {
    match result {
        Ok(answer) => (
            serde_json::to_string(answer).unwrap_or_else(|_| "{}".into()),
            0,
        ),
        Err(why) => (serde_json::json!({ "error": why }).to_string(), 1),
    }
}

#[cfg(test)]
mod tests;
