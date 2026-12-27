//! `registry-fake` — an in-memory image registry (spec 032 / H11 decision 25): the fake provider
//! of the image-registry seam (constitution I), for tests, demos and the end-to-end suite.
//!
//! Registers only with `{"enabled": true}` (or `ONE_REGISTRY_FAKE=1`); never in production by
//! accident. Its provider kind is `fake`; each endpoint a registry row names is its own registry.
//! It behaves like a token-authenticated OCI registry:
//!
//! - grants are tokens it minted, scoped to repositories and actions, expiring when they say;
//! - manifests (one per platform) and indexes (two or more), tags, referrers (signatures), deletes
//!   and copies (within the fake: it has no network), artifacts (signatures) kept with their
//!   bytes;
//! - every write is kept in a log ([`FakeRegistry::writes`]), so tests can say "no `latest` was
//!   ever written" (A-H11-17) and "nothing was deleted" (A-H11-12).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_image_registry_api::artifact::{Descriptor, MANIFEST_MEDIA_TYPE};
use ever_one_image_registry_api::conformance::{ScriptedRegistry, TestImage};
use ever_one_image_registry_api::reference::check_repository;
use ever_one_image_registry_api::{
    Artifact, Capabilities, CopySource, Digest, Flavour, GrantSecret, ImageRegistries,
    ImageRegistry, MAX_GRANT_TTL, Platform, Reference, Referrer, RegistryConfig, RegistryError,
    RegistryGrant, RegistryProvider, RepoScope, Resolved, ScopeAction, TagPage, TagQuery,
};
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("registry-fake"),
    name: "In-memory image registry",
    version: "0.1.0",
    description: "An image registry that lives in memory, with grants and a write log, for tests and demos (opt-in).",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_REGISTRY_FAKE"],
    storage: &[],
};

/// The provider kind registry rows name.
pub const KIND: &str = "fake";

const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const INDEX_TYPE: &str = "application/vnd.oci.image.index.v1+json";

/// One write the registry accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Write {
    /// A manifest or index was stored.
    Manifest {
        /// Where.
        repository: String,
        /// Its digest.
        digest: Digest,
    },
    /// A tag was set.
    Tag {
        /// Where.
        repository: String,
        /// The tag.
        tag: String,
        /// What it points at.
        digest: Digest,
    },
    /// A manifest was deleted.
    Delete {
        /// Where.
        repository: String,
        /// Its digest.
        digest: Digest,
    },
}

#[derive(Debug, Clone)]
struct Manifest {
    media_type: String,
    platforms: Vec<Platform>,
    children: Vec<Digest>,
    subject: Option<Digest>,
    artifact_type: Option<String>,
    artifact: Option<Artifact>,
}

#[derive(Debug, Default)]
struct Repo {
    manifests: BTreeMap<Digest, Manifest>,
    tags: BTreeMap<String, Digest>,
}

#[derive(Debug, Default)]
struct Store {
    repos: BTreeMap<String, Repo>,
    tokens: BTreeMap<String, (Vec<RepoScope>, OffsetDateTime)>,
    writes: Vec<Write>,
    /// How many more grants asking for a repository answer that the registry is unavailable.
    refused_grants: BTreeMap<String, u32>,
    /// How many more reads of its capabilities say that its grants narrow.
    narrowing_reads: u32,
    /// How many times its capabilities were read.
    capability_reads: u32,
}

/// The registries of one provider, by endpoint.
type Peers = Arc<Mutex<BTreeMap<String, FakeRegistry>>>;

/// One in-memory registry; clones share it.
#[derive(Debug, Clone)]
pub struct FakeRegistry {
    endpoint: String,
    capabilities: Capabilities,
    store: Arc<Mutex<Store>>,
    /// The provider's other registries, which a copy may read from (none for a lone registry).
    peers: Weak<Mutex<BTreeMap<String, FakeRegistry>>>,
    /// The certificate authorities its configuration names.
    ca_bundle: Option<String>,
}

fn unique() -> String {
    static N: AtomicU64 = AtomicU64::new(1);
    format!(
        "{}-{}",
        N.fetch_add(1, Ordering::Relaxed),
        OffsetDateTime::now_utc().unix_timestamp_nanos()
    )
}

