//! `ever-one-image-registry-api` — image registries (spec 032 / H11 decisions 25–30).
//!
//! Builds push images somewhere and nodes pull them from there. Where that is varies: the
//! built-in registry One operates (`registry-zot`), a workspace's own registry at a provider
//! (`registry-oci`: generic, Docker Hub, GHCR, GitLab, Quay, Harbor, ECR, GAR, ACR), or an
//! in-memory one for tests (`registry-fake`). This crate is the seam they implement; it is named
//! `image-registry` so it does not collide with `crates/registry` (the Zero workspace registry).
//!
//! - [`reference`]: [`Reference`], [`Digest`], [`Platform`], parsed and normalised;
//! - [`grant`]: [`RepoScope`] and [`RegistryGrant`] (short-lived, scoped, redacted in `Debug`);
//! - [`ImageRegistry`]: one configured registry: grants, resolve, tags, delete, referrers, copy,
//!   artifacts (signatures) pushed beside an image and read back;
//! - [`artifact`]: [`Artifact`] and the cosign-compatible [`artifact::signature`] format;
//! - [`RegistryProvider`] and the [`ImageRegistries`] slot: a provider opens an [`ImageRegistry`]
//!   from a [`RegistryConfig`] (a row of the `registry` plugin);
//! - [`TokenMinter`] and the [`RegistryTokens`] slot: the built-in registry's grants, tokens
//!   signed with the installation's token key (decision 27);
//! - [`conformance`]: the scenarios every provider passes (A-H11-3).
//!
//! The contract grows additively: a new capability defaults to off, a new verb has a default body
//! that answers [`RegistryError::Unsupported`].

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod artifact;
pub mod conformance;
pub mod grant;
pub mod reference;

use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde::{Deserialize, Serialize};

pub use artifact::{Artifact, Blob, Descriptor};
pub use grant::{GrantSecret, RegistryGrant, RepoScope, ScopeAction};
pub use reference::{Digest, NameError, Platform, Reference};

/// The longest a grant lives (decision 27: five minutes for the built-in registry's tokens;
/// providers may answer shorter).
pub const MAX_GRANT_TTL: Duration = Duration::from_hours(1);

/// What a registry can do beyond push and pull.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent capability flags, as decision 25 names them"
)]
pub struct Capabilities {
    /// Manifests can be deleted (retention, decision 30).
    pub delete: bool,
    /// The OCI referrers API (signatures and attestations as referrers, decision 31).
    pub referrers: bool,
    /// Grants are short-lived tokens (they expire), not a standing password.
    pub token_auth: bool,
    /// The registry can notify on pushes.
    pub webhooks: bool,
    /// Tags of a repository can be listed.
    pub tag_listing: bool,
    /// A grant narrows the credential to its scopes: the registry mints a token for exactly the
    /// grant's repositories and actions, so the credential can do no more than the grant says.
    /// Without it, a grant hands out a credential that opens what its account can (a standing
    /// user and password, an account-wide password, a service account's token), and the scopes
    /// bind only One and the builders. Builds refuse an untrusted build on such a registry.
    /// A registry sets it only when the credential it mints is narrowed to exactly the grant's
    /// scopes; one that does not say is taken as not narrowing (the default, false).
    #[serde(default)]
    pub scoped_grants: bool,
}

/// What a reference resolves to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    /// The manifest's (or index's) digest.
    pub digest: Digest,
    /// Its media type.
    pub media_type: String,
    /// The platforms it holds (one for a manifest, several for an index).
    pub platforms: Vec<Platform>,
}

/// A page of tags: after `after`, at most `limit`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagQuery {
    /// The last tag of the previous page.
    pub after: Option<String>,
    /// The page size (a provider may answer fewer).
    pub limit: usize,
}

/// Tags in lexical order, and whether more follow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagPage {
    /// The tags.
    pub tags: Vec<String>,
    /// The `after` of the next page, when there is one.
    pub next: Option<String>,
}

