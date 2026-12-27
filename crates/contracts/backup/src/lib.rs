//! `ever-one-backup-api` — backups (spec 036 / H15): the seams the `backups` plugin and the
//! providers meet through.
//!
//! - [`BackupDestination`] (decision 2) is where backup objects live, with its providers in the
//!   [`BackupDestinations`] registry (`backup-s3`, `backup-fs`, `backup-sftp`, `backup-fake`).
//!   Uploads from a node go through what [`BackupDestination::begin_upload`] plans (presigned part
//!   URLs, or a local path), so a bucket's credential never leaves One (decision 6); One's own
//!   uploads (its instance backup, copies streamed through the worker) use
//!   [`BackupDestination::upload_part`].
//! - [`BackupSources`] lists what a source can be backed up with (decision 1);
//!   [`BackupProofs`] is the backups-first gate other specs call (decision 4), and
//!   [`PhysicalProofs`] carries H29's archives into it.
//! - [`manifest`] is the signed manifest beside each object (decision 17); [`events`] names the
//!   events and their fields (decision 35); [`fake`] is an in-memory destination and
//!   [`conformance`] the suite every destination passes (A-H15-1).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod conformance;
pub mod events;
pub mod fake;
pub mod manifest;
pub mod proofs;
pub mod sources;

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_core::Stream;
use serde::{Deserialize, Serialize};

pub use proofs::{
    BackupProofs, PhysicalProof, PhysicalProofs, PhysicalProver, Proof, ProofLevel, ProofSubject,
    Proven, Prover,
};
pub use sources::{BackupSource, BackupSources, DumpSource, SourceMethod};

/// What a destination answers when a call fails (never with a credential or a presigned URL).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackupError {
    /// The destination did not answer (a retry may pass).
    #[error("unreachable: {0}")]
    Unreachable(String),
    /// The destination refused the call (credentials, permissions, a bad request).
    #[error("refused: {0}")]
    Refused(String),
    /// No such object or upload.
    #[error("not found: {0}")]
    NotFound(String),
    /// What was asked is not valid (a bad key, a bad configuration).
    #[error("invalid: {0}")]
    Invalid(String),
    /// The destination does not do this (a scoped credential where keys cannot be scoped).
    #[error("unsupported: {0}")]
    Unsupported(String),
}

impl BackupError {
    /// Whether trying again may pass.
    #[must_use]
    pub const fn may_pass(&self) -> bool {
        matches!(self, Self::Unreachable(_))
    }
}

/// A stream of an object's bytes.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, BackupError>> + Send>>;

/// What [`BackupDestination::check`] found (decision 7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    /// Whether the bucket keeps versions (`None`: the destination cannot say).
    pub versioning: Option<bool>,
    /// The bucket's default object lock, in days (`None`: none, or cannot say).
    pub object_lock_days: Option<u32>,
    /// How far the destination's clock is from One's, in seconds (`None`: cannot say).
    pub clock_skew_s: Option<i64>,
}

/// One part's presigned upload URL (a credential for that part only, for hours).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartUrl {
    /// The part number, from 1.
    pub number: u32,
    /// The URL a `PUT` of the part's bytes goes to.
    pub url: String,
}

impl std::fmt::Debug for PartUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartUrl")
            .field("number", &self.number)
            .field("url", &"<presigned>")
            .finish()
    }
}

/// How an upload's bytes reach the destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum UploadPlan {
    /// `PUT` each part to its URL (the first batch here; more from
    /// [`BackupDestination::part_urls`] as the upload grows).
    PartUrls {
        /// The upload's id.
        upload_id: String,
        /// Each part's size but the last.
        part_size: u64,
        /// The first parts' URLs.
        urls: Vec<PartUrl>,
    },
    /// Write the object to this path on the destination's own disk (`backup-fs`).
    LocalPath {
        /// The upload's id.
        upload_id: String,
        /// Where the bytes go before [`BackupDestination::complete_upload`] moves them in place.
        path: String,
    },
    /// Only One uploads, with [`BackupDestination::upload_part`] (`backup-fake`).
    Direct {
        /// The upload's id.
        upload_id: String,
    },
}

