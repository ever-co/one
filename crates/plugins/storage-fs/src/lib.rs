//! `storage-fs` — object storage on the local disk (the self-host default).
//!
//! Config `{"root": "..."}` or `ONE_STORAGE_DIR` (default `./data/storage`). Objects whose key
//! starts with `public/` are served at `GET /v1/storage-fs/public/<rest>` with a long cache and
//! `nosniff`; nothing else is reachable over HTTP. Writes go to a temp file and are renamed into
//! place, so a reader never sees half an object. The content type is stored beside each object.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ever_one_core::OneError;
use ever_one_http_api::{HttpSurface, PublicUrl};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_storage_api::{
    Storage, Storages, Stored, max_bytes_for, max_file_bytes_for, valid_key,
};
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("storage-fs"),
    name: "Local file storage",
    version: "0.1.0",
    description: "Objects on the local disk; public/ keys served over HTTP.",
    capabilities: &[Capability::Storage, Capability::PluginRoute],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_STORAGE_DIR"],
    storage: &[],
};

/// The store.
#[derive(Clone)]
pub struct FsStorage {
    root: PathBuf,
    public_base: String,
}

#[allow(clippy::needless_pass_by_value, reason = "used as a map_err adapter")]
fn io(e: std::io::Error) -> OneError {
    OneError::Upstream {
        service: "storage-fs".into(),
        message: e.to_string(),
    }
}

impl FsStorage {
    /// A store rooted at `root`, whose `public/` objects are served under `public_base`.
    #[must_use]
    pub fn new(root: PathBuf, public_base: impl Into<String>) -> Self {
        Self {
            root,
            public_base: public_base.into(),
        }
    }

    fn path(&self, key: &str) -> Result<PathBuf, OneError> {
        if !valid_key(key) {
            return Err(OneError::invalid(format!("invalid storage key `{key}`")));
        }
        Ok(self.root.join(key))
    }
}

#[async_trait]
impl Storage for FsStorage {
    fn id(&self) -> &'static str {
        "fs"
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> Result<Stored, OneError> {
        if bytes.len() > max_bytes_for(key) {
            return Err(OneError::invalid("that file is too large"));
        }
        let path = self.path(key)?;
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await.map_err(io)?;
        }
        let tmp = path.with_extension(format!("tmp-{}", ulid::Ulid::new()));
        let size = bytes.len();
        tokio::fs::write(&tmp, bytes).await.map_err(io)?;
        tokio::fs::write(meta(&path), content_type)
            .await
            .map_err(io)?;
        tokio::fs::rename(&tmp, &path).await.map_err(io)?;
        Ok(Stored {
            key: key.to_owned(),
            size,
            content_type: content_type.to_owned(),
            public_url: key
                .strip_prefix("public/")
                .map(|rest| format!("{}/v1/storage-fs/public/{rest}", self.public_base)),
        })
    }

    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, String)>, OneError> {
        let path = self.path(key)?;
        match tokio::fs::read(&path).await {
            Ok(bytes) => {
                let content_type = tokio::fs::read_to_string(meta(&path))
                    .await
                    .unwrap_or_else(|_| "application/octet-stream".into());
                Ok(Some((bytes, content_type)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io(e)),
        }
    }

    async fn open_file(&self, key: &str) -> Result<Option<tokio::fs::File>, OneError> {
        match tokio::fs::File::open(self.path(key)?).await {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io(e)),
        }
    }

    async fn delete(&self, key: &str) -> Result<(), OneError> {
        let path = self.path(key)?;
        for p in [path.clone(), meta(&path)] {
            match tokio::fs::remove_file(&p).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io(e)),
            }
        }
        Ok(())
    }

    /// A copy on the same disk: nothing is held in memory.
    async fn put_file(
        &self,
        key: &str,
        source: &Path,
        content_type: &str,
    ) -> Result<Stored, OneError> {
        let len = tokio::fs::metadata(source).await.map_err(io)?.len();
        if len > max_file_bytes_for(key) {
            return Err(OneError::invalid("that file is too large"));
        }
        let path = self.path(key)?;
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await.map_err(io)?;
        }
        let tmp = path.with_extension(format!("tmp-{}", ulid::Ulid::new()));
        let copied = tokio::fs::copy(source, &tmp).await.map_err(io)?;
        tokio::fs::write(meta(&path), content_type)
            .await
            .map_err(io)?;
        tokio::fs::rename(&tmp, &path).await.map_err(io)?;
        Ok(Stored {
            key: key.to_owned(),
            size: usize::try_from(copied).unwrap_or(usize::MAX),
            content_type: content_type.to_owned(),
            public_url: key
                .strip_prefix("public/")
                .map(|rest| format!("{}/v1/storage-fs/public/{rest}", self.public_base)),
        })
    }

    async fn get_file(&self, key: &str, target: &Path) -> Result<Option<u64>, OneError> {
        let path = self.path(key)?;
        match tokio::fs::copy(&path, target).await {
            Ok(n) => Ok(Some(n)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // `copy` may have created nothing, or the target only: an absent object writes
                // no file.
                if tokio::fs::try_exists(&path).await.map_err(io)? {
                    Err(io(e))
                } else {
                    Ok(None)
                }
            }
            Err(e) => Err(io(e)),
        }
    }

    async fn size(&self, key: &str) -> Result<Option<u64>, OneError> {
        let path = self.path(key)?;
        match tokio::fs::metadata(&path).await {
            Ok(m) => Ok(Some(m.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io(e)),
        }
    }
}