/// Something that refers to a manifest (a signature, an SBOM, a provenance statement).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Referrer {
    /// Its own digest.
    pub digest: Digest,
    /// What it is (`application/vnd.dev.cosign.simplesigning.v1+json`, …).
    pub artifact_type: String,
}

/// Where a copy reads from: an image in this or another registry, with what to read it with.
#[derive(Debug, Clone)]
pub struct CopySource {
    /// The image, pinned by digest.
    pub reference: Reference,
    /// A grant for the source registry, when it needs one.
    pub grant: Option<RegistryGrant>,
}

/// Why a registry said no.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    /// The repository, tag or digest does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// The grant does not allow this (another repository, a missing action).
    #[error("denied: {0}")]
    Denied(String),
    /// The grant has expired.
    #[error("the registry grant has expired")]
    Expired,
    /// The registry cannot do this (no delete, no referrers).
    #[error("not supported by this registry: {0}")]
    Unsupported(String),
    /// The request is malformed (a bad name).
    #[error("invalid: {0}")]
    Invalid(String),
    /// The registry cannot be reached now; asking again later may work.
    #[error("the registry is unavailable: {0}")]
    Unavailable(String),
    /// The registry failed at its own work.
    #[error("the registry failed: {0}")]
    Failed(String),
}

impl From<NameError> for RegistryError {
    fn from(e: NameError) -> Self {
        Self::Invalid(e.0)
    }
}

impl From<RegistryError> for OneError {
    fn from(e: RegistryError) -> Self {
        match e {
            RegistryError::NotFound(what) => Self::NotFound(what),
            RegistryError::Denied(why) => Self::Forbidden(why),
            RegistryError::Expired => Self::Forbidden("the registry grant has expired".into()),
            RegistryError::Unsupported(what) => {
                Self::NotConfigured(format!("not supported by this registry: {what}"))
            }
            RegistryError::Invalid(why) => Self::Invalid(why),
            e @ (RegistryError::Unavailable(_) | RegistryError::Failed(_)) => Self::Upstream {
                service: "image registry".into(),
                message: e.to_string(),
            },
        }
    }
}

/// A read-only session for immutable OCI manifests and their blobs. The
/// provider retains ownership of the transport, credentials and URL policy.
#[async_trait]
pub trait PinnedReader: Send {
    /// Read one OCI manifest using a fully qualified SHA-256 reference.
    ///
    /// # Errors
    /// Unsupported media type, wrong origin, tag, digest or permission.
    async fn pinned_manifest(&mut self, reference: &Reference) -> Result<Vec<u8>, RegistryError>;

    /// Read at most `max` bytes of a blob, verifying its SHA-256.
    ///
    /// # Errors
    /// Wrong origin, tag, digest, length or permission.
    async fn pinned_blob(
        &mut self,
        reference: &Reference,
        max: usize,
    ) -> Result<Vec<u8>, RegistryError>;
}

/// One registry, as a provider opened it.
#[async_trait]
pub trait ImageRegistry: Send + Sync {
    /// The registry's host (references into it name this host).
    fn endpoint(&self) -> &str;

