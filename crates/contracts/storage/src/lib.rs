//! `ever-one-storage-api` — the object-storage contract (avatars, uploads, exports).
//!
//! `storage-fs` (local disk, the self-host default) and `storage-s3` implement [`Storage`] and
//! register into [`Storages`]. Keys are plugin-namespaced paths (`account/avatars/<id>.png`); a key
//! under `public/` may be served to anyone, everything else only through the plugin that owns it.
//!
//! Small objects travel in memory ([`Storage::put`], [`Storage::get`]). Large ones (source
//! archives under `uploads/`, spec 029 decision 26) travel as local files
//! ([`Storage::put_file`], [`Storage::get_file`]), which a store streams where it can, and a
//! store that can presign hands a client a URL to `PUT` to directly ([`Storage::presign_put`]).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use serde::Serialize;

/// The most a single object may hold (uploads are streamed nowhere; they are small by design).
pub const MAX_OBJECT_BYTES: usize = 8 * 1024 * 1024;

/// The most a build artifact (a render bundle, under `artifacts/`) may hold.
pub const MAX_ARTIFACT_BYTES: usize = 256 * 1024 * 1024;

/// The size limit for `key`: artifacts and a team's daily audit export (`audit/`, spec 044 /
/// H23 decision 24) may be larger than everything else.
#[must_use]
pub fn max_bytes_for(key: &str) -> usize {
    if key.starts_with("artifacts/") || key.starts_with("audit/") {
        MAX_ARTIFACT_BYTES
    } else {
        MAX_OBJECT_BYTES
    }
}

/// The most an object under `uploads/` may hold (spec 029 decision 26): a normalised source
/// archive of at most 2 GiB of files, with room for its entries' headers.
pub const MAX_UPLOAD_BYTES: u64 = (2 << 30) + (256 << 20);

/// The size limit for `key` when it is written from a file ([`Storage::put_file`]): uploads may
/// be larger than anything held in memory.
#[must_use]
pub fn max_file_bytes_for(key: &str) -> u64 {
    if key.starts_with("uploads/") {
        MAX_UPLOAD_BYTES
    } else {
        max_bytes_for(key) as u64
    }
}

/// A URL a client uploads one object to, without passing through the platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PresignedPut {
    /// The URL (it carries its own signature: treat it as a secret until it expires).
    pub url: String,
    /// The headers the request must carry exactly (`content-length`, `content-type`).
    pub headers: BTreeMap<String, String>,
    /// Seconds it stays valid.
    pub expires_in_s: u64,
}

fn io_error(e: &std::io::Error) -> OneError {
    OneError::internal(format!("storage: {e}"))
}

/// A stored object's metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stored {
    /// The key.
    pub key: String,
    /// Bytes.
    pub size: usize,
    /// MIME type.
    pub content_type: String,
    /// A URL the browser can load it from, for `public/` keys.
    pub public_url: Option<String>,
}

/// An object store.
#[async_trait]
pub trait Storage: Send + Sync {
    /// Stable id (`fs`, `s3`).
    fn id(&self) -> &str;

    /// Writes (or replaces) an object.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a bad key or an object over [`MAX_OBJECT_BYTES`]; storage failures.
    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> Result<Stored, OneError>;