fn meta(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".content-type");
    path.with_file_name(name)
}

/// The plugin.
#[derive(Default)]
pub struct FsStoragePlugin {
    storage: OnceLock<FsStorage>,
}

impl FsStoragePlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for FsStoragePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let root = cx
            .config()
            .get("root")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .or_else(|| {
                ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_STORAGE_DIR")
                    .ok()
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| PathBuf::from("data/storage"));
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| PluginError::init(MANIFEST.id, format!("{}: {e}", root.display())))?;
        let storage = FsStorage {
            root,
            public_base: cx
                .resources()
                .get::<PublicUrl>()
                .map(|u| u.0.trim_end_matches('/').to_owned())
                .unwrap_or_default(),
        };
        cx.resources()
            .require::<Storages>(MANIFEST.id)?
            .register(Arc::new(storage.clone()));
        let _ = self.storage.set(storage);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for FsStoragePlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(storage) = self.storage.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/public/{*rest}", get(public))
            .with_state(storage)
    }
}

async fn public(State(storage): State<FsStorage>, UrlPath(rest): UrlPath<String>) -> Response {
    let key = format!("public/{rest}");
    match storage.get(&key).await {
        Ok(Some((bytes, content_type))) => {
            let mut response = bytes.into_response();
            let headers = response.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&content_type) {
                headers.insert(CONTENT_TYPE, v);
            }
            headers.insert(
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
            response
        }
        Ok(None) | Err(OneError::Invalid(_)) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]
    use ever_one_storage_api::Storage;

    use super::FsStorage;

    #[tokio::test]
    async fn passes_the_storage_conformance_suite() {
        let root = std::env::temp_dir().join(format!("one-fs-{}", ulid::Ulid::new()));
        let store = FsStorage::new(root, "http://localhost:8970");
        let prefix = format!(
            "conformance/{}",
            ulid::Ulid::new().to_string().to_lowercase()
        );
        ever_one_storage_api::conformance(&store, &prefix)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
    }

    #[tokio::test]
    async fn objects_round_trip_and_keys_cannot_escape() {
        let dir = std::env::temp_dir().join(format!("one-fs-{}", ulid::Ulid::new()));
        let s = FsStorage {
            root: dir.clone(),
            public_base: "http://x".into(),
        };
        let stored = s
            .put("public/a/b.png", vec![1, 2, 3], "image/png")
            .await
            .unwrap();
        assert_eq!(
            stored.public_url.as_deref(),
            Some("http://x/v1/storage-fs/public/a/b.png")
        );
        assert_eq!(
            s.get("public/a/b.png").await.unwrap(),
            Some((vec![1, 2, 3], "image/png".into()))
        );
        assert!(s.put("../escape", vec![], "x").await.is_err());
        assert!(s.open_file("../escape").await.is_err());
        let file = s.open_file("public/a/b.png").await.unwrap().unwrap();
        assert_eq!(file.metadata().await.unwrap().len(), 3);
        drop(file);
        s.delete("public/a/b.png").await.unwrap();
        assert_eq!(s.get("public/a/b.png").await.unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