    /// Borrow the provider's transport for a pinned, read-only operation.
    /// This does not select or open a new registry.
    ///
    /// # Errors
    /// Missing provider support, wrong registry or expired grant.
    fn pinned_reader<'a>(
        &'a self,
        grant: &'a RegistryGrant,
    ) -> Result<Box<dyn PinnedReader + 'a>, RegistryError> {
        let _ = grant;
        Err(RegistryError::Unsupported("pinned registry reads".into()))
    }

    /// What it can do beyond push and pull.
    fn capabilities(&self) -> Capabilities;

    /// The extra certificate authorities to trust for it (a PEM bundle, its configuration's
    /// `ca_bundle`), when it has some.
    fn ca_bundle(&self) -> Option<String> {
        None
    }

    /// A credential for `scopes`, living at most `ttl` (a provider may answer shorter, never
    /// longer than [`MAX_GRANT_TTL`]).
    ///
    /// # Errors
    /// A provider that cannot mint one (its own credential refused, unreachable).
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError>;

    /// A grant to push into `repository` (and pull from it).
    ///
    /// # Errors
    /// See [`ImageRegistry::grant`].
    async fn push_grant(
        &self,
        repository: &str,
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        self.grant(&[RepoScope::push(repository)], ttl).await
    }

    /// A grant to pull from `repository`.
    ///
    /// # Errors
    /// See [`ImageRegistry::grant`].
    async fn pull_grant(
        &self,
        repository: &str,
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        self.grant(&[RepoScope::pull(repository)], ttl).await
    }

    /// What `reference` (a tag or a digest) points at now.
    ///
    /// # Errors
    /// [`RegistryError::NotFound`] for an unknown repository, tag or digest; `Denied` or
    /// `Expired` for a grant that does not allow pulling it.
    async fn resolve(
        &self,
        grant: &RegistryGrant,
        reference: &Reference,
    ) -> Result<Resolved, RegistryError>;

    /// One page of the tags of `repository`, in lexical order.
    ///
    /// # Errors
    /// `Unsupported` without tag listing; `NotFound`, `Denied`, `Expired`.
    async fn tags(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        query: &TagQuery,
    ) -> Result<TagPage, RegistryError>;

    /// Deletes the manifest `digest` of `repository` (and the tags on it). Off by default.
    ///
    /// # Errors
    /// `Unsupported` where the registry cannot delete; `NotFound`, `Denied`, `Expired`.
    async fn delete(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        digest: &Digest,
    ) -> Result<(), RegistryError> {
        let _ = (grant, repository, digest);
        Err(RegistryError::Unsupported("delete".into()))
    }

    /// What refers to `digest` in `repository` (signatures, attestations). Off by default.
    ///
    /// # Errors
    /// `Unsupported` without the referrers API; `NotFound`, `Denied`, `Expired`.
    async fn referrers(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        digest: &Digest,
    ) -> Result<Vec<Referrer>, RegistryError> {
        let _ = (grant, repository, digest);
        Err(RegistryError::Unsupported("referrers".into()))
    }

    /// Stores `artifact` in `repository` (decision 31): a referrer of its subject where the
    /// registry has the referrers API, and under `tag` when one is given (the fallback where it
    /// has not). Answers the manifest's digest. Off by default.
    ///
    /// # Errors
    /// `Unsupported` where the registry cannot store artifacts; `Denied`, `Expired`; `Invalid`
    /// for a bad tag.
    async fn push_artifact(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        artifact: &Artifact,
        tag: Option<&str>,
    ) -> Result<Digest, RegistryError> {
        let _ = (grant, repository, artifact, tag);
        Err(RegistryError::Unsupported("artifacts".into()))
    }

    /// Reads back the artifact whose manifest is `digest` in `repository`, its layers included.
    /// Off by default.
    ///
    /// # Errors
    /// `Unsupported` where the registry cannot store artifacts; `NotFound` (also for a manifest
    /// that is an image, not an artifact), `Denied`, `Expired`.
    async fn fetch_artifact(
        &self,
        grant: &RegistryGrant,
        repository: &str,
        digest: &Digest,
    ) -> Result<Artifact, RegistryError> {
        let _ = (grant, repository, digest);
        Err(RegistryError::Unsupported("artifacts".into()))
    }

    /// Copies an image (pinned by digest) into `repository` here, under `tags`; answers its digest
    /// here, which is the source's (a copy never changes the bytes). Used by mirroring
    /// (decision 30).
    ///
    /// # Errors
    /// `NotFound` for a missing source; `Denied`/`Expired` for either grant; `Invalid` for a
    /// source not pinned by digest.
    async fn copy(
        &self,
        source: &CopySource,
        grant: &RegistryGrant,
        repository: &str,
        tags: &[String],
    ) -> Result<Digest, RegistryError>;
}