impl UploadPlan {
    /// The upload's id.
    #[must_use]
    pub fn upload_id(&self) -> &str {
        match self {
            Self::PartUrls { upload_id, .. }
            | Self::LocalPath { upload_id, .. }
            | Self::Direct { upload_id } => upload_id,
        }
    }
}

/// An object of a listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectInfo {
    /// The key.
    pub key: String,
    /// Its size in bytes.
    pub size: u64,
}

/// An upload begun and not completed or aborted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncompleteUpload {
    /// The key it is for.
    pub key: String,
    /// Its id.
    pub upload_id: String,
}

/// A short-lived credential confined to one prefix (decision 6; only where a provider can scope
/// keys, and only on a policy's admin-set opt-in).
#[derive(Clone, PartialEq, Eq)]
pub struct ScopedCredential {
    /// The access key id.
    pub access_key: String,
    /// The secret: delivered to memory or tmpfs only, never stored.
    pub secret: String,
    /// The prefix it is confined to.
    pub prefix: String,
    /// When it ends (Unix seconds).
    pub expires_at: i64,
}

impl std::fmt::Debug for ScopedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedCredential")
            .field("access_key", &self.access_key)
            .field("prefix", &self.prefix)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Where backup objects live (decision 2). Keys are relative to the destination's own prefix.
#[async_trait]
pub trait BackupDestination: Send + Sync {
    /// The provider (`s3`, `fs`, `sftp`, `fake`).
    fn provider(&self) -> &str;

    /// Puts, reads back and deletes a probe object, and reads what the destination says of
    /// itself (decision 7).
    ///
    /// # Errors
    /// The probe failing.
    async fn check(&self) -> Result<Health, BackupError>;

    /// Begins an upload of `key` in parts of `part_size` bytes (the last may be smaller).
    ///
    /// # Errors
    /// The destination's.
    async fn begin_upload(&self, key: &str, part_size: u64) -> Result<UploadPlan, BackupError>;

    /// More part URLs for a [`UploadPlan::PartUrls`] upload: parts `first` to `first + count - 1`.
    /// Other plans have none.
    ///
    /// # Errors
    /// `Unsupported` for another plan; the destination's.
    async fn part_urls(
        &self,
        key: &str,
        upload_id: &str,
        first: u32,
        count: u32,
    ) -> Result<Vec<PartUrl>, BackupError> {
        let _ = (key, upload_id, first, count);
        Err(BackupError::Unsupported(format!(
            "{}: no part URLs",
            self.provider()
        )))
    }

