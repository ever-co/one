//! `backup-fs` — the backup destination provider `fs` (spec 036 / H15 decision 2): backup objects
//! as files in a directory on One's own disk (a self-hosted installation's default, constitution
//! VIII; One's instance backup there). A destination's `endpoint` is an absolute directory, its
//! `prefix` a subdirectory; keys are relative paths under them and never leave them.
//!
//! An upload is a directory `.uploads/<id>/` beside the objects: parts One writes are files
//! `part-NNNNN`, or a writer on this disk writes `object` there whole ([`UploadPlan::LocalPath`]);
//! completing it moves the result into place in one rename, so a reader never sees half an
//! object. There is no presigned URL: a download or a restore on a node streams through One.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use ever_one_backup_api::{
    BackupDestination, BackupDestinations, BackupError, ByteStream, DestinationConfig,
    DestinationProvider, DestinationSecrets, Health, IncompleteUpload, ObjectInfo, UploadPlan,
};
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginId, PluginManifest, PluginResult, Registrar, Registration,
};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("backup-fs"),
    name: "Backups on local disk",
    version: "0.1.0",
    description: "Backup objects as files in a directory on Ever One's own disk.",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// Where uploads in progress live, beside the objects (never listed as one).
const UPLOADS: &str = ".uploads";

/// The read size of a streamed object.
const CHUNK: usize = 1024 * 1024;

fn io_error(what: &str, e: &io::Error) -> BackupError {
    match e.kind() {
        io::ErrorKind::NotFound => BackupError::NotFound(what.to_owned()),
        io::ErrorKind::PermissionDenied => BackupError::Refused(format!("{what}: {e}")),
        _ => BackupError::Unreachable(format!("{what}: {e}")),
    }
}

/// A key as a relative path of normal components (never `..`, never absolute, never the uploads
/// directory).
fn relative(key: &str) -> Result<PathBuf, BackupError> {
    let path = PathBuf::from(key);
    let normal = path.components().all(|c| matches!(c, Component::Normal(_)));
    let first = path.components().next();
    if key.is_empty() || !normal || first == Some(Component::Normal(UPLOADS.as_ref())) {
        return Err(BackupError::Invalid(format!(
            "`{key}` is not an object key"
        )));
    }
    Ok(path)
}

/// An upload id: a ULID, as this provider hands them out.
fn upload_dir(root: &Path, upload_id: &str) -> Result<PathBuf, BackupError> {
    if upload_id.is_empty() || !upload_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(BackupError::NotFound(format!("upload {upload_id}")));
    }
    Ok(root.join(UPLOADS).join(upload_id))
}

/// Writes `bytes` to `path` through a sibling temporary file and a rename.
async fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let tmp = path.with_extension(format!("tmp-{}", ulid::Ulid::new()));
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await
}

/// A directory destination.
#[derive(Debug, Clone)]
pub struct FsDestination {
    root: PathBuf,
}

impl FsDestination {
    /// The destination at `root` (made when absent).
    #[must_use]
    pub const fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn object(&self, key: &str) -> Result<PathBuf, BackupError> {
        Ok(self.root.join(relative(key)?))
    }