impl FakeRegistry {
    /// An empty registry at `endpoint`, with every capability but webhooks.
    #[must_use]
    pub fn new(endpoint: &str) -> Self {
        Self::with_capabilities(
            endpoint,
            Capabilities {
                delete: true,
                referrers: true,
                token_auth: true,
                webhooks: false,
                tag_listing: true,
                scoped_grants: true,
            },
        )
    }

    /// An empty registry at `endpoint` that can do only what `capabilities` say.
    #[must_use]
    pub fn with_capabilities(endpoint: &str, capabilities: Capabilities) -> Self {
        Self {
            endpoint: endpoint.to_owned(),
            capabilities,
            store: Arc::default(),
            peers: Weak::new(),
            ca_bundle: None,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every write, in order.
    #[must_use]
    pub fn writes(&self) -> Vec<Write> {
        self.lock().writes.clone()
    }

    /// The scopes of every grant it minted, in no particular order.
    #[must_use]
    pub fn granted(&self) -> Vec<Vec<RepoScope>> {
        self.lock()
            .tokens
            .values()
            .map(|(scopes, _)| scopes.clone())
            .collect()
    }

    /// Makes the next `times` grants that ask for `repository` answer that the registry is
    /// unavailable, as a registry that does not answer for a while does: a test's step that
    /// fails for a while and runs again.
    pub fn refuse_grants(&self, repository: &str, times: u32) {
        self.lock()
            .refused_grants
            .insert(repository.to_owned(), times);
    }

    /// Makes the next `reads` reads of its capabilities say that its grants narrow
    /// (`scoped_grants`), whatever it was made with: a test's push registry that changes between
    /// a build's checks and its grant.
    pub fn narrow_for(&self, reads: u32) {
        self.lock().narrowing_reads = reads;
    }

    /// How many times its capabilities were read.
    #[must_use]
    pub fn capability_reads(&self) -> u32 {
        self.lock().capability_reads
    }

    /// Checks that `grant` is one this registry minted, unexpired, allowing `action` on
    /// `repository`.
    fn authorize(
        store: &Store,
        endpoint: &str,
        grant: &RegistryGrant,
        repository: &str,
        action: ScopeAction,
    ) -> Result<(), RegistryError> {
        if grant.registry != endpoint {
            return Err(RegistryError::Denied(format!(
                "a grant for {} is not one for {endpoint}",
                grant.registry
            )));
        }
        let Some((scopes, expires_at)) = store.tokens.get(grant.secret.expose()) else {
            return Err(RegistryError::Denied("an unknown token".into()));
        };
        if OffsetDateTime::now_utc() >= *expires_at {
            return Err(RegistryError::Expired);
        }
        if scopes
            .iter()
            .any(|s| s.repository == repository && s.allows(action))
        {
            Ok(())
        } else {
            Err(RegistryError::Denied(format!(
                "{} on {repository}",
                action.as_str()
            )))
        }
    }

    fn store_manifest(store: &mut Store, repository: &str, digest: &Digest, manifest: Manifest) {
        store
            .repos
            .entry(repository.to_owned())
            .or_default()
            .manifests
            .insert(digest.clone(), manifest);
        store.writes.push(Write::Manifest {
            repository: repository.to_owned(),
            digest: digest.clone(),
        });
    }

    fn tag(store: &mut Store, repository: &str, tag: &str, digest: &Digest) {
        store
            .repos
            .entry(repository.to_owned())
            .or_default()
            .tags
            .insert(tag.to_owned(), digest.clone());
        store.writes.push(Write::Tag {
            repository: repository.to_owned(),
            tag: tag.to_owned(),
            digest: digest.clone(),
        });
    }

    /// Pushes an image of `platforms` as `repository:tag` (an index when there are several); its
    /// digest. What a builder's push amounts to.
    ///
    /// # Errors
    /// `Denied` or `Expired` for a grant that does not allow pushing there; `Invalid` names.
    pub fn push(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        tag: &str,
        platforms: &[Platform],
        salt: &str,
    ) -> Result<Digest, RegistryError> {
        check_repository(repository)?;
        ever_one_image_registry_api::reference::check_tag(tag)?;
        let mut store = self.lock();
        Self::authorize(&store, &self.endpoint, grant, repository, ScopeAction::Push)?;
        let mut sorted = platforms.to_vec();
        sorted.sort();
        let digest = if sorted.len() > 1 {
            let mut children = Vec::new();
            for p in &sorted {
                let child = Digest::sha256_of(format!("{salt}|{p}").as_bytes());
                Self::store_manifest(
                    &mut store,
                    repository,
                    &child,
                    Manifest {
                        media_type: MANIFEST_TYPE.into(),
                        platforms: vec![p.clone()],
                        children: Vec::new(),
                        subject: None,
                        artifact_type: None,
                        artifact: None,
                    },
                );
                children.push(child);
            }
            let names: Vec<String> = sorted.iter().map(ToString::to_string).collect();
            let index = Digest::sha256_of(format!("{salt}|index|{}", names.join(",")).as_bytes());
            Self::store_manifest(
                &mut store,
                repository,
                &index,
                Manifest {
                    media_type: INDEX_TYPE.into(),
                    platforms: sorted,
                    children,
                    subject: None,
                    artifact_type: None,
                    artifact: None,
                },
            );
            index
        } else {
            let digest =
                Digest::sha256_of(format!("{salt}|{}", names_or_default(&sorted)).as_bytes());
            Self::store_manifest(
                &mut store,
                repository,
                &digest,
                Manifest {
                    media_type: MANIFEST_TYPE.into(),
                    platforms: sorted,
                    children: Vec::new(),
                    subject: None,
                    artifact_type: None,
                    artifact: None,
                },
            );
            digest
        };
        Self::tag(&mut store, repository, tag, &digest);
        Ok(digest)
    }
}

fn names_or_default(platforms: &[Platform]) -> String {
    platforms
        .first()
        .map_or_else(|| "linux/amd64".into(), ToString::to_string)
}

#[async_trait]
impl ImageRegistry for FakeRegistry {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn capabilities(&self) -> Capabilities {
        let mut store = self.lock();
        store.capability_reads = store.capability_reads.saturating_add(1);
        if store.narrowing_reads == 0 {
            return self.capabilities;
        }
        store.narrowing_reads -= 1;
        Capabilities {
            scoped_grants: true,
            ..self.capabilities
        }
    }

    fn ca_bundle(&self) -> Option<String> {
        self.ca_bundle.clone()
    }

    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        for s in scopes {
            check_repository(&s.repository)?;
        }
        {
            let mut store = self.lock();
            let refused = scopes
                .iter()
                .find(|s| {
                    store
                        .refused_grants
                        .get(&s.repository)
                        .is_some_and(|left| *left > 0)
                })
                .map(|s| s.repository.clone());
            if let Some(repository) = refused {
                if let Some(left) = store.refused_grants.get_mut(&repository) {
                    *left -= 1;
                }
                return Err(RegistryError::Unavailable(format!(
                    "{} did not answer for {repository}",
                    self.endpoint
                )));
            }
        }
        let ttl = time::Duration::try_from(ttl.min(MAX_GRANT_TTL))
            .map_err(|e| RegistryError::Invalid(e.to_string()))?;
        let expires_at = OffsetDateTime::now_utc() + ttl;
        let token = format!("fake-token-{}", unique());
        self.lock()
            .tokens
            .insert(token.clone(), (scopes.to_vec(), expires_at));
        Ok(RegistryGrant {
            registry: self.endpoint.clone(),
            username: "fake".into(),
            secret: GrantSecret::Token(token),
            scopes: scopes.to_vec(),
            expires_at,
        })
    }

    async fn resolve(
        &self,
        grant: &RegistryGrant,
        reference: &Reference,
    ) -> Result<Resolved, RegistryError> {
        if reference.registry() != self.endpoint {
            return Err(RegistryError::Invalid(format!(
                "{reference} is not in {}",
                self.endpoint
            )));
        }
        let store = self.lock();
        let repository = reference.repository();
        Self::authorize(&store, &self.endpoint, grant, repository, ScopeAction::Pull)?;
        let repo = store
            .repos
            .get(repository)
            .ok_or_else(|| RegistryError::NotFound(format!("repository {repository}")))?;
        let digest = match (reference.digest(), reference.tag()) {
            (Some(d), _) => d.clone(),
            (None, Some(tag)) => repo
                .tags
                .get(tag)
                .cloned()
                .ok_or_else(|| RegistryError::NotFound(format!("tag {tag}")))?,
            (None, None) => repo
                .tags
                .get("latest")
                .cloned()
                .ok_or_else(|| RegistryError::NotFound("tag latest".into()))?,
        };
        let m = repo
            .manifests
            .get(&digest)
            .ok_or_else(|| RegistryError::NotFound(format!("manifest {digest}")))?;
        Ok(Resolved {
            digest,
            media_type: m.media_type.clone(),
            platforms: m.platforms.clone(),
        })
    }

    async fn tags(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        query: &TagQuery,
    ) -> Result<TagPage, RegistryError> {
        if !self.capabilities.tag_listing {
            return Err(RegistryError::Unsupported("tag listing".into()));
        }
        let store = self.lock();
        Self::authorize(&store, &self.endpoint, grant, repository, ScopeAction::Pull)?;
        let repo = store
            .repos
            .get(repository)
            .ok_or_else(|| RegistryError::NotFound(format!("repository {repository}")))?;
        let after = query.after.as_deref();
        let rest: Vec<String> = repo
            .tags
            .keys()
            .filter(|t| after.is_none_or(|a| t.as_str() > a))
            .cloned()
            .collect();
        let limit = query.limit.max(1);
        let tags: Vec<String> = rest.iter().take(limit).cloned().collect();
        let next = (rest.len() > limit).then(|| tags.last().cloned()).flatten();
        Ok(TagPage { tags, next })
    }

    async fn delete(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        digest: &Digest,
    ) -> Result<(), RegistryError> {
        if !self.capabilities.delete {
            return Err(RegistryError::Unsupported("delete".into()));
        }
        let mut store = self.lock();
        Self::authorize(
            &store,
            &self.endpoint,
            grant,
            repository,
            ScopeAction::Delete,
        )?;
        let repo = store
            .repos
            .get_mut(repository)
            .ok_or_else(|| RegistryError::NotFound(format!("repository {repository}")))?;
        if repo.manifests.remove(digest).is_none() {
            return Err(RegistryError::NotFound(format!("manifest {digest}")));
        }
        repo.tags.retain(|_, d| d != digest);
        store.writes.push(Write::Delete {
            repository: repository.to_owned(),
            digest: digest.clone(),
        });
        Ok(())
    }

    async fn referrers(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        digest: &Digest,
    ) -> Result<Vec<Referrer>, RegistryError> {
        if !self.capabilities.referrers {
            return Err(RegistryError::Unsupported("referrers".into()));
        }
        let store = self.lock();
        Self::authorize(&store, &self.endpoint, grant, repository, ScopeAction::Pull)?;
        let repo = store
            .repos
            .get(repository)
            .ok_or_else(|| RegistryError::NotFound(format!("repository {repository}")))?;
        // As the OCI distribution spec says: a registry with the referrers API answers them for a
        // subject it does not hold too (a referrer may come before its subject).
        Ok(repo
            .manifests
            .iter()
            .filter(|(_, m)| m.subject.as_ref() == Some(digest))
            .map(|(d, m)| Referrer {
                digest: d.clone(),
                artifact_type: m.artifact_type.clone().unwrap_or_default(),
            })
            .collect())
    }

    async fn push_artifact(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        artifact: &Artifact,
        tag: Option<&str>,
    ) -> Result<Digest, RegistryError> {
        check_repository(repository)?;
        if let Some(tag) = tag {
            ever_one_image_registry_api::reference::check_tag(tag)?;
        }
        let mut store = self.lock();
        Self::authorize(&store, &self.endpoint, grant, repository, ScopeAction::Push)?;
        let subject = artifact.subject.as_ref().map(|digest| Descriptor {
            media_type: store
                .repos
                .get(repository)
                .and_then(|r| r.manifests.get(digest))
                .map_or_else(|| MANIFEST_MEDIA_TYPE.to_owned(), |m| m.media_type.clone()),
            digest: digest.clone(),
            size: 0,
        });
        let digest = Digest::sha256_of(&artifact.manifest(subject.as_ref()));
        Self::store_manifest(
            &mut store,
            repository,
            &digest,
            Manifest {
                media_type: MANIFEST_TYPE.into(),
                platforms: Vec::new(),
                children: Vec::new(),
                subject: artifact.subject.clone(),
                artifact_type: Some(artifact.artifact_type.clone()),
                artifact: Some(artifact.clone()),
            },
        );
        if let Some(tag) = tag {
            Self::tag(&mut store, repository, tag, &digest);
        }
        Ok(digest)
    }

    async fn fetch_artifact(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        digest: &Digest,
    ) -> Result<Artifact, RegistryError> {
        let store = self.lock();
        Self::authorize(&store, &self.endpoint, grant, repository, ScopeAction::Pull)?;
        store
            .repos
            .get(repository)
            .and_then(|r| r.manifests.get(digest))
            .and_then(|m| m.artifact.clone())
            .ok_or_else(|| RegistryError::NotFound(format!("artifact {digest}")))
    }

    async fn copy(
        &self,
        source: &CopySource,
        grant: &RegistryGrant,
        repository: &str,
        tags: &[String],
    ) -> Result<Digest, RegistryError> {
        let Some(digest) = source.reference.digest().cloned() else {
            return Err(RegistryError::Invalid(
                "a copy's source is pinned by digest".into(),
            ));
        };
        check_repository(repository)?;
        let from = source.reference.repository();
        let source_grant = source
            .grant
            .as_ref()
            .ok_or_else(|| RegistryError::Denied("no grant for the source".into()))?;
        // The source: this registry, or another registry of the same provider (the fake has no
        // network, so nothing else).
        let peer = if source.reference.registry() == self.endpoint {
            self.clone()
        } else {
            self.peers
                .upgrade()
                .and_then(|peers| {
                    peers
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(source.reference.registry())
                        .cloned()
                })
                .ok_or_else(|| {
                    RegistryError::Unsupported(
                        "copying from a registry outside this fake provider (no network)".into(),
                    )
                })?
        };
        let (top, children) = {
            let store = peer.lock();
            Self::authorize(
                &store,
                &peer.endpoint,
                source_grant,
                from,
                ScopeAction::Pull,
            )?;
            let repo = store
                .repos
                .get(from)
                .ok_or_else(|| RegistryError::NotFound(format!("repository {from}")))?;
            let top = repo
                .manifests
                .get(&digest)
                .cloned()
                .ok_or_else(|| RegistryError::NotFound(format!("manifest {digest}")))?;
            let children: Vec<(Digest, Manifest)> = top
                .children
                .iter()
                .filter_map(|c| repo.manifests.get(c).map(|m| (c.clone(), m.clone())))
                .collect();
            (top, children)
        };
        let mut store = self.lock();
        Self::authorize(&store, &self.endpoint, grant, repository, ScopeAction::Push)?;
        for (child, m) in children {
            Self::store_manifest(&mut store, repository, &child, m);
        }
        Self::store_manifest(&mut store, repository, &digest, top);
        for tag in tags {
            ever_one_image_registry_api::reference::check_tag(tag)?;
            Self::tag(&mut store, repository, tag, &digest);
        }
        Ok(digest)
    }
}

#[async_trait]
impl ScriptedRegistry for FakeRegistry {
    fn registry(&self) -> Arc<dyn ImageRegistry> {
        Arc::new(self.clone())
    }