/// Kinds of registry a row can describe (decision 26). `Builtin` is the one One operates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Flavour {
    /// The built-in registry.
    Builtin,
    /// Docker Hub.
    Dockerhub,
    /// GitHub Container Registry.
    Ghcr,
    /// GitLab's container registry.
    Gitlab,
    /// Amazon ECR.
    Ecr,
    /// Google Artifact Registry.
    Gar,
    /// Azure Container Registry.
    Acr,
    /// Quay.
    Quay,
    /// Harbor.
    Harbor,
    /// Any OCI distribution registry.
    Generic,
}

impl Flavour {
    /// Every flavour, in a fixed order.
    pub const ALL: [Self; 10] = [
        Self::Builtin,
        Self::Dockerhub,
        Self::Ghcr,
        Self::Gitlab,
        Self::Ecr,
        Self::Gar,
        Self::Acr,
        Self::Quay,
        Self::Harbor,
        Self::Generic,
    ];

    /// `ghcr`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Dockerhub => "dockerhub",
            Self::Ghcr => "ghcr",
            Self::Gitlab => "gitlab",
            Self::Ecr => "ecr",
            Self::Gar => "gar",
            Self::Acr => "acr",
            Self::Quay => "quay",
            Self::Harbor => "harbor",
            Self::Generic => "generic",
        }
    }

    /// The flavour named `s`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == s)
    }
}

/// A registry's own long-lived credential (a sealed row column, opened just in time).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credential {
    /// The user name (or access key id).
    pub username: String,
    /// The password, token or secret key.
    pub secret: String,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("username", &self.username)
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// What a provider opens a registry from: one row of `p_registry.registries`.
#[derive(Debug, Clone)]
pub struct RegistryConfig {
    /// The row id (`reg_…`).
    pub id: String,
    /// The workspace that owns it; `None` for the built-in registry.
    pub workspace: Option<WorkspaceId>,
    /// The provider kind (`fake`, `builtin`, `oci`).
    pub provider: String,
    /// What kind of registry it is.
    pub flavour: Flavour,
    /// Its host (normalised).
    pub endpoint: String,
    /// The repository prefix One pushes under, when there is one.
    pub namespace: Option<String>,
    /// Its credential, opened.
    pub credential: Option<Credential>,
    /// A PEM bundle of extra certificate authorities to trust for it.
    pub ca_bundle: Option<String>,
}

/// A kind of registry provider (`registry-zot` is `builtin`, `registry-oci` is `oci`).
pub trait RegistryProvider: Send + Sync {
    /// The kind a registry row names (`fake`, `builtin`, `oci`).
    fn kind(&self) -> &str;

    /// For people: "Built-in registry".
    fn label(&self) -> &str;

    /// The flavours it serves.
    fn flavours(&self) -> &[Flavour];

    /// Opens the registry `config` describes.
    ///
    /// # Errors
    /// A configuration the provider cannot use (a missing credential, a bad endpoint).
    fn open(&self, config: &RegistryConfig) -> Result<Arc<dyn ImageRegistry>, RegistryError>;
}

/// The providers this build composes (a slot every registry provider registers into).
#[derive(Clone, Default)]
pub struct ImageRegistries {
    inner: Arc<RwLock<Vec<Arc<dyn RegistryProvider>>>>,
}

impl fmt::Debug for ImageRegistries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageRegistries")
            .field("kinds", &self.kinds())
            .finish()
    }
}

