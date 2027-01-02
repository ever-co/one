//! `ever-one-workspace-export` — **the** workspace export format (spec 019 §2.1; provisioning spec
//! §7.6): a tar of the export roots, compressed with zstd, encrypted with age to one X25519
//! recipient. One crate for every side, so the producer and the verifier cannot drift:
//!
//! - the runtime ([`pack`] on a machine; [`unpack`] when a fresh instance restores);
//! - the provisioner ([`verify`] every export in full before `export.verified`; [`reencrypt`] for the
//!   customer hand-over, never through plaintext at rest);
//! - `platform-fake` and the conformance suite (the same calls, in memory).
//!
//! Layers, outermost first: **age v1** (STREAM: every 64 KiB chunk authenticated, the last one
//! flagged, so truncation, reordering and a flipped byte anywhere fail decryption) → **zstd** (the
//! pure-Rust `ruzstd`, fastest level) → **tar** (GNU long names; regular files, directories and
//! symbolic links as links, nothing else; sorted, so one tree gives one tar).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod io;
mod pack;
mod packer;
mod read;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr as _;

use age::secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};

pub use pack::pack;
pub use packer::Packer;
pub use read::{
    Restored, check_targets, discard_staging, is_stage, reencrypt, unpack, verify, verify_in,
};

/// The format name a manifest carries.
pub const FORMAT: &str = "tar+zstd+age/v1";

/// The export roots, in tar order (PS §8.1: `/srv/workspace`, `/srv/work`, `/srv/memory`,
/// `/srv/state/home-agent`). `/srv/agent` is never one.
pub const ROOTS: [&str; 4] = ["workspace", "work", "memory", "home-agent"];

/// Directory names excluded at any depth (PS §7.6), besides [`CARGO_REGISTRY`] and
/// [`DOCKER_DATA`].
pub const EXCLUDED_DIRS: [&str; 6] = [".cache", ".npm", "node_modules", "target", ".next", "dist"];

/// Cargo's registry cache, excluded wherever it ends a path.
pub const CARGO_REGISTRY: &str = ".cargo/registry";

/// Rootless Docker's data root, excluded below the export roots: images, containers **and volumes**.
/// Most of it is owned by sub-uids the packer cannot read, so an export that included it would fail.
pub const DOCKER_DATA: &str = ".local/share/docker";

/// The most entries (files, directories and links together) an export holds: [`pack`] refuses to
/// write more, and [`unpack`] stops there, so no archive can use up a restoring machine's inodes.
/// Small in this crate's tests, so the control stays fast.
pub const MAX_ENTRIES: u64 = if cfg!(test) { 300 } else { 20_000_000 };

/// `*.log` files larger than this are left out (PS §7.6).
pub const MAX_LOG_BYTES: u64 = 50 * 1024 * 1024;

/// The largest zstd window a reader accepts (the packer uses far less): a hostile export cannot
/// make the verifier allocate more.
pub const MAX_WINDOW_BYTES: u64 = 32 * 1024 * 1024;

fn format() -> String {
    FORMAT.to_owned()
}

/// What the producer reports about an export (the runtime's manifest; Ever One recomputes every
/// figure itself and compares).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Regular files in the tar.
    pub file_count: u64,
    /// Their plaintext bytes.
    pub bytes: u64,
    /// SHA-256 of the whole tar stream (lowercase hex).
    pub sha256_tar: String,
    /// SHA-256 of the ciphertext object (lowercase hex; empty when the producer did not compute it).
    #[serde(default)]
    pub sha256_ciphertext: String,
    /// `HEAD` per repository, by its path in the tar (`workspace/acme/api`).
    #[serde(default)]
    pub git_heads: BTreeMap<String, String>,
    /// Sockets, FIFOs and devices left out.
    #[serde(default)]
    pub skipped: u64,
    /// [`FORMAT`].
    #[serde(default = "format")]
    pub format: String,
}

/// What a reader counted itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Figures {
    /// Regular files read to their end.
    pub file_count: u64,
    /// Their bytes.
    pub bytes: u64,
    /// SHA-256 of the tar stream.
    pub sha256_tar: String,
    /// SHA-256 of the ciphertext read.
    pub sha256_ciphertext: String,
    /// Ciphertext bytes read.
    pub ciphertext_bytes: u64,
}

/// The check a reader failed (the `check` of `export.failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    /// The identity does not parse.
    Identity,
    /// The age layer: a header, a wrong key, or a chunk that does not authenticate.
    Decrypt,
    /// The zstd layer.
    Decompress,
    /// The tar layer: a header checksum, a short entry, the end-of-archive marker.
    Tar,
    /// Bytes after the end of the archive or of the compressed stream.
    TrailingData,
    /// The regular files counted differ from the manifest's.
    FileCount,
    /// Their bytes differ.
    Bytes,
    /// The tar's SHA-256 differs.
    Sha256Tar,
    /// The ciphertext's SHA-256 differs.
    Sha256Ciphertext,
    /// An entry's path is absolute, climbs out, or is outside the export roots.
    Path,
    /// The required root is missing: an export's `workspace` (a machine whose `/srv` did not
    /// mount), a backup's `meta`.
    MissingRoot,
    /// A restore target already holds files.
    TargetNotEmpty,
    /// The output could not be written.
    Output,
}