    /// Reads an object: `(bytes, content type)`, `None` when absent.
    ///
    /// # Errors
    /// Storage failures.
    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, String)>, OneError>;

    /// Deletes an object (absent is fine).
    ///
    /// # Errors
    /// Storage failures.
    async fn delete(&self, key: &str) -> Result<(), OneError>;

    /// Writes (or replaces) an object from the local file at `path`, at most
    /// [`max_file_bytes_for`] bytes. The default reads the file into memory and calls
    /// [`Storage::put`] (and so keeps that call's limit); a store that can stream overrides it.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a bad key or a file over the limit; I/O and storage failures.
    async fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
    ) -> Result<Stored, OneError> {
        let len = tokio::fs::metadata(path)
            .await
            .map_err(|e| io_error(&e))?
            .len();
        if len > max_file_bytes_for(key) {
            return Err(OneError::invalid("object too large"));
        }
        let bytes = tokio::fs::read(path).await.map_err(|e| io_error(&e))?;
        self.put(key, bytes, content_type).await
    }

    /// Copies an object into the local file at `path` (created or replaced): its size, `None`
    /// when the object is absent (no file is written then). The default reads the object into
    /// memory; a store that can stream overrides it.
    ///
    /// # Errors
    /// I/O and storage failures.
    async fn get_file(&self, key: &str, path: &Path) -> Result<Option<u64>, OneError> {
        let Some((bytes, _)) = self.get(key).await? else {
            return Ok(None);
        };
        tokio::fs::write(path, &bytes)
            .await
            .map_err(|e| io_error(&e))?;
        Ok(Some(bytes.len() as u64))
    }

    /// An object's size in bytes, `None` when it is absent. The default reads it.
    ///
    /// # Errors
    /// Storage failures.
    async fn size(&self, key: &str) -> Result<Option<u64>, OneError> {
        Ok(self.get(key).await?.map(|(b, _)| b.len() as u64))
    }

    /// Read-only URL for this object until `ttl` elapses. Treat it as a credential.
    /// A local store cannot presign and returns `None`.
    ///
    /// # Errors
    /// Invalid key, unsupported duration or signing failure.
    async fn presign_get(&self, key: &str, ttl: Duration) -> Result<Option<String>, OneError> {
        let _ = (key, ttl);
        Ok(None)
    }

    /// A read-only local file for streaming, or `None` if missing or not a local store.
    ///
    /// # Errors
    /// Invalid key or storage failure.
    async fn open_file(&self, key: &str) -> Result<Option<tokio::fs::File>, OneError> {
        let _ = key;
        Ok(None)
    }

    /// A URL a client may `PUT` exactly `length` bytes of `content_type` to as `key`, valid for
    /// `ttl`; `None` when the store cannot presign (the default: a local disk has no address of
    /// its own).
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a bad key or a length over [`max_file_bytes_for`].
    async fn presign_put(
        &self,
        key: &str,
        content_type: &str,
        length: u64,
        ttl: Duration,
    ) -> Result<Option<PresignedPut>, OneError> {
        let _ = (key, content_type, length, ttl);
        Ok(None)
    }
}

/// A bucket a customer names with keys of its own (spec 044 / H23: a team's audit export). It is
/// opened for each use ([`Storages::open`]), never registered as an installation store.
#[derive(Clone)]
pub struct Bucket {
    /// The S3-compatible endpoint (`https://s3.eu-central-1.amazonaws.com`,
    /// `https://<account>.r2.cloudflarestorage.com`).
    pub endpoint: String,
    /// The signing region.
    pub region: String,
    /// The bucket.
    pub bucket: String,
    /// Prepended to every key (empty, or ending with `/`).
    pub prefix: String,
    /// Address the bucket in the path rather than in the host name.
    pub path_style: bool,
    /// The access key id.
    pub access_key: String,
    /// Its secret.
    pub secret_key: String,
    /// Private and loopback addresses may be reached: only on an installation that answers on
    /// loopback (development and tests). Otherwise the endpoint must resolve to public addresses.
    pub allow_private: bool,
}

impl std::fmt::Debug for Bucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bucket")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("path_style", &self.path_style)
            .field("access_key", &self.access_key)
            .field("allow_private", &self.allow_private)
            .finish_non_exhaustive()
    }
}

/// Opens a customer's [`Bucket`] as a store (`storage-s3` provides it).
pub trait BucketOpener: Send + Sync {
    /// The bucket as a store.
    ///
    /// # Errors
    /// The endpoint is not an acceptable URL (not `https`, or a private address where those are
    /// not allowed), or the store cannot be set up.
    fn open(&self, bucket: &Bucket) -> Result<Arc<dyn Storage>, OneError>;
}

/// The registry of configured stores.
#[derive(Clone, Default)]
pub struct Storages {
    inner: Arc<RwLock<Vec<Arc<dyn Storage>>>>,
    /// One opener, bound per plugin: only its provider's copy sets it.
    opener: ever_one_core::BoundSlot<dyn BucketOpener>,
}