impl ImageRegistries {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a provider (replacing one of the same kind).
    pub fn register(&self, provider: Arc<dyn RegistryProvider>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|p| p.kind() != provider.kind());
        list.push(provider);
    }

    /// The provider of `kind`.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<Arc<dyn RegistryProvider>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|p| p.kind() == kind)
            .cloned()
    }

    /// Every provider kind, sorted.
    #[must_use]
    pub fn kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|p| p.kind().to_owned())
            .collect();
        kinds.sort();
        kinds
    }

    /// Opens the registry `config` describes with its provider.
    ///
    /// # Errors
    /// [`RegistryError::Unsupported`] when no provider of its kind is composed; the provider's.
    pub fn open(&self, config: &RegistryConfig) -> Result<Arc<dyn ImageRegistry>, RegistryError> {
        self.get(&config.provider)
            .ok_or_else(|| {
                RegistryError::Unsupported(format!(
                    "no `{}` registry provider is part of this installation",
                    config.provider
                ))
            })?
            .open(config)
    }
}

/// What mints the built-in registry's grants (decision 27): tokens signed with the installation's
/// token key, the same key the token server signs with. The `registry` plugin installs it when it
/// has a key; `registry-zot` mints its grants through it, with no round trip.
pub trait TokenMinter: Send + Sync {
    /// A token grant for `scopes` of the registry `service` (its host, the tokens' audience),
    /// living `ttl`, at most [`MAX_GRANT_TTL`] (a build pushes with it when it ends). `subject`
    /// names who holds it (`sub`).
    ///
    /// # Errors
    /// [`RegistryError::Failed`] when signing fails.
    fn mint(
        &self,
        service: &str,
        subject: &str,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError>;
}

/// The token minter slot (filled by `registry` when it has a token key).
#[derive(Clone, Default)]
pub struct RegistryTokens {
    inner: ever_one_core::BoundSlot<dyn TokenMinter>,
}

ever_one_core::single_provider_slot!(RegistryTokens, inner, dyn TokenMinter);

impl fmt::Debug for RegistryTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryTokens")
            .field("installed", &self.installed())
            .finish()
    }
}

impl RegistryTokens {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the minter.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, minter: Arc<dyn TokenMinter>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(minter)
    }

    /// Whether a minter is installed.
    #[must_use]
    pub fn installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// See [`TokenMinter::mint`]; `ttl` is capped at [`MAX_GRANT_TTL`].
    ///
    /// # Errors
    /// [`RegistryError::Unsupported`] without a minter (no token key is configured); the
    /// minter's.
    pub fn mint(
        &self,
        service: &str,
        subject: &str,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        let minter = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                RegistryError::Unsupported(
                    "the built-in registry's grants: no token key is configured (ONE_REGISTRY_TOKEN_KEY)"
                        .into(),
                )
            })?;
        minter.mint(service, subject, scopes, ttl.min(MAX_GRANT_TTL))
    }
}

/// Where a resource's images go (decision 26): the registry and the repository in it.
#[derive(Clone)]
pub struct PushTarget {
    /// The registry's row (`reg_…`).
    pub registry_id: String,
    /// The registry, opened with its credential.
    pub registry: Arc<dyn ImageRegistry>,
    /// The repository, lower case (H10), under the registry's namespace.
    pub repository: String,
}

impl fmt::Debug for PushTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushTarget")
            .field("registry_id", &self.registry_id)
            .field("endpoint", &self.registry.endpoint())
            .field("repository", &self.repository)
            .finish()
    }
}

/// What the `registry` plugin provides behind [`PushTargets`].
#[async_trait]
pub trait PushTargetResolver: Send + Sync {
    /// Where the images of `resource` (its id and name) in `workspace` go: the workspace's
    /// default push registry, else the built-in one. The repository is recorded as One's, so
    /// retention may clean it later.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] when the workspace has no registry to push to; storage and
    /// credential failures.
    async fn push_target(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        resource_name: &str,
    ) -> Result<PushTarget, OneError>;

