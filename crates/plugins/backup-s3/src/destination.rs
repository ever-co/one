//! A bucket as a [`BackupDestination`]: keys under the destination's prefix, uploads from nodes
//! through presigned part URLs (decision 6), One's own parts through the client.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use ever_one_backup_api::{
    BackupDestination, BackupError, ByteStream, Health, IncompleteUpload, ObjectInfo, PartUrl,
    UploadPlan, streamed_copy,
};
use ever_one_s3::{Client, S3Error};

/// S3's smallest part but the last.
pub const MIN_PART: u64 = 5 * 1024 * 1024;

/// S3's largest part.
pub const MAX_PART: u64 = 5 * 1024 * 1024 * 1024;

/// S3's largest part number.
pub const MAX_PARTS: u32 = 10_000;

/// The largest object `CopyObject` copies in one call; a larger one is copied part by part.
pub const MAX_SERVER_COPY: u64 = 5 * 1024 * 1024 * 1024;

/// How long a presigned part URL lasts (decision 6: one run's keys, for 6 h).
pub const PART_URL_TTL: Duration = Duration::from_hours(6);

/// Part URLs in an upload's first batch (more come from `part_urls` as the upload grows).
pub const URL_BATCH: u32 = 16;

/// The most part URLs one call hands out.
pub const MAX_URL_BATCH: u32 = 1000;

/// SigV4's longest presigned URL.
pub const MAX_PRESIGN: Duration = Duration::from_hours(7 * 24);

/// What a failed store call becomes: a refusal stays a refusal, the rest may pass.
fn store(e: S3Error) -> BackupError {
    if e.1 {
        BackupError::Refused(e.0)
    } else {
        BackupError::Unreachable(e.0)
    }
}

/// A key or a prefix: relative, no empty, `.` or `..` segment, no backslash or control character
/// (`allow_empty` for a prefix).
pub(crate) fn checked(key: &str, allow_empty: bool) -> Result<&str, BackupError> {
    let bad = || BackupError::Invalid(format!("`{key}` is not an object key"));
    if key.is_empty() {
        return if allow_empty { Ok(key) } else { Err(bad()) };
    }
    let body = if allow_empty {
        key.strip_suffix('/').unwrap_or(key)
    } else {
        key
    };
    if key.len() > 1024
        || key.contains('\\')
        || key.chars().any(char::is_control)
        || body
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err(bad());
    }
    Ok(key)
}

/// A bucket under a prefix.
pub struct S3Destination {
    client: Client,
    /// Empty, or ending with `/`.
    prefix: String,
}

impl std::fmt::Debug for S3Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Destination")
            .field("client", &self.client)
            .field("prefix", &self.prefix)
            .finish()
    }
}

impl S3Destination {
    /// The destination over `client` under `prefix` (`team/backups`; empty for the bucket's root).
    ///
    /// # Errors
    /// `Invalid` for a prefix that is not a relative path.
    pub fn new(client: Client, prefix: &str) -> Result<Self, BackupError> {
        let trimmed = prefix.trim_matches('/');
        let prefix = if trimmed.is_empty() {
            String::new()
        } else {
            format!("{}/", checked(trimmed, false)?)
        };
        Ok(Self { client, prefix })
    }

    fn full(&self, key: &str) -> Result<String, BackupError> {
        Ok(format!("{}{}", self.prefix, checked(key, false)?))
    }

    fn relative(&self, key: &str) -> Option<String> {
        key.strip_prefix(&self.prefix).map(str::to_owned)
    }

    fn urls(
        &self,
        full: &str,
        upload_id: &str,
        first: u32,
        count: u32,
    ) -> Result<Vec<PartUrl>, BackupError> {
        let last = first.checked_add(count.saturating_sub(1));
        if first == 0 || count == 0 || count > MAX_URL_BATCH || last.is_none_or(|l| l > MAX_PARTS) {
            return Err(BackupError::Invalid(format!(
                "parts {first} and {count} after it (parts are 1 to {MAX_PARTS}, at most {MAX_URL_BATCH} at once)"
            )));
        }
        (first..first + count)
            .map(|number| {
                self.client
                    .presign_part(full, upload_id, number, PART_URL_TTL)
                    .map(|url| PartUrl { number, url })
                    .map_err(store)
            })
            .collect()
    }