/// Binding a copy binds its opener; the stores stay one registry every copy shares.
impl ever_one_core::SingleProvider for Storages {
    type Provider = dyn BucketOpener;

    fn slot(&self) -> &ever_one_core::BoundSlot<dyn BucketOpener> {
        &self.opener
    }

    fn with_slot(&self, opener: ever_one_core::BoundSlot<dyn BucketOpener>) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            opener,
        }
    }
}

impl std::fmt::Debug for Storages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Storages").finish_non_exhaustive()
    }
}

impl Storages {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a store (replacing one with the same id).
    pub fn register(&self, storage: Arc<dyn Storage>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|s| s.id() != storage.id());
        list.push(storage);
    }

    /// The preferred store (`id`), or the last registered (a real store registers after `fs`),
    /// limited to `prefixes`: the key prefixes the calling plugin declared in its manifest
    /// (`PluginManifest::storage`, rule R14). Any other key is refused.
    #[must_use]
    pub fn pick(
        &self,
        prefixes: &'static [&'static str],
        id: Option<&str>,
    ) -> Option<Arc<dyn Storage>> {
        debug_assert!(
            prefixes.iter().all(|p| p.ends_with('/')),
            "a storage prefix ends with `/`: {prefixes:?}"
        );
        let list = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        let store = match id {
            Some(id) => list.iter().find(|s| s.id() == id).cloned(),
            None => list.last().cloned(),
        }?;
        Some(Arc::new(Scoped {
            inner: store,
            prefixes,
        }))
    }

    /// Sets what opens a customer's bucket (one opener; a later one replaces it).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn register_opener(&self, opener: Arc<dyn BucketOpener>) -> Result<(), OneError> {
        self.opener.install(opener)
    }

    /// A customer's `bucket` as a store, limited to `prefixes` as [`Self::pick`] limits one.
    ///
    /// # Errors
    /// No opener is registered, or the opener refuses the bucket.
    pub fn open(
        &self,
        prefixes: &'static [&'static str],
        bucket: &Bucket,
    ) -> Result<Arc<dyn Storage>, OneError> {
        let opener = self.opener.get().ok_or_else(|| {
            OneError::invalid("this installation cannot write to an S3-compatible bucket")
        })?;
        Ok(Arc::new(Scoped {
            inner: opener.open(bucket)?,
            prefixes,
        }))
    }
}

/// A store limited to the key prefixes a plugin declared.
struct Scoped {
    inner: Arc<dyn Storage>,
    prefixes: &'static [&'static str],
}

impl Scoped {
    fn check(&self, key: &str) -> Result<(), OneError> {
        if valid_key(key) && self.prefixes.iter().any(|p| key.starts_with(p)) {
            Ok(())
        } else {
            Err(OneError::forbidden(
                "that storage key is outside the prefixes this plugin declared",
            ))
        }
    }
}

#[async_trait]
impl Storage for Scoped {
    fn id(&self) -> &str {
        self.inner.id()
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> Result<Stored, OneError> {
        self.check(key)?;
        self.inner.put(key, bytes, content_type).await
    }

    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, String)>, OneError> {
        self.check(key)?;
        self.inner.get(key).await
    }

    async fn delete(&self, key: &str) -> Result<(), OneError> {
        self.check(key)?;
        self.inner.delete(key).await
    }

    async fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
    ) -> Result<Stored, OneError> {
        self.check(key)?;
        self.inner.put_file(key, path, content_type).await
    }

    async fn get_file(&self, key: &str, path: &Path) -> Result<Option<u64>, OneError> {
        self.check(key)?;
        self.inner.get_file(key, path).await
    }

    async fn size(&self, key: &str) -> Result<Option<u64>, OneError> {
        self.check(key)?;
        self.inner.size(key).await
    }

    async fn presign_get(&self, key: &str, ttl: Duration) -> Result<Option<String>, OneError> {
        self.check(key)?;
        self.inner.presign_get(key, ttl).await
    }

    async fn open_file(&self, key: &str) -> Result<Option<tokio::fs::File>, OneError> {
        self.check(key)?;
        self.inner.open_file(key).await
    }

    async fn presign_put(
        &self,
        key: &str,
        content_type: &str,
        length: u64,
        ttl: Duration,
    ) -> Result<Option<PresignedPut>, OneError> {
        self.check(key)?;
        self.inner.presign_put(key, content_type, length, ttl).await
    }
}