    async fn push_image(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        tag: &str,
        image: &TestImage,
    ) -> Result<Digest, RegistryError> {
        self.push(grant, repository, tag, &image.platforms, &image.salt)
    }

    async fn push_referrer(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        subject: &Digest,
        artifact_type: &str,
    ) -> Result<Digest, RegistryError> {
        let mut store = self.lock();
        Self::authorize(&store, &self.endpoint, grant, repository, ScopeAction::Push)?;
        let digest =
            Digest::sha256_of(format!("{subject}|{artifact_type}|{}", unique()).as_bytes());
        Self::store_manifest(
            &mut store,
            repository,
            &digest,
            Manifest {
                media_type: MANIFEST_TYPE.into(),
                platforms: Vec::new(),
                children: Vec::new(),
                subject: Some(subject.clone()),
                artifact_type: Some(artifact_type.to_owned()),
                artifact: None,
            },
        );
        Ok(digest)
    }
}

/// The provider: one [`FakeRegistry`] per endpoint, kept for the process.
#[derive(Debug, Clone, Default)]
pub struct FakeProvider {
    registries: Peers,
}

impl FakeProvider {
    /// The registry at `endpoint` (created on first use).
    #[must_use]
    pub fn registry(&self, endpoint: &str) -> FakeRegistry {
        self.registries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(endpoint.to_owned())
            .or_insert_with(|| FakeRegistry {
                peers: Arc::downgrade(&self.registries),
                ..FakeRegistry::new(endpoint)
            })
            .clone()
    }

