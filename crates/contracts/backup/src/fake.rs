//! An in-memory destination (constitution I): the whole [`BackupDestination`] contract with no
//! I/O, for the `backups` plugin's tests and the `backup-fake` provider. Test hooks change what it
//! holds behind the catalogue's back (an object deleted or a byte flipped, scenario 2 and A-H15-3),
//! and it can be made to refuse every call (scenario 6).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;

use crate::{
    BackupDestination, BackupError, ByteStream, DestinationConfig, DestinationProvider,
    DestinationSecrets, Health, IncompleteUpload, ObjectInfo, UploadPlan,
};

#[derive(Debug, Default)]
struct Upload {
    key: String,
    parts: BTreeMap<u32, Bytes>,
}

#[derive(Debug, Default)]
struct State {
    objects: BTreeMap<String, Bytes>,
    uploads: BTreeMap<String, Upload>,
}

/// An in-memory destination. Clones share what it holds.
#[derive(Debug, Clone, Default)]
pub struct FakeDestination {
    state: Arc<Mutex<State>>,
    refusing: Arc<AtomicBool>,
    next: Arc<AtomicU64>,
}

impl FakeDestination {
    /// An empty destination.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn up(&self) -> Result<(), BackupError> {
        if self.refusing.load(Ordering::Relaxed) {
            Err(BackupError::Refused(
                "the fake destination refuses its credentials".into(),
            ))
        } else {
            Ok(())
        }
    }

    /// Refuses every call from now on (`true`), as revoked credentials would; `false` undoes it.
    pub fn refuse(&self, on: bool) {
        self.refusing.store(on, Ordering::Relaxed);
    }

    /// Deletes an object behind the catalogue's back.
    pub fn lose(&self, key: &str) {
        self.state().objects.remove(key);
    }

    /// Flips one bit of an object at `offset`.
    pub fn flip(&self, key: &str, offset: usize) {
        let mut state = self.state();
        if let Some(object) = state.objects.get_mut(key) {
            let mut bytes = object.to_vec();
            if let Some(b) = bytes.get_mut(offset) {
                *b ^= 0x01;
            }
            *object = Bytes::from(bytes);
        }
    }

    /// An object's bytes, as held.
    #[must_use]
    pub fn object(&self, key: &str) -> Option<Bytes> {
        self.state().objects.get(key).cloned()
    }
}

fn chunked(bytes: &[u8]) -> ByteStream {
    let chunks: Vec<Result<Bytes, BackupError>> = bytes
        .chunks(64 * 1024)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    Box::pin(futures_util::stream::iter(chunks))
}