/// Whether a key is well-formed: `[a-z0-9._-/]`, no `..`, no leading `/`, at most 512 bytes.
#[must_use]
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 512
        && !key.starts_with('/')
        && !key
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        && key.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-' | b'/')
        })
}

/// Sniffs an image type from magic bytes (`png`, `jpeg`, `gif`, `webp`), never trusting the
/// client's claimed type.
#[must_use]
pub fn sniff_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("image/png", "png"))
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("image/jpeg", "jpg"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(("image/gif", "gif"))
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(("image/webp", "webp"))
    } else {
        None
    }
}

/// The behaviour every [`Storage`] must show (plan §4: every contract has at least two providers,
/// and both pass the same suite). `prefix` keeps runs apart (`conformance/<ulid>`).
///
/// # Errors
/// What did not hold, in words.
pub async fn conformance(storage: &dyn Storage, prefix: &str) -> Result<(), String> {
    let fail = |what: &str| Err(format!("{}: {what}", storage.id()));
    let key = format!("{prefix}/a.txt");
    let stored = storage
        .put(&key, b"hello".to_vec(), "text/plain")
        .await
        .map_err(|e| format!("put: {e}"))?;
    if stored.size != 5 || stored.key != key || stored.public_url.is_some() {
        return fail("put reports the object (no public URL outside public/)");
    }
    match storage.get(&key).await.map_err(|e| format!("get: {e}"))? {
        Some((bytes, ct)) if bytes == b"hello" && ct.starts_with("text/plain") => {}
        other => return fail(&format!("get returns what was put, got {other:?}")),
    }
    storage
        .put(&key, b"again".to_vec(), "text/plain")
        .await
        .map_err(|e| format!("overwrite: {e}"))?;
    if storage
        .get(&key)
        .await
        .map_err(|e| e.to_string())?
        .map(|(b, _)| b)
        != Some(b"again".to_vec())
    {
        return fail("a put replaces the object");
    }
    let public = format!("public/{prefix}/p.png");
    let stored = storage
        .put(&public, vec![0x89, b'P', b'N', b'G'], "image/png")
        .await
        .map_err(|e| format!("public put: {e}"))?;
    if stored.public_url.is_none() {
        return fail("public/ objects have a public URL");
    }
    if storage
        .get(&format!("{prefix}/missing"))
        .await
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return fail("a missing object reads as none");
    }
    storage
        .delete(&key)
        .await
        .map_err(|e| format!("delete: {e}"))?;
    storage
        .delete(&key)
        .await
        .map_err(|e| format!("second delete: {e}"))?;
    storage
        .delete(&public)
        .await
        .map_err(|e| format!("delete: {e}"))?;
    if storage
        .get(&key)
        .await
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return fail("a deleted object is gone");
    }
    if storage
        .put("../escape", b"x".to_vec(), "text/plain")
        .await
        .is_ok()
    {
        return fail("a key that escapes is refused");
    }
    files(storage, prefix).await?;
    if storage
        .put(
            &format!("{prefix}/big"),
            vec![0; MAX_OBJECT_BYTES + 1],
            "application/octet-stream",
        )
        .await
        .is_ok()
    {
        return fail("an object over the limit is refused");
    }
    Ok(())
}