    /// The registry at `endpoint`, created with only `capabilities` on first use (one without
    /// referrers, say); a registry already there keeps its own.
    #[must_use]
    pub fn registry_with(&self, endpoint: &str, capabilities: Capabilities) -> FakeRegistry {
        self.registries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(endpoint.to_owned())
            .or_insert_with(|| FakeRegistry {
                peers: Arc::downgrade(&self.registries),
                ..FakeRegistry::with_capabilities(endpoint, capabilities)
            })
            .clone()
    }
}

impl RegistryProvider for FakeProvider {
    fn kind(&self) -> &str {
        KIND
    }

    fn label(&self) -> &'static str {
        "In-memory registry (tests)"
    }

    fn flavours(&self) -> &[Flavour] {
        &[Flavour::Generic]
    }

    fn open(&self, config: &RegistryConfig) -> Result<Arc<dyn ImageRegistry>, RegistryError> {
        let mut registry = self.registry(&config.endpoint);
        registry.ca_bundle.clone_from(&config.ca_bundle);
        Ok(Arc::new(registry))
    }
}

/// The provider the plugin registers (one per process, so tests reach the same registries).
#[must_use]
pub fn shared() -> FakeProvider {
    static FAKE: OnceLock<FakeProvider> = OnceLock::new();
    FAKE.get_or_init(FakeProvider::default).clone()
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    enabled: bool,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// The plugin: registers [`shared`] into the [`ImageRegistries`] slot when enabled.
#[derive(Debug, Default)]
pub struct RegistryFakePlugin;

impl RegistryFakePlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for RegistryFakePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = settings(cx.config())?.enabled
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_REGISTRY_FAKE")
                .is_ok_and(|v| v == "1");
        if enabled {
            // Loopback installations only.
            ever_one_http_api::PublicUrl::loopback_only(
                cx.resources(),
                MANIFEST.id,
                "ONE_REGISTRY_FAKE",
            )?;
            cx.resources()
                .require::<ImageRegistries>(MANIFEST.id)?
                .register(Arc::new(shared()));
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ever_one_image_registry_api::Capabilities;
    use ever_one_image_registry_api::ImageRegistry;
    use ever_one_image_registry_api::Platform;
    use ever_one_image_registry_api::RegistryError;

    use super::{FakeRegistry, Write};

    ever_one_image_registry_api::image_registry_conformance!(async {
        Some(FakeRegistry::new("registry.fake"))
    });

    #[tokio::test]
    async fn the_write_log_names_every_tag_written() {
        let r = FakeRegistry::new("registry.log");
        let grant = r
            .push_grant("acme/web", Duration::from_secs(60))
            .await
            .unwrap();
        r.push(
            &grant,
            "acme/web",
            "sha-0123456789ab",
            &[Platform::linux("amd64")],
            "x",
        )
        .unwrap();
        let tags: Vec<String> = r
            .writes()
            .into_iter()
            .filter_map(|w| match w {
                Write::Tag { tag, .. } => Some(tag),
                _ => None,
            })
            .collect();
        assert_eq!(tags, vec!["sha-0123456789ab".to_owned()]);
        assert!(!tags.contains(&"latest".to_owned()));
    }

    /// A grant refused answers that the registry is unavailable, as many times as asked and for
    /// the repository asked only, then grants again. Control: another repository is granted.
    #[tokio::test]
    async fn a_refused_grant_answers_unavailable_then_grants_again() {
        let r = FakeRegistry::new("registry.refusing");
        r.refuse_grants("acme/web", 1);
        let ttl = Duration::from_secs(60);
        assert!(
            r.push_grant("acme/other", ttl).await.is_ok(),
            "control: another repository"
        );
        assert!(matches!(
            r.push_grant("acme/web", ttl).await,
            Err(RegistryError::Unavailable(_))
        ));
        assert!(r.push_grant("acme/web", ttl).await.is_ok(), "refused once");
    }

    /// A registry made to narrow for some reads says so that many times, then what it was made
    /// with; every read is counted.
    #[test]
    fn a_registry_narrows_for_as_many_reads_as_asked() {
        let r = FakeRegistry::with_capabilities(
            "registry.standing",
            Capabilities {
                scoped_grants: false,
                ..FakeRegistry::new("registry.any").capabilities()
            },
        );
        r.narrow_for(2);
        let seen: Vec<bool> = (0..3).map(|_| r.capabilities().scoped_grants).collect();
        assert_eq!(seen, [true, true, false]);
        assert_eq!(r.capability_reads(), 3);
    }

    /// Known-good controls: a registry that ignores scopes, or never expires a grant, fails the
    /// scenario that looks for it.
    mod controls {
        use std::sync::Arc;
        use std::time::Duration;

        use async_trait::async_trait;
        use ever_one_image_registry_api::conformance::{
            ScriptedRegistry, TestImage, grants_expire, grants_stay_in_scope,
        };
        use ever_one_image_registry_api::{
            Capabilities, CopySource, Digest, ImageRegistry, Reference, Referrer, RegistryError,
            RegistryGrant, RepoScope, Resolved, TagPage, TagQuery,
        };

        use super::FakeRegistry;

        /// The fake behind wide-open grants (every grant covers every repository and action), or
        /// grants that live an hour whatever was asked.
        struct Broken {
            fake: FakeRegistry,
            wide: bool,
            immortal: bool,
        }

        #[async_trait]
        impl ImageRegistry for Broken {
            fn endpoint(&self) -> &str {
                self.fake.endpoint()
            }
            fn capabilities(&self) -> Capabilities {
                self.fake.capabilities()
            }
            async fn grant(
                &self,
                scopes: &[RepoScope],
                ttl: Duration,
            ) -> Result<RegistryGrant, RegistryError> {
                let ttl = if self.immortal {
                    Duration::from_secs(3600)
                } else {
                    ttl
                };
                self.fake.grant(scopes, ttl).await
            }
            async fn resolve(
                &self,
                grant: &RegistryGrant,
                reference: &Reference,
            ) -> Result<Resolved, RegistryError> {
                if self.wide {
                    let any = self
                        .fake
                        .pull_grant(reference.repository(), Duration::from_secs(60))
                        .await?;
                    return self.fake.resolve(&any, reference).await;
                }
                self.fake.resolve(grant, reference).await
            }
            async fn tags(
                &self,
                grant: &RegistryGrant,
                repository: &str,
                query: &TagQuery,
            ) -> Result<TagPage, RegistryError> {
                self.fake.tags(grant, repository, query).await
            }
            async fn referrers(
                &self,
                grant: &RegistryGrant,
                repository: &str,
                digest: &Digest,
            ) -> Result<Vec<Referrer>, RegistryError> {
                self.fake.referrers(grant, repository, digest).await
            }
            async fn copy(
                &self,
                source: &CopySource,
                grant: &RegistryGrant,
                repository: &str,
                tags: &[String],
            ) -> Result<Digest, RegistryError> {
                self.fake.copy(source, grant, repository, tags).await
            }
        }

        struct Host(Arc<Broken>);

        #[async_trait]
        impl ScriptedRegistry for Host {
            fn registry(&self) -> Arc<dyn ImageRegistry> {
                self.0.clone()
            }
            async fn push_image(
                &self,
                grant: &RegistryGrant,
                repository: &str,
                tag: &str,
                image: &TestImage,
            ) -> Result<Digest, RegistryError> {
                if self.0.wide {
                    let any = self
                        .0
                        .fake
                        .push_grant(repository, Duration::from_secs(60))
                        .await?;
                    return self
                        .0
                        .fake
                        .push(&any, repository, tag, &image.platforms, &image.salt);
                }
                self.0
                    .fake
                    .push(grant, repository, tag, &image.platforms, &image.salt)
            }
            async fn push_referrer(
                &self,
                grant: &RegistryGrant,
                repository: &str,
                subject: &Digest,
                artifact_type: &str,
            ) -> Result<Digest, RegistryError> {
                self.0
                    .fake
                    .push_referrer(grant, repository, subject, artifact_type)
                    .await
            }
        }

        fn host(wide: bool, immortal: bool) -> Host {
            Host(Arc::new(Broken {
                fake: FakeRegistry::new("registry.broken"),
                wide,
                immortal,
            }))
        }

        #[tokio::test]
        async fn wide_grants_fail_the_scope_scenario() {
            assert!(grants_stay_in_scope(&host(true, false)).await.is_err());
            assert!(
                grants_stay_in_scope(&host(false, false)).await.is_ok(),
                "control"
            );
        }

        #[tokio::test]
        async fn immortal_grants_fail_the_expiry_scenario() {
            assert!(grants_expire(&host(false, true)).await.is_err());
            assert!(grants_expire(&host(false, false)).await.is_ok(), "control");
        }
    }
}