    /// Removes the probe and, on a bucket that keeps versions, every version of it.
    async fn forget(&self, full: &str) {
        let _ = self.client.delete(full).await;
        if let Ok(versions) = self.client.list_versions(full).await {
            for v in versions.iter().filter(|v| v.key == full) {
                let _ = self.client.delete_version(full, &v.version_id).await;
            }
        }
    }
}

#[async_trait]
impl BackupDestination for S3Destination {
    fn provider(&self) -> &'static str {
        "s3"
    }

    async fn check(&self) -> Result<Health, BackupError> {
        let full = format!("{}.ever-probe-{}", self.prefix, ulid::Ulid::new());
        let body = Bytes::from_static(b"ever-backup-probe");
        self.client.put(&full, body.clone()).await.map_err(store)?;
        let read = async {
            let r = self.client.get(&full).await?;
            r.bytes()
                .await
                .map_err(|e| S3Error::new(format!("reading the probe: {}", e.without_url())))
        }
        .await;
        self.forget(&full).await;
        if read.map_err(store)? != body {
            return Err(BackupError::Unreachable(
                "the probe read back changed".into(),
            ));
        }
        let facts = self.client.bucket_facts().await.map_err(store)?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        Ok(Health {
            versioning: facts.versioning,
            object_lock_days: facts.object_lock_days,
            clock_skew_s: facts.server_time.map(|t| t - now),
        })
    }

    async fn begin_upload(&self, key: &str, part_size: u64) -> Result<UploadPlan, BackupError> {
        if !(MIN_PART..=MAX_PART).contains(&part_size) {
            return Err(BackupError::Invalid(format!(
                "a part of {part_size} bytes (S3 takes 5 MiB to 5 GiB)"
            )));
        }
        let full = self.full(key)?;
        let upload_id = self.client.create_multipart(&full).await.map_err(store)?;
        let urls = match self.urls(&full, &upload_id, 1, URL_BATCH) {
            Ok(urls) => urls,
            Err(e) => {
                self.client.abort_multipart(&full, &upload_id).await;
                return Err(e);
            }
        };
        Ok(UploadPlan::PartUrls {
            upload_id,
            part_size,
            urls,
        })
    }

    async fn part_urls(
        &self,
        key: &str,
        upload_id: &str,
        first: u32,
        count: u32,
    ) -> Result<Vec<PartUrl>, BackupError> {
        self.urls(&self.full(key)?, upload_id, first, count)
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        number: u32,
        bytes: Bytes,
    ) -> Result<(), BackupError> {
        if !(1..=MAX_PARTS).contains(&number) {
            return Err(BackupError::Invalid(format!(
                "part {number} (parts are 1 to {MAX_PARTS})"
            )));
        }
        self.client
            .upload_part(&self.full(key)?, upload_id, number, bytes)
            .await
            .map(|_| ())
            .map_err(store)
    }

    async fn complete_upload(&self, key: &str, upload_id: &str) -> Result<u64, BackupError> {
        let full = self.full(key)?;
        // The parts as the store holds them, whoever uploaded them (a node through its URLs).
        let parts = self
            .client
            .list_parts(&full, upload_id)
            .await
            .map_err(store)?;
        if parts.is_empty() {
            return Err(BackupError::Invalid("an upload without parts".into()));
        }
        self.client
            .complete_multipart(&full, upload_id, &parts)
            .await
            .map_err(store)?;
        self.client
            .head(&full)
            .await
            .map_err(store)?
            .ok_or_else(|| BackupError::Unreachable(format!("`{key}` is absent once completed")))
    }

    async fn abort_upload(&self, key: &str, upload_id: &str) -> Result<(), BackupError> {
        self.client
            .abort_multipart(&self.full(key)?, upload_id)
            .await;
        Ok(())
    }

    async fn list_incomplete_uploads(
        &self,
        prefix: &str,
    ) -> Result<Vec<IncompleteUpload>, BackupError> {
        let full = format!("{}{}", self.prefix, checked(prefix, true)?);
        Ok(self
            .client
            .list_multipart(&full)
            .await
            .map_err(store)?
            .into_iter()
            .filter_map(|(key, upload_id)| {
                self.relative(&key)
                    .map(|key| IncompleteUpload { key, upload_id })
            })
            .collect())
    }

    async fn put(&self, key: &str, bytes: Bytes) -> Result<(), BackupError> {
        self.client
            .put(&self.full(key)?, bytes)
            .await
            .map_err(store)
    }

    async fn head(&self, key: &str) -> Result<Option<u64>, BackupError> {
        self.client.head(&self.full(key)?).await.map_err(store)
    }

    async fn get_range(
        &self,
        key: &str,
        range: Option<(u64, u64)>,
    ) -> Result<ByteStream, BackupError> {
        let full = self.full(key)?;
        let response = match range {
            None => self.client.get(&full).await,
            Some((start, end)) if start <= end => self.client.get_range(&full, start, end).await,
            Some((start, end)) => {
                return Err(BackupError::Invalid(format!("range {start}-{end}")));
            }
        };
        let response = match response {
            Ok(r) => r,
            // A 404 is not a refusal; an absent object is `NotFound`, the rest may pass.
            Err(e) if !e.1 && matches!(self.client.head(&full).await, Ok(None)) => {
                return Err(BackupError::NotFound(key.to_owned()));
            }
            Err(e) => return Err(store(e)),
        };
        let what = key.to_owned();
        let stream = futures_util::stream::unfold(Some(response), move |state| {
            let what = what.clone();
            async move {
                let mut response = state?;
                match response.chunk().await {
                    Ok(Some(bytes)) => Some((Ok(bytes), Some(response))),
                    Ok(None) => None,
                    Err(e) => Some((
                        Err(BackupError::Unreachable(format!(
                            "reading `{what}`: {}",
                            e.without_url()
                        ))),
                        None,
                    )),
                }
            }
        });
        Ok(Box::pin(stream))
    }

    async fn presign_get(&self, key: &str, ttl: Duration) -> Result<String, BackupError> {
        if ttl.is_zero() || ttl > MAX_PRESIGN {
            return Err(BackupError::Invalid(
                "a URL lasts more than nothing and at most 7 days".into(),
            ));
        }
        self.client
            .presign_get(&self.full(key)?, ttl)
            .map_err(store)
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, BackupError> {
        let full = format!("{}{}", self.prefix, checked(prefix, true)?);
        let mut out: Vec<ObjectInfo> = self
            .client
            .list(&full)
            .await
            .map_err(store)?
            .into_iter()
            .filter_map(|o| {
                self.relative(&o.key)
                    .map(|key| ObjectInfo { key, size: o.size })
            })
            .collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    async fn delete(&self, key: &str) -> Result<(), BackupError> {
        self.client.delete(&self.full(key)?).await.map_err(store)
    }

    async fn copy_from(
        &self,
        source: &dyn BackupDestination,
        from_key: &str,
        to_key: &str,
    ) -> Result<(), BackupError> {
        // Within this destination, the store copies (up to its limit); else through One.
        if std::ptr::addr_eq(
            std::ptr::from_ref::<dyn BackupDestination>(source),
            std::ptr::from_ref::<Self>(self),
        ) {
            let from = self.full(from_key)?;
            let size = self
                .client
                .head(&from)
                .await
                .map_err(store)?
                .ok_or_else(|| BackupError::NotFound(from_key.to_owned()))?;
            if size <= MAX_SERVER_COPY {
                return self
                    .client
                    .copy(&from, &self.full(to_key)?)
                    .await
                    .map_err(store);
            }
        }
        streamed_copy(source, from_key, self, to_key).await
    }
}