#[async_trait]
impl BackupDestination for FakeDestination {
    fn provider(&self) -> &'static str {
        "fake"
    }

    async fn check(&self) -> Result<Health, BackupError> {
        self.up()?;
        Ok(Health {
            versioning: Some(false),
            object_lock_days: None,
            clock_skew_s: Some(0),
        })
    }

    async fn begin_upload(&self, key: &str, _part_size: u64) -> Result<UploadPlan, BackupError> {
        self.up()?;
        let id = format!("up-{}", self.next.fetch_add(1, Ordering::Relaxed));
        self.state().uploads.insert(
            id.clone(),
            Upload {
                key: key.to_owned(),
                ..Upload::default()
            },
        );
        Ok(UploadPlan::Direct { upload_id: id })
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        number: u32,
        bytes: Bytes,
    ) -> Result<(), BackupError> {
        self.up()?;
        let mut state = self.state();
        let upload = state
            .uploads
            .get_mut(upload_id)
            .filter(|u| u.key == key)
            .ok_or_else(|| BackupError::NotFound(format!("upload {upload_id}")))?;
        if number == 0 {
            return Err(BackupError::Invalid("parts are numbered from 1".into()));
        }
        upload.parts.insert(number, bytes);
        Ok(())
    }

    async fn complete_upload(&self, key: &str, upload_id: &str) -> Result<u64, BackupError> {
        self.up()?;
        let mut state = self.state();
        let upload = state
            .uploads
            .remove(upload_id)
            .filter(|u| u.key == key)
            .ok_or_else(|| BackupError::NotFound(format!("upload {upload_id}")))?;
        if upload.parts.is_empty() {
            return Err(BackupError::Invalid("an upload without parts".into()));
        }
        let mut object = Vec::new();
        for (expected, (number, part)) in (1_u32..).zip(upload.parts) {
            if number != expected {
                return Err(BackupError::Invalid(format!("part {expected} is missing")));
            }
            object.extend_from_slice(&part);
        }
        let size = object.len() as u64;
        state.objects.insert(key.to_owned(), Bytes::from(object));
        Ok(size)
    }

    async fn abort_upload(&self, _key: &str, upload_id: &str) -> Result<(), BackupError> {
        self.up()?;
        self.state().uploads.remove(upload_id);
        Ok(())
    }

    async fn list_incomplete_uploads(
        &self,
        prefix: &str,
    ) -> Result<Vec<IncompleteUpload>, BackupError> {
        self.up()?;
        Ok(self
            .state()
            .uploads
            .iter()
            .filter(|(_, u)| u.key.starts_with(prefix))
            .map(|(id, u)| IncompleteUpload {
                key: u.key.clone(),
                upload_id: id.clone(),
            })
            .collect())
    }

    async fn put(&self, key: &str, bytes: Bytes) -> Result<(), BackupError> {
        self.up()?;
        self.state().objects.insert(key.to_owned(), bytes);
        Ok(())
    }

    async fn head(&self, key: &str) -> Result<Option<u64>, BackupError> {
        self.up()?;
        Ok(self.state().objects.get(key).map(|b| b.len() as u64))
    }

    async fn get_range(
        &self,
        key: &str,
        range: Option<(u64, u64)>,
    ) -> Result<ByteStream, BackupError> {
        self.up()?;
        let object = self
            .state()
            .objects
            .get(key)
            .cloned()
            .ok_or_else(|| BackupError::NotFound(key.to_owned()))?;
        let bytes = match range {
            None => object,
            Some((start, end)) => {
                let len = object.len() as u64;
                if start > end || start >= len {
                    return Err(BackupError::Invalid(format!(
                        "range {start}-{end} of {len} bytes"
                    )));
                }
                let end = end.min(len - 1);
                let (start, end) = (
                    usize::try_from(start).unwrap_or(usize::MAX),
                    usize::try_from(end).unwrap_or(usize::MAX),
                );
                object.slice(start..=end)
            }
        };
        Ok(chunked(&bytes))
    }

    async fn presign_get(&self, key: &str, _ttl: Duration) -> Result<String, BackupError> {
        self.up()?;
        Ok(format!("fake://{key}"))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, BackupError> {
        self.up()?;
        Ok(self
            .state()
            .objects
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, b)| ObjectInfo {
                key: k.clone(),
                size: b.len() as u64,
            })
            .collect())
    }

    async fn delete(&self, key: &str) -> Result<(), BackupError> {
        self.up()?;
        self.state().objects.remove(key);
        Ok(())
    }
}

/// The fake provider: every destination it opens with the same id shares one store, so a test
/// reaches what a plugin wrote through [`FakeProvider::destination`]. A destination opened with
/// the access key `denied` refuses every call, as revoked credentials would.
#[derive(Debug, Clone, Default)]
pub struct FakeProvider {
    stores: Arc<Mutex<BTreeMap<String, FakeDestination>>>,
}

impl FakeProvider {
    /// A provider with no destinations yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The destination `id` (made on first ask).
    #[must_use]
    pub fn destination(&self, id: &str) -> FakeDestination {
        self.stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id.to_owned())
            .or_default()
            .clone()
    }
}

impl DestinationProvider for FakeProvider {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn open(
        &self,
        config: &DestinationConfig,
        secrets: &DestinationSecrets,
    ) -> Result<Arc<dyn BackupDestination>, BackupError> {
        let destination = self.destination(&config.id);
        if secrets.get("access_key") == Some("denied") {
            destination.refuse(true);
        }
        Ok(Arc::new(destination))
    }
}