    /// The endpoint and the capabilities of the registry `workspace`'s builds push to (the one
    /// [`Self::push_target`] picks), without recording a repository; `None` where there is none.
    /// Only what the registry is: never the registry itself, nor its credential. The builds plugin
    /// asks it whether the registry narrows each grant, to answer deploy-api's
    /// `Builder::untrusted_refusal`, which previews ask before they make an untrusted head's
    /// instances, since builds refuse an untrusted build on one that does not. The default answers
    /// `None` (a resolver that cannot say).
    ///
    /// # Errors
    /// Storage failures; a registry its provider cannot open (as [`Self::push_target`]).
    async fn push_registry_info(
        &self,
        workspace: WorkspaceId,
    ) -> Result<Option<(String, Capabilities)>, OneError> {
        let _ = workspace;
        Ok(None)
    }

    /// Whether every one of `images` (`registry/repository@digest`) is still kept: retention
    /// (decision 30) deleted none of them. Builds reuse an earlier build only while it is. The
    /// default answers `true` (a resolver that never deletes).
    ///
    /// # Errors
    /// Storage failures.
    async fn retained(&self, workspace: WorkspaceId, images: &[String]) -> Result<bool, OneError> {
        let _ = (workspace, images);
        Ok(true)
    }

    /// Mirrors `source` (an image pinned by digest, in any registry) into the repository of
    /// `resource` in the registry its builds push to (decision 30: `mirror: true` on an image
    /// source, at release time), so upstream deletions and rate limits stop mattering. Answers
    /// the copy, pinned by the same digest. Not provided by default.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] by default; `Invalid` for a source not pinned by digest; the
    /// registries' refusals.
    async fn mirror(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        resource_name: &str,
        source: &Reference,
    ) -> Result<Reference, OneError> {
        let _ = (workspace, resource_id, resource_name, source);
        Err(OneError::NotConfigured(
            "mirroring is not part of this installation".into(),
        ))
    }
}

/// The push target slot (filled by `registry`): builds ask it where a resource's images go,
/// without knowing which registries a workspace has.
#[derive(Clone, Default)]
pub struct PushTargets {
    inner: ever_one_core::BoundSlot<dyn PushTargetResolver>,
}

ever_one_core::single_provider_slot!(PushTargets, inner, dyn PushTargetResolver);

impl fmt::Debug for PushTargets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushTargets").finish_non_exhaustive()
    }
}

impl PushTargets {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the resolver.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        resolver: Arc<dyn PushTargetResolver>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(resolver)
    }

    /// See [`PushTargetResolver::push_target`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a resolver; the resolver's.
    pub async fn push_target(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        resource_name: &str,
    ) -> Result<PushTarget, OneError> {
        let resolver = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                OneError::NotConfigured("no registry is part of this installation".into())
            })?;
        resolver
            .push_target(workspace, resource_id, resource_name)
            .await
    }

    /// See [`PushTargetResolver::push_registry_info`]; `None` without a resolver (no registry).
    ///
    /// # Errors
    /// The resolver's.
    pub async fn push_registry_info(
        &self,
        workspace: WorkspaceId,
    ) -> Result<Option<(String, Capabilities)>, OneError> {
        let resolver = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match resolver {
            Some(r) => r.push_registry_info(workspace).await,
            None => Ok(None),
        }
    }

    /// See [`PushTargetResolver::retained`]; `true` without a resolver (nothing deletes).
    ///
    /// # Errors
    /// The resolver's.
    pub async fn retained(
        &self,
        workspace: WorkspaceId,
        images: &[String],
    ) -> Result<bool, OneError> {
        let resolver = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match resolver {
            Some(r) => r.retained(workspace, images).await,
            None => Ok(true),
        }
    }

    /// See [`PushTargetResolver::mirror`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a resolver; the resolver's.
    pub async fn mirror(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        resource_name: &str,
        source: &Reference,
    ) -> Result<Reference, OneError> {
        let resolver = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                OneError::NotConfigured("no registry is part of this installation".into())
            })?;
        resolver
            .mirror(workspace, resource_id, resource_name, source)
            .await
    }
}