    /// Every file under `dir` (the uploads directory left out), as keys.
    async fn walk(&self, dir: PathBuf, out: &mut Vec<ObjectInfo>) -> Result<(), BackupError> {
        let mut stack = vec![dir];
        while let Some(dir) = stack.pop() {
            let mut entries = match tokio::fs::read_dir(&dir).await {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_error("listing", &e)),
            };
            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| io_error("listing", &e))?
            {
                let path = entry.path();
                let kind = entry
                    .file_type()
                    .await
                    .map_err(|e| io_error("listing", &e))?;
                if kind.is_dir() {
                    if path != self.root.join(UPLOADS) {
                        stack.push(path);
                    }
                } else if kind.is_file() {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if name.contains(".tmp-") {
                        continue;
                    }
                    let size = entry
                        .metadata()
                        .await
                        .map_err(|e| io_error("listing", &e))?
                        .len();
                    if let Ok(rel) = path.strip_prefix(&self.root) {
                        let key = rel
                            .components()
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("/");
                        out.push(ObjectInfo { key, size });
                    }
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl BackupDestination for FsDestination {
    fn provider(&self) -> &'static str {
        "fs"
    }

    async fn check(&self) -> Result<Health, BackupError> {
        tokio::fs::create_dir_all(&self.root)
            .await
            .map_err(|e| io_error("the directory", &e))?;
        let probe = self.root.join(format!(".ever-probe-{}", ulid::Ulid::new()));
        let body = b"ever-backup-probe";
        tokio::fs::write(&probe, body)
            .await
            .map_err(|e| io_error("writing a probe", &e))?;
        let read = tokio::fs::read(&probe).await;
        let _ = tokio::fs::remove_file(&probe).await;
        let read = read.map_err(|e| io_error("reading the probe", &e))?;
        if read != body {
            return Err(BackupError::Unreachable(
                "the probe read back changed".into(),
            ));
        }
        Ok(Health::default())
    }

    async fn begin_upload(&self, key: &str, _part_size: u64) -> Result<UploadPlan, BackupError> {
        relative(key)?;
        let id = ulid::Ulid::new().to_string();
        let dir = upload_dir(&self.root, &id)?;
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| io_error("an upload", &e))?;
        tokio::fs::write(dir.join("key"), key)
            .await
            .map_err(|e| io_error("an upload", &e))?;
        Ok(UploadPlan::LocalPath {
            path: dir.join("object").to_string_lossy().into_owned(),
            upload_id: id,
        })
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        number: u32,
        bytes: Bytes,
    ) -> Result<(), BackupError> {
        let dir = upload_dir(&self.root, upload_id)?;
        let owner = tokio::fs::read_to_string(dir.join("key"))
            .await
            .map_err(|e| io_error(&format!("upload {upload_id}"), &e))?;
        if owner != key || number == 0 {
            return Err(BackupError::Invalid(format!(
                "part {number} of upload {upload_id} for `{key}`"
            )));
        }
        write_whole(&dir.join(format!("part-{number:05}")), &bytes)
            .await
            .map_err(|e| io_error("a part", &e))
    }

    async fn complete_upload(&self, key: &str, upload_id: &str) -> Result<u64, BackupError> {
        let target = self.object(key)?;
        let dir = upload_dir(&self.root, upload_id)?;
        let owner = tokio::fs::read_to_string(dir.join("key"))
            .await
            .map_err(|e| io_error(&format!("upload {upload_id}"), &e))?;
        if owner != key {
            return Err(BackupError::NotFound(format!("upload {upload_id}")));
        }
        let whole = dir.join("object");
        if tokio::fs::metadata(&whole).await.is_err() {
            // Parts from One: joined in order, each one numbered after the last.
            let mut out = tokio::fs::File::create(&whole)
                .await
                .map_err(|e| io_error("joining parts", &e))?;
            let mut number = 0_u32;
            loop {
                let part = dir.join(format!("part-{:05}", number + 1));
                match tokio::fs::read(&part).await {
                    Ok(bytes) => {
                        out.write_all(&bytes)
                            .await
                            .map_err(|e| io_error("joining parts", &e))?;
                        number += 1;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    Err(e) => return Err(io_error("joining parts", &e)),
                }
            }
            out.flush()
                .await
                .map_err(|e| io_error("joining parts", &e))?;
            if number == 0 {
                return Err(BackupError::Invalid("an upload without parts".into()));
            }
        }
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| io_error("the object's directory", &e))?;
        }
        tokio::fs::rename(&whole, &target)
            .await
            .map_err(|e| io_error("moving the object in place", &e))?;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::metadata(&target)
            .await
            .map(|m| m.len())
            .map_err(|e| io_error("the object", &e))
    }

    async fn abort_upload(&self, _key: &str, upload_id: &str) -> Result<(), BackupError> {
        let dir = upload_dir(&self.root, upload_id)?;
        match tokio::fs::remove_dir_all(&dir).await {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(io_error("an upload", &e)),
            _ => Ok(()),
        }
    }