    /// Uploads one part from One itself (numbers from 1, every part but the last of the
    /// upload's part size).
    ///
    /// # Errors
    /// The destination's.
    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        number: u32,
        bytes: Bytes,
    ) -> Result<(), BackupError>;

    /// Ends an upload: the object exists under `key` with every part, in order. Answers its size.
    ///
    /// # Errors
    /// No parts, an unknown upload, the destination's.
    async fn complete_upload(&self, key: &str, upload_id: &str) -> Result<u64, BackupError>;

    /// Drops an upload and what it held (an unknown upload is no error).
    ///
    /// # Errors
    /// The destination's.
    async fn abort_upload(&self, key: &str, upload_id: &str) -> Result<(), BackupError>;

    /// Uploads begun and neither completed nor aborted, under `prefix`.
    ///
    /// # Errors
    /// The destination's.
    async fn list_incomplete_uploads(
        &self,
        prefix: &str,
    ) -> Result<Vec<IncompleteUpload>, BackupError>;

    /// Writes a small object (a manifest) whole.
    ///
    /// # Errors
    /// The destination's.
    async fn put(&self, key: &str, bytes: Bytes) -> Result<(), BackupError>;

    /// An object's size, `None` when it is absent.
    ///
    /// # Errors
    /// The destination's.
    async fn head(&self, key: &str) -> Result<Option<u64>, BackupError>;

    /// An object's bytes `range` (`start..=end`, inclusive), or the whole object.
    ///
    /// # Errors
    /// `NotFound`; the destination's.
    async fn get_range(
        &self,
        key: &str,
        range: Option<(u64, u64)>,
    ) -> Result<ByteStream, BackupError>;

    /// A URL that reads the object for `ttl` without a credential (a download, a restore on a
    /// node). A destination without one answers `Unsupported`.
    ///
    /// # Errors
    /// `Unsupported`; the destination's.
    async fn presign_get(&self, key: &str, ttl: Duration) -> Result<String, BackupError>;

    /// Every object under `prefix`.
    ///
    /// # Errors
    /// The destination's.
    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, BackupError>;

    /// Deletes an object (an absent one is no error).
    ///
    /// # Errors
    /// The destination's (an object lock refusing it among them).
    async fn delete(&self, key: &str) -> Result<(), BackupError>;

    /// Copies `from_key` of `source` to `to_key` here, ciphertext as it is (decision 27): server
    /// side where the destination can, else streamed through One with bounded memory.
    ///
    /// # Errors
    /// The destinations'.
    async fn copy_from(
        &self,
        source: &dyn BackupDestination,
        from_key: &str,
        to_key: &str,
    ) -> Result<(), BackupError> {
        streamed_copy(source, from_key, self, to_key).await
    }

    /// A short-lived credential confined to `prefix` (decision 6), where the provider can scope
    /// keys.
    ///
    /// # Errors
    /// `Unsupported` by default.
    async fn scoped_credential(
        &self,
        prefix: &str,
        ttl: Duration,
    ) -> Result<ScopedCredential, BackupError> {
        let _ = (prefix, ttl);
        Err(BackupError::Unsupported(format!(
            "{}: keys cannot be scoped",
            self.provider()
        )))
    }
}

/// The part size a streamed copy uses.
pub const COPY_PART: u64 = 16 * 1024 * 1024;

/// Copies `from_key` of `source` to `to_key` of `target` through One: part by part, one part in
/// memory at a time.
///
/// # Errors
/// Either destination's; a short source.
pub async fn streamed_copy<S, T>(
    source: &S,
    from_key: &str,
    target: &T,
    to_key: &str,
) -> Result<(), BackupError>
where
    S: BackupDestination + ?Sized,
    T: BackupDestination + ?Sized,
{
    use futures_util::StreamExt as _;
    let size = source
        .head(from_key)
        .await?
        .ok_or_else(|| BackupError::NotFound(from_key.to_owned()))?;
    let plan = target.begin_upload(to_key, COPY_PART).await?;
    let upload = plan.upload_id().to_owned();
    let copied = async {
        let mut stream = source.get_range(from_key, None).await?;
        let mut part = Vec::with_capacity(usize::try_from(COPY_PART).unwrap_or(0));
        let (mut number, mut total) = (0_u32, 0_u64);
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            total += chunk.len() as u64;
            part.extend_from_slice(&chunk);
            while part.len() as u64 >= COPY_PART {
                let rest = part.split_off(usize::try_from(COPY_PART).unwrap_or(part.len()));
                number += 1;
                target
                    .upload_part(
                        to_key,
                        &upload,
                        number,
                        Bytes::from(std::mem::replace(&mut part, rest)),
                    )
                    .await?;
            }
        }
        if !part.is_empty() || number == 0 {
            number += 1;
            target
                .upload_part(to_key, &upload, number, Bytes::from(part))
                .await?;
        }
        if total != size {
            return Err(BackupError::Invalid(format!(
                "`{from_key}` gave {total} bytes, its size is {size}"
            )));
        }
        target.complete_upload(to_key, &upload).await
    };
    match copied.await {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = target.abort_upload(to_key, &upload).await;
            Err(e)
        }
    }
}

/// A destination's settings, as a provider opens it (the credentials apart).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestinationConfig {
    /// `bkd_…`.
    pub id: String,
    /// The provider.
    pub provider: String,
    /// The endpoint (`https://…`; a path for `fs`).
    pub endpoint: Option<String>,
    /// The region.
    pub region: Option<String>,
    /// The bucket.
    pub bucket: Option<String>,
    /// The prefix every key is under (may be empty).
    pub prefix: String,
    /// Path-style addressing.
    pub path_style: bool,
}