impl Check {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Decrypt => "decrypt",
            Self::Decompress => "decompress",
            Self::Tar => "tar",
            Self::TrailingData => "trailing_data",
            Self::FileCount => "file_count",
            Self::Bytes => "bytes",
            Self::Sha256Tar => "sha256_tar",
            Self::Sha256Ciphertext => "sha256_ciphertext",
            Self::Path => "path",
            Self::MissingRoot => "missing_root",
            Self::TargetNotEmpty => "target_not_empty",
            Self::Output => "output",
        }
    }
}

impl std::fmt::Display for Check {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A failed read: which check, and why (never any key material).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{check}: {detail}")]
pub struct VerifyError {
    /// The check.
    pub check: Check,
    /// What happened.
    pub detail: String,
}

impl VerifyError {
    pub(crate) fn new(check: Check, detail: impl Into<String>) -> Self {
        Self {
            check,
            detail: detail.into(),
        }
    }
}

/// A failed pack.
#[derive(Debug, thiserror::Error)]
pub enum PackError {
    /// The recipient does not parse.
    #[error("recipient: {0}")]
    Recipient(String),
    /// A root is not one of [`ROOTS`].
    #[error("export root `{0}` is not one of workspace, work, memory, home-agent")]
    Root(String),
    /// Reading the tree.
    #[error("reading the workspace: {0}")]
    Source(std::io::Error),
    /// Writing the ciphertext.
    #[error("writing the export: {0}")]
    Output(std::io::Error),
}

/// Why the packer refuses a tree, inside [`PackError::Source`]. It names no file, so it can be told to
/// whoever asked for the export; an operating system error or the tar library's own may name one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// More than [`MAX_ENTRIES`].
    #[error("the workspace has more than {0} files and directories")]
    TooManyEntries(u64),
    /// A root is a file or a link.
    #[error("export root `{0}` is not a directory")]
    NotADirectory(String),
}

/// One export root and where it is on this disk (pack: read from; unpack: written to).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    /// One of [`ROOTS`].
    pub name: String,
    /// The directory.
    pub path: PathBuf,
}

impl Root {
    /// A root.
    #[must_use]
    pub fn new(name: &str, path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.to_owned(),
            path: path.into(),
        }
    }

    /// The machine layout of PS §8.1 under `srv` (`/srv` on a machine).
    #[must_use]
    pub fn machine(srv: &std::path::Path) -> Vec<Self> {
        vec![
            Self::new("workspace", srv.join("workspace")),
            Self::new("work", srv.join("work")),
            Self::new("memory", srv.join("memory")),
            Self::new("home-agent", srv.join("state").join("home-agent")),
        ]
    }
}

/// An age X25519 key pair. `identity` is a secret: never log it, never store it outside the
/// secrets backend.
pub struct KeyPair {
    /// `AGE-SECRET-KEY-1…`.
    pub identity: String,
    /// `age1…`.
    pub recipient: String,
}

impl std::fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyPair")
            .field("recipient", &self.recipient)
            .finish_non_exhaustive()
    }
}

/// A fresh key pair.
#[must_use]
#[expect(
    deprecated,
    reason = "the format (spec 019) encrypts to X25519 recipients; age 0.13 deprecates them for its \
              post-quantum ones, and moving there is a change to the format, not to a dependency"
)]
pub fn generate() -> KeyPair {
    let identity = age::x25519::Identity::generate();
    KeyPair {
        recipient: identity.to_public().to_string(),
        identity: identity.to_string().expose_secret().to_owned(),
    }
}

/// The recipient of an identity.
///
/// # Errors
/// The identity does not parse (the error never repeats it).
pub fn recipient_of(identity: &str) -> Result<String, VerifyError> {
    parse_identity(identity).map(|i| i.to_public().to_string())
}

/// Whether `recipient` is an age X25519 recipient (`age1…`).
#[must_use]
pub fn valid_recipient(recipient: &str) -> bool {
    parse_recipient(recipient).is_ok()
}

/// SHA-256 of a recipient string: the fingerprint the audit records.
#[must_use]
pub fn fingerprint(recipient: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(recipient.trim().as_bytes()))
}

pub(crate) fn parse_identity(identity: &str) -> Result<age::x25519::Identity, VerifyError> {
    age::x25519::Identity::from_str(identity.trim())
        .map_err(|_| VerifyError::new(Check::Identity, "not an age X25519 identity"))
}

#[expect(
    deprecated,
    reason = "X25519 recipients are the format's (spec 019), as for `generate` above"
)]
pub(crate) fn parse_recipient(recipient: &str) -> Result<age::x25519::Recipient, String> {
    age::x25519::Recipient::from_str(recipient.trim())
        .map_err(|_| "not an age X25519 recipient (age1…)".to_owned())
}

#[cfg(test)]
mod tests;