    async fn list_incomplete_uploads(
        &self,
        prefix: &str,
    ) -> Result<Vec<IncompleteUpload>, BackupError> {
        let mut out = Vec::new();
        let mut entries = match tokio::fs::read_dir(self.root.join(UPLOADS)).await {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(io_error("uploads", &e)),
        };
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| io_error("uploads", &e))?
        {
            let id = entry.file_name().to_string_lossy().into_owned();
            if let Ok(key) = tokio::fs::read_to_string(entry.path().join("key")).await
                && key.starts_with(prefix)
            {
                out.push(IncompleteUpload { key, upload_id: id });
            }
        }
        Ok(out)
    }

    async fn put(&self, key: &str, bytes: Bytes) -> Result<(), BackupError> {
        write_whole(&self.object(key)?, &bytes)
            .await
            .map_err(|e| io_error(key, &e))
    }

    async fn head(&self, key: &str) -> Result<Option<u64>, BackupError> {
        match tokio::fs::metadata(self.object(key)?).await {
            Ok(m) if m.is_file() => Ok(Some(m.len())),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_error(key, &e)),
        }
    }

    async fn get_range(
        &self,
        key: &str,
        range: Option<(u64, u64)>,
    ) -> Result<ByteStream, BackupError> {
        let mut file = tokio::fs::File::open(self.object(key)?)
            .await
            .map_err(|e| io_error(key, &e))?;
        let len = file.metadata().await.map_err(|e| io_error(key, &e))?.len();
        let (start, end) = match range {
            None => (0, len.saturating_sub(1)),
            Some((start, end)) if start <= end && start < len => (start, end.min(len - 1)),
            Some((start, end)) => {
                return Err(BackupError::Invalid(format!(
                    "range {start}-{end} of {len} bytes"
                )));
            }
        };
        file.seek(io::SeekFrom::Start(start))
            .await
            .map_err(|e| io_error(key, &e))?;
        let left = if len == 0 { 0 } else { end - start + 1 };
        let what = key.to_owned();
        let stream =
            futures_util::stream::unfold((file, left, what), |(mut file, left, what)| async move {
                if left == 0 {
                    return None;
                }
                let want = usize::try_from(left).unwrap_or(CHUNK).min(CHUNK);
                let mut buf = vec![0_u8; want];
                match file.read(&mut buf).await {
                    Ok(0) => Some((
                        Err(BackupError::Unreachable(format!("`{what}` ended early"))),
                        (file, 0, what),
                    )),
                    Ok(n) => {
                        buf.truncate(n);
                        Some((Ok(Bytes::from(buf)), (file, left - n as u64, what)))
                    }
                    Err(e) => Some((Err(io_error(&what, &e)), (file, 0, what))),
                }
            });
        Ok(Box::pin(stream))
    }

    async fn presign_get(&self, _key: &str, _ttl: Duration) -> Result<String, BackupError> {
        Err(BackupError::Unsupported(
            "fs: no URLs; reads stream through Ever One".into(),
        ))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, BackupError> {
        let mut all = Vec::new();
        self.walk(self.root.clone(), &mut all).await?;
        all.retain(|o| o.key.starts_with(prefix) && !o.key.starts_with(".ever-probe-"));
        all.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(all)
    }

    async fn delete(&self, key: &str) -> Result<(), BackupError> {
        match tokio::fs::remove_file(self.object(key)?).await {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(io_error(key, &e)),
            _ => Ok(()),
        }
    }
}

/// The provider: a destination's `endpoint` is an absolute directory, its `prefix` a
/// subdirectory under it.
#[derive(Debug, Default)]
pub struct FsProvider;

impl DestinationProvider for FsProvider {
    fn id(&self) -> &'static str {
        "fs"
    }

    fn open(
        &self,
        config: &DestinationConfig,
        _secrets: &DestinationSecrets,
    ) -> Result<Arc<dyn BackupDestination>, BackupError> {
        let dir = config
            .endpoint
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| {
                BackupError::Invalid("an fs destination's endpoint is an absolute directory".into())
            })?;
        let root = if config.prefix.trim_matches('/').is_empty() {
            dir
        } else {
            dir.join(relative(config.prefix.trim_matches('/'))?)
        };
        Ok(Arc::new(FsDestination::new(root)))
    }
}

/// The plugin: registers the `fs` provider.
#[derive(Debug, Default)]
pub struct FsBackupPlugin;

impl FsBackupPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for FsBackupPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        if let Some(destinations) = cx.resources().get::<BackupDestinations>() {
            destinations.register(Arc::new(FsProvider));
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests;