/// What the `registry` plugin provides behind [`RegistryReaders`]: a workspace's registry, opened
/// to read its images (spec 029 / H08 decision 23: image sources name a registry connection).
#[async_trait]
pub trait RegistryReader: Send + Sync {
    /// The registry `registry` (`reg_…`) `workspace` can see, opened with its credential.
    ///
    /// # Errors
    /// [`OneError::NotFound`] for a registry the workspace cannot see; credential failures.
    async fn open(
        &self,
        workspace: WorkspaceId,
        registry: &str,
    ) -> Result<Arc<dyn ImageRegistry>, OneError>;

    /// The registry `workspace` can see whose endpoint is `host` (an image reference's registry
    /// part: `ghcr.io`, `registry.example.com:5000`), opened with its credential; `None` when there
    /// is none (a public image). The workspace's own registry wins over the installation's built-in
    /// one. H05 (spec 026) uses it for just-in-time pull credentials; a reader that cannot look up
    /// by host finds none.
    ///
    /// # Errors
    /// Credential failures.
    async fn open_by_host(
        &self,
        workspace: WorkspaceId,
        host: &str,
    ) -> Result<Option<Arc<dyn ImageRegistry>>, OneError> {
        let _ = (workspace, host);
        Ok(None)
    }

    /// Whether `workspace` can see a registry whose endpoint is `host`: the one
    /// [`open_by_host`](Self::open_by_host) would open, found without opening it, so no credential
    /// is read. A deploy flow's plan asks it of each host a stack pulls an image from by tag, which
    /// the stack build pins through that registry (spec 083). A reader that cannot look up by host
    /// finds none, as `open_by_host` does.
    ///
    /// # Errors
    /// Storage failures.
    async fn has_host(&self, workspace: WorkspaceId, host: &str) -> Result<bool, OneError> {
        let _ = (workspace, host);
        Ok(false)
    }
}

/// The registry reader slot (filled by `registry`): image watches open a workspace's registry
/// through it, without reading another plugin's tables.
#[derive(Clone, Default)]
pub struct RegistryReaders {
    inner: ever_one_core::BoundSlot<dyn RegistryReader>,
}

ever_one_core::single_provider_slot!(RegistryReaders, inner, dyn RegistryReader);

impl fmt::Debug for RegistryReaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryReaders").finish_non_exhaustive()
    }
}

impl RegistryReaders {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the reader.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, reader: Arc<dyn RegistryReader>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(reader)
    }

    /// See [`RegistryReader::open`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a reader (no `registry` plugin); the reader's.
    pub async fn open(
        &self,
        workspace: WorkspaceId,
        registry: &str,
    ) -> Result<Arc<dyn ImageRegistry>, OneError> {
        let reader = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                OneError::NotConfigured("no registry plugin reads registries here".into())
            })?;
        reader.open(workspace, registry).await
    }

    /// See [`RegistryReader::open_by_host`]; none without a reader (no `registry` plugin: every
    /// image is pulled as public).
    ///
    /// # Errors
    /// The reader's.
    pub async fn open_by_host(
        &self,
        workspace: WorkspaceId,
        host: &str,
    ) -> Result<Option<Arc<dyn ImageRegistry>>, OneError> {
        let reader = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match reader {
            Some(reader) => reader.open_by_host(workspace, host).await,
            None => Ok(None),
        }
    }

    /// See [`RegistryReader::has_host`]; none without a reader (no `registry` plugin: every
    /// image is pulled as public).
    ///
    /// # Errors
    /// The reader's.
    pub async fn has_host(&self, workspace: WorkspaceId, host: &str) -> Result<bool, OneError> {
        let reader = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match reader {
            Some(reader) => reader.has_host(workspace, host).await,
            None => Ok(false),
        }
    }
}