/// The file half of [`conformance`]: an object written from a file reads back into one, its size
/// is known, and an absent one writes no file.
async fn files(storage: &dyn Storage, prefix: &str) -> Result<(), String> {
    let fail = |what: &str| Err(format!("{}: {what}", storage.id()));
    let dir = std::env::temp_dir().join(format!(
        "one-storage-conformance-{}-{}",
        storage.id(),
        prefix.replace(['/', '.'], "-")
    ));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("temp dir: {e}"))?;
    let source = dir.join("in.bin");
    let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    tokio::fs::write(&source, &body)
        .await
        .map_err(|e| format!("temp file: {e}"))?;
    let key = format!("{prefix}/file.bin");
    let stored = storage
        .put_file(&key, &source, "application/octet-stream")
        .await
        .map_err(|e| format!("put_file: {e}"))?;
    if stored.size != body.len() {
        return fail("put_file reports the object's size");
    }
    if storage.size(&key).await.map_err(|e| e.to_string())? != Some(body.len() as u64) {
        return fail("size reports the object's size");
    }
    let out = dir.join("out.bin");
    let got = storage
        .get_file(&key, &out)
        .await
        .map_err(|e| format!("get_file: {e}"))?;
    let read = tokio::fs::read(&out).await.unwrap_or_default();
    if got != Some(body.len() as u64) || read != body {
        return fail("get_file writes what put_file stored");
    }
    let missing = dir.join("missing.bin");
    if storage
        .get_file(&format!("{prefix}/missing"), &missing)
        .await
        .map_err(|e| e.to_string())?
        .is_some()
        || tokio::fs::try_exists(&missing).await.unwrap_or(true)
    {
        return fail("an absent object writes no file");
    }
    if storage
        .size(&format!("{prefix}/missing"))
        .await
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return fail("an absent object has no size");
    }
    storage
        .delete(&key)
        .await
        .map_err(|e| format!("delete: {e}"))?;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::OneError;

    use super::{Bucket, BucketOpener, Storage, Storages, Stored, sniff_image, valid_key};

    /// A store that holds nothing and answers every call.
    struct Nowhere;

    /// Opens every bucket as [`Nowhere`].
    struct OpensNowhere;

    impl BucketOpener for OpensNowhere {
        fn open(&self, _bucket: &Bucket) -> Result<Arc<dyn Storage>, OneError> {
            Ok(Arc::new(Nowhere))
        }
    }

    fn bucket() -> Bucket {
        Bucket {
            endpoint: "https://s3.example.com".into(),
            region: "eu-central-1".into(),
            bucket: "audit".into(),
            prefix: String::new(),
            path_style: false,
            access_key: "AKIAEXAMPLE".into(),
            secret_key: "not-shown".into(),
            allow_private: false,
        }
    }

    /// A plugin's copy shares the stores (each plugin registers its own) and opens buckets through
    /// the provider's opener, but cannot put another opener in its place.
    #[test]
    fn a_plugins_copy_shares_the_stores_and_cannot_replace_the_opener() {
        use ever_one_core::SingleProvider as _;
        let root = Storages::new();
        let provider = root.bound_as_provider("storage-s3").unwrap();
        let other = root.bound_to("audit").unwrap();
        let opener: Arc<dyn BucketOpener> = Arc::new(OpensNowhere);
        provider.register_opener(opener.clone()).unwrap();
        let refused = other
            .register_opener(Arc::new(OpensNowhere))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains("`audit`"),
            "{refused}"
        );
        for copy in [&root, &provider, &other] {
            let theirs = copy.slot().get().unwrap();
            assert!(Arc::ptr_eq(&theirs, &opener), "the opener is unchanged");
        }
        assert!(
            other.open(&["audit/"], &bucket()).is_ok(),
            "through the provider's"
        );
        other.register(Arc::new(Nowhere));
        assert!(
            root.pick(&["audit/"], Some("nowhere")).is_some(),
            "the stores are shared"
        );
    }

    #[tokio::test]
    async fn a_bucket_opens_scoped_and_only_with_an_opener() {
        let stores = Storages::new();
        assert!(matches!(
            stores.open(&["audit/"], &bucket()),
            Err(OneError::Invalid(_))
        ));
        stores.register_opener(Arc::new(OpensNowhere)).unwrap();
        let opened = stores.open(&["audit/"], &bucket()).unwrap();
        assert!(
            opened
                .put("audit/w/x.json", vec![1], "application/json")
                .await
                .is_ok()
        );
        assert!(matches!(
            opened.get("public/x.png").await,
            Err(OneError::Forbidden(_))
        ));
        assert!(
            stores.pick(&["audit/"], None).is_none(),
            "an opened bucket is not an installation store"
        );
        assert!(!format!("{:?}", bucket()).contains("not-shown"));
    }

    #[async_trait]
    impl Storage for Nowhere {
        fn id(&self) -> &'static str {
            "nowhere"
        }

        async fn put(
            &self,
            key: &str,
            bytes: Vec<u8>,
            content_type: &str,
        ) -> Result<Stored, OneError> {
            Ok(Stored {
                key: key.to_owned(),
                size: bytes.len(),
                content_type: content_type.to_owned(),
                public_url: None,
            })
        }

        async fn get(&self, _key: &str) -> Result<Option<(Vec<u8>, String)>, OneError> {
            Ok(None)
        }

        async fn delete(&self, _key: &str) -> Result<(), OneError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_store_refuses_keys_outside_the_declared_prefixes() {
        let stores = Storages::new();
        stores.register(Arc::new(Nowhere));
        let avatars = stores.pick(&["public/avatars/"], None).unwrap();
        assert_eq!(avatars.id(), "nowhere");
        assert!(
            avatars
                .put("public/avatars/a.png", vec![1], "image/png")
                .await
                .is_ok()
        );
        assert!(matches!(
            avatars.get("artifacts/tasks/x.tar.gz").await,
            Err(OneError::Forbidden(_))
        ));
        assert!(avatars.delete("public/other.png").await.is_err());
        assert!(
            avatars.get("public/avatars/../x").await.is_err(),
            "the whole key is checked"
        );
        let tmp = std::env::temp_dir().join("one-storage-scoped-test.bin");
        tokio::fs::write(&tmp, b"x").await.unwrap();
        assert!(matches!(
            avatars
                .put_file("uploads/w/x.tar.zst", &tmp, "application/zstd")
                .await,
            Err(OneError::Forbidden(_))
        ));
        assert!(avatars.get_file("uploads/w/x", &tmp).await.is_err());
        assert!(avatars.size("uploads/w/x").await.is_err());
        let minute = std::time::Duration::from_secs(60);
        assert!(avatars.presign_get("uploads/w/x", minute).await.is_err());
        assert!(avatars.open_file("uploads/w/x").await.is_err());
        assert!(
            avatars
                .presign_get("public/avatars/b.png", minute)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            avatars
                .presign_put("uploads/w/x", "application/zstd", 1, minute)
                .await
                .is_err()
        );
        assert!(
            avatars
                .presign_put("public/avatars/b.png", "image/png", 1, minute)
                .await
                .unwrap()
                .is_none(),
            "a store that cannot presign says so"
        );
        assert!(
            stores
                .pick(&[], None)
                .unwrap()
                .get("public/avatars/a.png")
                .await
                .is_err()
        );
    }

    #[test]
    fn uploads_may_be_larger_when_written_from_a_file() {
        assert_eq!(
            super::max_file_bytes_for("uploads/w/u.tar.zst"),
            super::MAX_UPLOAD_BYTES
        );
        assert_eq!(
            super::max_file_bytes_for("account/x"),
            super::MAX_OBJECT_BYTES as u64
        );
        assert_eq!(
            super::max_bytes_for("uploads/w/u.tar.zst"),
            super::MAX_OBJECT_BYTES
        );
    }

    #[test]
    fn keys_cannot_escape() {
        assert!(valid_key("public/avatars/01abc.png"));
        assert!(!valid_key("../etc/passwd"));
        assert!(!valid_key("public//x"));
        assert!(!valid_key("/abs"));
        assert!(!valid_key("Public/X.png"));
        assert!(!valid_key("a/./b"));
    }

    #[test]
    fn images_are_sniffed_not_trusted() {
        assert_eq!(
            sniff_image(b"\x89PNG\r\n\x1a\nrest").map(|t| t.1),
            Some("png")
        );
        assert_eq!(sniff_image(b"<svg onload=alert(1)>"), None);
    }
}