/// A destination's credentials, opened for one call: the provider's own fields (`access_key`,
/// `secret_key`, …). Never shown.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DestinationSecrets(pub BTreeMap<String, String>);

impl DestinationSecrets {
    /// A field.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }
}

impl std::fmt::Debug for DestinationSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DestinationSecrets")
            .field("fields", &self.0.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

/// A provider's preset: what fills a destination's endpoint and addressing (decision 5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preset {
    /// Its id (`r2`).
    pub id: String,
    /// What people read.
    pub label: String,
    /// The endpoint, with `{region}`, `{account}` or `{host}` where the person fills one in (empty:
    /// typed in whole).
    pub endpoint: String,
    /// Path-style addressing.
    pub path_style: bool,
    /// The region when the preset has one fixed (`auto`).
    pub region: Option<String>,
}

/// A destination provider (`backup-s3`, …): opens destinations of its kind.
pub trait DestinationProvider: Send + Sync {
    /// The provider id a destination names (`s3`).
    fn id(&self) -> &'static str;

    /// Its presets.
    fn presets(&self) -> Vec<Preset> {
        Vec::new()
    }

    /// A destination over `config` and `secrets`.
    ///
    /// # Errors
    /// `Invalid` for a configuration it cannot use.
    fn open(
        &self,
        config: &DestinationConfig,
        secrets: &DestinationSecrets,
    ) -> Result<Arc<dyn BackupDestination>, BackupError>;
}

/// The destination providers, by id (each provider plugin registers its own).
#[derive(Clone, Default)]
pub struct BackupDestinations {
    inner: Arc<RwLock<BTreeMap<String, Arc<dyn DestinationProvider>>>>,
}

impl std::fmt::Debug for BackupDestinations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupDestinations")
            .field("providers", &self.ids())
            .finish()
    }
}

impl BackupDestinations {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a provider (replacing one with the same id).
    pub fn register(&self, provider: Arc<dyn DestinationProvider>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(provider.id().to_owned(), provider);
    }

    /// A provider by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn DestinationProvider>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// The registered ids, sorted.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Opens a destination with its provider.
    ///
    /// # Errors
    /// `Unsupported` for a provider not in this build; the provider's.
    pub fn open(
        &self,
        config: &DestinationConfig,
        secrets: &DestinationSecrets,
    ) -> Result<Arc<dyn BackupDestination>, BackupError> {
        self.get(&config.provider)
            .ok_or_else(|| {
                BackupError::Unsupported(format!(
                    "no destination provider `{}` in this build",
                    config.provider
                ))
            })?
            .open(config, secrets)
    }
}

/// Whether `part` is a key component: no `/`, not empty, not `.` or `..`.
fn component(part: &str) -> bool {
    !part.is_empty() && part != "." && part != ".." && !part.contains('/')
}

/// The key of a backup object (decision 17), relative to the destination's prefix:
/// `ever-backups/<workspace>/<resource>/<yyyy>/<mm>/<backup_id>.tar.zst.age`.
///
/// # Errors
/// `Invalid` for a part that is not a key component, or a month outside 1-12.
pub fn object_key(
    workspace: &str,
    resource: &str,
    year: i32,
    month: u8,
    backup_id: &str,
) -> Result<String, BackupError> {
    for part in [workspace, resource, backup_id] {
        if !component(part) {
            return Err(BackupError::Invalid(format!(
                "`{part}` is not a key component"
            )));
        }
    }
    if !(1..=12).contains(&month) || !(0..=9999).contains(&year) {
        return Err(BackupError::Invalid(format!("no month {year}-{month}")));
    }
    Ok(format!(
        "ever-backups/{workspace}/{resource}/{year:04}/{month:02}/{backup_id}.tar.zst.age"
    ))
}

/// The key of the manifest beside an object key: `….tar.zst.age` → `….json`.
#[must_use]
pub fn manifest_key(object_key: &str) -> String {
    object_key.strip_suffix(".tar.zst.age").map_or_else(
        || format!("{object_key}.json"),
        |base| format!("{base}.json"),
    )
}

#[cfg(test)]
mod tests;