/// The repository name a resource's images get: `<namespace>/<workspace>/<resource>`, lower case,
/// with every character a repository name refuses replaced by `-` (H10).
#[must_use]
pub fn repository_for(
    namespace: Option<&str>,
    workspace: WorkspaceId,
    resource_name: &str,
) -> String {
    let clean = |s: &str| -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.to_ascii_lowercase().chars() {
            let keep = c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-');
            out.push(if keep { c } else { '-' });
        }
        let trimmed = out
            .trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_owned();
        if trimmed.is_empty() {
            "app".to_owned()
        } else {
            trimmed
        }
    };
    let mut parts = Vec::new();
    if let Some(ns) = namespace
        .map(|n| n.trim_matches('/'))
        .filter(|n| !n.is_empty())
    {
        parts.push(ns.to_ascii_lowercase());
    }
    parts.push(clean(&workspace.to_string()));
    parts.push(clean(resource_name));
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::{Flavour, OneError, RegistryError, repository_for};
    use crate::reference::check_repository;

    #[test]
    fn a_resource_repository_is_a_valid_lower_case_name() {
        let ws: ever_one_core::WorkspaceId = "01J8ZQ4V0R6YJ5Q3K2M1N0P9AB".parse().unwrap();
        for (ns, name) in [
            (None, "Web"),
            (Some("/Acme/"), "API Server"),
            (Some("acme"), "__"),
            (None, "shop.v2_api"),
        ] {
            let repo = repository_for(ns, ws, name);
            assert_eq!(repo, repo.to_ascii_lowercase(), "{repo}");
            check_repository(&repo).unwrap_or_else(|e| panic!("{repo}: {}", e.0));
        }
        assert_eq!(
            repository_for(Some("acme"), ws, "API Server"),
            "acme/01j8zq4v0r6yj5q3k2m1n0p9ab/api-server"
        );
    }

    /// A reader that finds `registry.example.com` and counts what it opens.
    struct Counting(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl super::RegistryReader for Counting {
        async fn open(
            &self,
            _: ever_one_core::WorkspaceId,
            registry: &str,
        ) -> Result<std::sync::Arc<dyn super::ImageRegistry>, OneError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(OneError::not_found(format!("registry {registry}")))
        }

        async fn open_by_host(
            &self,
            _: ever_one_core::WorkspaceId,
            _: &str,
        ) -> Result<Option<std::sync::Arc<dyn super::ImageRegistry>>, OneError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(None)
        }

        async fn has_host(
            &self,
            _: ever_one_core::WorkspaceId,
            host: &str,
        ) -> Result<bool, OneError> {
            Ok(host == "registry.example.com")
        }
    }

    /// Whether a workspace has a registry for a host is answered through the slot without opening
    /// one, and is none without a reader.
    #[tokio::test]
    async fn a_registry_for_a_host_is_found_without_opening_it() {
        let ws: ever_one_core::WorkspaceId = "01J8ZQ4V0R6YJ5Q3K2M1N0P9AB".parse().unwrap();
        let readers = super::RegistryReaders::new();
        assert!(!readers.has_host(ws, "registry.example.com").await.unwrap());
        let reader = std::sync::Arc::new(Counting(std::sync::atomic::AtomicUsize::new(0)));
        readers.install(reader.clone()).unwrap();
        assert!(readers.has_host(ws, "registry.example.com").await.unwrap());
        assert!(!readers.has_host(ws, "other.example.com").await.unwrap());
        assert_eq!(
            reader.0.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "nothing opened"
        );
    }

    #[test]
    fn flavours_round_trip() {
        for f in Flavour::ALL {
            assert_eq!(Flavour::parse(f.as_str()), Some(f));
        }
        assert_eq!(Flavour::parse("other"), None);
    }

    #[test]
    fn registry_errors_map_to_workspace_errors() {
        assert!(matches!(
            OneError::from(RegistryError::NotFound("x".into())),
            OneError::NotFound(_)
        ));
        assert!(matches!(
            OneError::from(RegistryError::Expired),
            OneError::Forbidden(_)
        ));
        assert!(matches!(
            OneError::from(RegistryError::Unavailable("x".into())),
            OneError::Upstream { .. }
        ));
    }
}
