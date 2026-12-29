//! The slots builds and deployments reach a resource's source through (spec 029 / H08 plan §2).
//! The `sources` plugin fills both; a caller never depends on it (constitution I). Empty, each
//! answers [`OneError::NotConfigured`].
//!
//! - [`SourceCheckout`]: what a builder checks out for a resource at a commit (decision 17), with
//!   a credential minted for that one clone. Spec H11's build program calls it.
//! - [`SourceResolver`]: the commit a resource's source points at now ("deploy latest"), and
//!   whether a named commit belongs to it (manual and API deploys, decision 15). Spec H10 calls it.
//! - [`SourceHooks`]: the webhooks `sources` installed through connections; a provider's hook
//!   route looks one up to verify a delivery (decisions 8–10). Empty, there are none.
//! - [`RepoReader`] (spec 083 / H62): reads of a repository no resource is bound to yet, through
//!   a workspace connection or anonymously for a public one; the deploy flow's detection uses it.

use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::source::{CloneCredential, CommitStatus};

/// Submodules in a checkout (decision 16).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Submodules {
    /// None (the default).
    #[default]
    None,
    /// Every submodule, recursively.
    Recursive,
}

/// What a builder checks out (decision 17). The credential is minted for this one checkout and is
/// never stored by the caller (not in builds, logs or events).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutSpec {
    /// The resource.
    pub resource_id: String,
    /// The ref as bound (`refs/heads/main`, `refs/tags/v1.2.0`) or the commit for a pinned one.
    pub git_ref: String,
    /// The commit to check out.
    pub commit: String,
    /// History depth (1 by default; 0 = full history).
    pub depth: u32,
    /// Submodules.
    pub submodules: Submodules,
    /// Fetch Git LFS objects.
    pub lfs: bool,
    /// Keep `.git` in the build context.
    pub keep_git_dir: bool,
    /// The directory the build starts in, relative to the repository root (`""` = the root).
    pub root_dir: String,
    /// The clone credential.
    pub credential: CloneCredential,
    /// Files created, replaced or deleted after checkout, in order (decision 18): the builder
    /// resolves file variables and applies them with [`crate::overlay::apply`], and their
    /// [`crate::overlay::fingerprint`] joins the build fingerprint.
    pub overlays: Vec<crate::overlay::Overlay>,
}

/// An uploaded archive a resource builds from (decision 26): normalised, validated, kept by the
/// `sources` plugin. A builder reads it through [`SourceCheckout::upload_to_file`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadSource {
    /// The resource.
    pub resource_id: String,
    /// `upl_<ULID>`.
    pub upload_id: String,
    /// Lowercase hex SHA-256 of the normalised `.tar.zst` (it joins the build fingerprint).
    pub sha256: String,
    /// Its size in bytes.
    pub size_bytes: u64,
    /// The entries it holds.
    pub entries: u64,
}

/// A file of an inline Dockerfile's build context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineFile {
    /// Relative to the context's root.
    pub path: String,
    /// The content (at most 64 KiB).
    pub content: String,
}

/// An inline source (decision 28): a Dockerfile with an empty context or a few files of its
/// own, or a Compose document. It is versioned with the resource's spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineSource {
    /// The resource.
    pub resource_id: String,
    /// The Dockerfile.
    pub dockerfile: Option<String>,
    /// The Compose document (spec H05 imports it as a stack).
    pub compose: Option<String>,
    /// The Dockerfile's build context.
    pub files: Vec<InlineFile>,
}

/// What a resource builds from (decisions 2, 17, 26, 28): spec H11's build program asks for it.
/// An image source or `none` has nothing to build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildSource {
    /// A Git checkout with a credential minted for it.
    Git(CheckoutSpec),
    /// An uploaded archive.
    Upload(UploadSource),
    /// An inline Dockerfile or Compose document.
    Inline(InlineSource),
}

/// What the `sources` plugin provides behind [`SourceCheckout`].
#[async_trait]
pub trait CheckoutProvider: Send + Sync {
    /// The checkout of `resource_id` at `commit` (`None`: the bound ref's head now).
    ///
    /// # Errors
    /// [`OneError::NotFound`] for a resource without a Git source in `workspace`;
    /// [`OneError::Invalid`] for a commit the repository does not have; the host's errors.
    async fn checkout(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: Option<&str>,
    ) -> Result<CheckoutSpec, OneError>;

    /// What `resource_id` builds from now, whatever its source kind; `commit` applies to a Git
    /// source only. The default knows Git sources only.
    ///
    /// # Errors
    /// As [`CheckoutProvider::checkout`]; [`OneError::Invalid`] for a source with nothing to
    /// build (an image, `none`), [`OneError::Conflict`] for an upload that is not ready.
    async fn build_source(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: Option<&str>,
    ) -> Result<BuildSource, OneError> {
        self.checkout(workspace, resource_id, commit)
            .await
            .map(BuildSource::Git)
    }

    /// A 15-minute read lease for this resource's verified normalised upload (spec 032).
    /// The URL is a credential. Never persist it in a build record or print it.
    ///
    /// # Errors
    /// The provider refuses a changed binding, workspace, upload or digest. Off by default.
    async fn upload_url(
        &self,
        workspace: WorkspaceId,
        source: &UploadSource,
    ) -> Result<String, OneError> {
        let _ = (workspace, source);
        Err(OneError::NotConfigured(
            "this source checkout issues no upload leases".into(),
        ))
    }

    /// Copies a ready upload of `workspace` into the local file `target`: its size.
    ///
    /// # Errors
    /// [`OneError::NotFound`] for an unknown upload, [`OneError::Conflict`] for one that is not
    /// ready; storage failures. Not provided by default.
    async fn upload_to_file(
        &self,
        workspace: WorkspaceId,
        upload_id: &str,
        target: &std::path::Path,
    ) -> Result<u64, OneError> {
        let _ = (workspace, upload_id, target);
        Err(OneError::NotConfigured(
            "this source checkout keeps no uploads".into(),
        ))
    }

    /// One file of `resource_id`'s Git source at `commit`, read through the resource's binding like
    /// its checkout (spec 032 / H11 decision 12: a `stack` build reads its Compose file); `None`
    /// when the commit has no such file. `path` is relative to the repository's root. H11 uses it;
    /// not provided by default.
    ///
    /// # Errors
    /// As [`CheckoutProvider::checkout`]; [`crate::too_large`] for a file larger than
    /// `max_bytes` ([`crate::is_too_large`] tells it from the other refusals).
    async fn read_file(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        let _ = (workspace, resource_id, commit, path, max_bytes);
        Err(OneError::NotConfigured(
            "this source checkout reads no single files".into(),
        ))
    }

    /// Sets `status` on `commit` of `resource_id`'s repository (spec 089 decision 6): what a
    /// plugin other than `sources` says about a push, such as whether its App document is in
    /// force.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] by default; a resource without a Git source (`NotFound`); the
    /// host's.
    async fn set_commit_status(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: &str,
        status: &CommitStatus,
    ) -> Result<(), OneError> {
        let _ = (workspace, resource_id, commit, status);
        Err(OneError::NotConfigured(
            "this source checkout sets no commit statuses".into(),
        ))
    }
}

/// The checkout slot.
#[derive(Clone, Default)]
pub struct SourceCheckout {
    inner: ever_one_core::BoundSlot<dyn CheckoutProvider>,
}

ever_one_core::single_provider_slot!(SourceCheckout, inner, dyn CheckoutProvider);

impl std::fmt::Debug for SourceCheckout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceCheckout").finish_non_exhaustive()
    }
}

impl SourceCheckout {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the provider.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        provider: Arc<dyn CheckoutProvider>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(provider)
    }

    /// See [`CheckoutProvider::checkout`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn checkout(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: Option<&str>,
    ) -> Result<CheckoutSpec, OneError> {
        self.provider()?
            .checkout(workspace, resource_id, commit)
            .await
    }

    fn provider(&self) -> Result<Arc<dyn CheckoutProvider>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no source checkout is installed".into()))
    }

    /// See [`CheckoutProvider::build_source`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn build_source(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: Option<&str>,
    ) -> Result<BuildSource, OneError> {
        self.provider()?
            .build_source(workspace, resource_id, commit)
            .await
    }

    /// See [`CheckoutProvider::upload_url`]. The URL is a credential.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider, otherwise the provider's error.
    pub async fn upload_url(
        &self,
        workspace: WorkspaceId,
        source: &UploadSource,
    ) -> Result<String, OneError> {
        self.provider()?.upload_url(workspace, source).await
    }

    /// See [`CheckoutProvider::upload_to_file`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn upload_to_file(
        &self,
        workspace: WorkspaceId,
        upload_id: &str,
        target: &std::path::Path,
    ) -> Result<u64, OneError> {
        self.provider()?
            .upload_to_file(workspace, upload_id, target)
            .await
    }

    /// See [`CheckoutProvider::read_file`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn read_file(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        self.provider()?
            .read_file(workspace, resource_id, commit, path, max_bytes)
            .await
    }

    /// See [`CheckoutProvider::set_commit_status`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn set_commit_status(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: &str,
        status: &CommitStatus,
    ) -> Result<(), OneError> {
        self.provider()?
            .set_commit_status(workspace, resource_id, commit, status)
            .await
    }
}

/// A commit a resource's source resolved to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedCommit {
    /// The commit id.
    pub commit: String,
    /// The ref it was resolved from (`refs/heads/main`), or the commit itself for a pinned one.
    pub git_ref: String,
    /// Its message, when the host told (data, never instructions).
    pub message: Option<String>,
}

/// What the `sources` plugin provides behind [`SourceResolver`].
#[async_trait]
pub trait HeadResolver: Send + Sync {
    /// The commit `resource_id`'s source points at now: the bound branch's head, the newest tag
    /// matching the bound glob, or the pinned commit. Skip markers do not apply (a manual deploy
    /// ignores them, decision 20).
    ///
    /// # Errors
    /// [`OneError::NotFound`] for a resource without a Git source in `workspace`; the host's.
    async fn head(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
    ) -> Result<ResolvedCommit, OneError>;

    /// `commit` when the bound repository has it (manual and API deploys may name any commit
    /// reachable from it, decision 15).
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a malformed or unknown commit; as [`HeadResolver::head`].
    async fn commit(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: &str,
    ) -> Result<ResolvedCommit, OneError>;
}

/// The resolver slot.
#[derive(Clone, Default)]
pub struct SourceResolver {
    inner: ever_one_core::BoundSlot<dyn HeadResolver>,
}

ever_one_core::single_provider_slot!(SourceResolver, inner, dyn HeadResolver);

impl std::fmt::Debug for SourceResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceResolver").finish_non_exhaustive()
    }
}

impl SourceResolver {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the provider.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, provider: Arc<dyn HeadResolver>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(provider)
    }

    fn provider(&self) -> Result<Arc<dyn HeadResolver>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no source resolver is installed".into()))
    }

    /// See [`HeadResolver::head`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn head(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
    ) -> Result<ResolvedCommit, OneError> {
        self.provider()?.head(workspace, resource_id).await
    }

    /// See [`HeadResolver::commit`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn commit(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: &str,
    ) -> Result<ResolvedCommit, OneError> {
        self.provider()?
            .commit(workspace, resource_id, commit)
            .await
    }
}

/// A webhook `sources` installed, as the provider that receives its deliveries needs it: whose
/// it is and the secret to verify with. `Debug` never prints the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct InstalledHook {
    /// The workspace whose connection installed it (events carry it, so only that workspace's
    /// bindings are routed).
    pub workspace: WorkspaceId,
    /// The connection.
    pub connection: String,
    /// The repository it was installed on (`owner/name` when installed).
    pub repository: String,
    /// The host's stable repository id, when known.
    pub repo_external_id: Option<String>,
    /// The secret (unsealed for this one verification; never logged or stored by the provider).
    pub secret: String,
}

impl std::fmt::Debug for InstalledHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstalledHook")
            .field("workspace", &self.workspace)
            .field("connection", &self.connection)
            .field("repository", &self.repository)
            .field("repo_external_id", &self.repo_external_id)
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// What the `sources` plugin provides behind [`SourceHooks`].
#[async_trait]
pub trait HookRegistry: Send + Sync {
    /// The hook `hook_id` of `host`; `None` when there is none (an unknown hook and a wrong
    /// secret must answer alike, so the provider says the same for both).
    ///
    /// # Errors
    /// Storage failures.
    async fn find(&self, host: &str, hook_id: &str) -> Result<Option<InstalledHook>, OneError>;

    /// Records that a delivery to `hook_id` verified (`true`) or did not: a hook that keeps
    /// failing is polled instead (decision 21).
    ///
    /// # Errors
    /// Storage failures.
    async fn delivered(&self, host: &str, hook_id: &str, verified: bool) -> Result<(), OneError>;
}

/// The hooks slot: providers verify deliveries of connection-installed webhooks through it and
/// never read another plugin's tables.
#[derive(Clone, Default)]
pub struct SourceHooks {
    inner: ever_one_core::BoundSlot<dyn HookRegistry>,
}

ever_one_core::single_provider_slot!(SourceHooks, inner, dyn HookRegistry);

impl std::fmt::Debug for SourceHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceHooks").finish_non_exhaustive()
    }
}

impl SourceHooks {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the registry.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, registry: Arc<dyn HookRegistry>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(registry)
    }

    fn registry(&self) -> Option<Arc<dyn HookRegistry>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// See [`HookRegistry::find`]; `None` without a registry (no `sources` plugin: no hooks).
    ///
    /// # Errors
    /// The registry's.
    pub async fn find(&self, host: &str, hook_id: &str) -> Result<Option<InstalledHook>, OneError> {
        match self.registry() {
            Some(registry) => registry.find(host, hook_id).await,
            None => Ok(None),
        }
    }

    /// See [`HookRegistry::delivered`]; nothing without a registry.
    ///
    /// # Errors
    /// The registry's.
    pub async fn delivered(
        &self,
        host: &str,
        hook_id: &str,
        verified: bool,
    ) -> Result<(), OneError> {
        match self.registry() {
            Some(registry) => registry.delivered(host, hook_id, verified).await,
            None => Ok(()),
        }
    }
}

/// The connection id an anonymous [`crate::SourceCx`] carries (no row stands behind it).
pub const ANONYMOUS_CONNECTION: &str = "anonymous";

/// Who may read a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// Anyone, without a credential.
    Public,
    /// Only through a connection that may.
    Private,
}

/// What a person names a repository by, for [`RepoReader::locate`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLocator {
    /// The address as given: `https://host/owner/name`, `git@host:owner/name`, `host:owner/name`
    /// (a provider id before the colon), or `owner/name` with [`RepoLocator::host`].
    pub address: String,
    /// The provider id when the address does not name one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// A connection of the workspace to read through (`con_…`). `None`: the workspace's
    /// connections of that host are tried (installation, then token, then basic; at most 5), then
    /// an anonymous read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
}

/// A repository [`RepoReader::locate`] found, and how it is read: every later read names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocatedRepo {
    /// The host's provider id, the owner and the name.
    pub repo: crate::RepoRef,
    /// The connection that reads it (`con_…`); `None` when it is read anonymously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// Who may read it.
    pub visibility: Visibility,
    /// Its default branch.
    pub default_branch: String,
    /// The host's address for a self-managed instance; `None` for the provider's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// The host's stable id for it, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Its browser address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
}

/// Who reads, and for which workspace. The provider uses the workspace's stored connections only
/// for a principal that may read them (`sources:read`); for anyone else it reads anonymously,
/// so a caller that holds only its own plugin's permission never reads a private repository
/// through a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadCx {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The principal on whose behalf the read happens.
    pub principal: ever_one_core::Principal,
}

/// What the `sources` plugin provides behind [`RepoReader`] (spec 083 / H62): reads of a
/// repository before any resource is bound to it. Every read after `locate` names the
/// [`LocatedRepo`] it answered; its connection is loaded again, checked against the workspace and
/// the principal's `sources:read`, on every call, so another workspace's connection (or one the
/// caller may not use) is never used whatever the caller passes.
#[async_trait]
pub trait RepoReadProvider: Send + Sync {
    /// The repository `locator` names, read through a connection of the workspace (when the
    /// principal may use them) or anonymously; `None` when it does not exist or nothing the
    /// caller may use can read it ("not found, or private").
    ///
    /// # Errors
    /// [`OneError::Invalid`] for an address no configured host recognises, one that carries
    /// credentials or a query, or one that points at a private network; [`OneError::NotFound`]
    /// for a named connection the workspace does not have; [`OneError::Forbidden`] for a named
    /// connection the principal may not use; the host's errors (a connection's own failure when
    /// nothing else found the repository).
    async fn locate(
        &self,
        cx: &ReadCx,
        locator: &RepoLocator,
    ) -> Result<Option<LocatedRepo>, OneError>;

    /// Branches with their heads.
    ///
    /// # Errors
    /// The host's errors (`unsupported` on a host that cannot list them).
    async fn branches(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
    ) -> Result<Vec<crate::RefInfo>, OneError>;

    /// The commit `git_ref` points at; `None` when it does not exist.
    ///
    /// # Errors
    /// The host's errors.
    async fn resolve_ref(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
        git_ref: &str,
    ) -> Result<Option<String>, OneError>;

    /// Entries under `path` (`""` = the root) at `commit`, recursively, at most `limit`.
    ///
    /// # Errors
    /// The host's errors; `unsupported` on a host without a file API.
    async fn tree(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
        commit: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<crate::TreeEntry>, OneError>;

    /// A file's bytes at `commit`; `None` when absent.
    ///
    /// # Errors
    /// [`OneError::Invalid`] when it is larger than `max_bytes`; the host's errors;
    /// `unsupported` on a host without a file API.
    async fn blob(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
        commit: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError>;

    /// Public repositories of `host` whose name matches `query`; `page` from 1.
    ///
    /// # Errors
    /// `unsupported` on a host that cannot search; the host's errors.
    async fn search_public(
        &self,
        cx: &ReadCx,
        host: &str,
        query: &str,
        page: u32,
    ) -> Result<Vec<crate::SourceRepo>, OneError>;
}

/// The repository reader slot (spec 083 / H62): the deploy flow reads a repository through it
/// before anything is created. Empty, every call answers [`OneError::NotConfigured`].
#[derive(Clone, Default)]
pub struct RepoReader {
    inner: ever_one_core::BoundSlot<dyn RepoReadProvider>,
}

ever_one_core::single_provider_slot!(RepoReader, inner, dyn RepoReadProvider);

impl std::fmt::Debug for RepoReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoReader").finish_non_exhaustive()
    }
}

impl RepoReader {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the provider.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        provider: Arc<dyn RepoReadProvider>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(provider)
    }

    /// Whether a provider is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn provider(&self) -> Result<Arc<dyn RepoReadProvider>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no repository reader is installed".into()))
    }

    /// See [`RepoReadProvider::locate`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn locate(
        &self,
        cx: &ReadCx,
        locator: &RepoLocator,
    ) -> Result<Option<LocatedRepo>, OneError> {
        self.provider()?.locate(cx, locator).await
    }

    /// See [`RepoReadProvider::branches`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn branches(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
    ) -> Result<Vec<crate::RefInfo>, OneError> {
        self.provider()?.branches(cx, repo).await
    }

    /// See [`RepoReadProvider::resolve_ref`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn resolve_ref(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        self.provider()?.resolve_ref(cx, repo, git_ref).await
    }

    /// See [`RepoReadProvider::tree`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn tree(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
        commit: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<crate::TreeEntry>, OneError> {
        self.provider()?.tree(cx, repo, commit, path, limit).await
    }

    /// See [`RepoReadProvider::blob`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn blob(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
        commit: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        self.provider()?
            .blob(cx, repo, commit, path, max_bytes)
            .await
    }

    /// See [`RepoReadProvider::search_public`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn search_public(
        &self,
        cx: &ReadCx,
        host: &str,
        query: &str,
        page: u32,
    ) -> Result<Vec<crate::SourceRepo>, OneError> {
        self.provider()?.search_public(cx, host, query, page).await
    }
}

// ── the repository writer (spec 028 / H07: GitOps targets) ──────────────────────────────────────

/// Which workspace writes, through which of its connections. The provider loads the connection
/// again on every call and checks it belongs to the workspace, so a caller can never write
/// through another workspace's connection whatever it passes. The credential never leaves the
/// provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteCx {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The connection (`con_…`) the repository is written through.
    pub connection: String,
}

/// What the `sources` plugin provides behind [`RepoWriter`]: reads and change proposals on one
/// repository through a named workspace connection (a `GitOps` target's repository).
#[async_trait]
pub trait RepoWriteProvider: Send + Sync {
    /// The repository's default branch through the connection; `None` when the connection cannot
    /// read it.
    ///
    /// # Errors
    /// [`OneError::NotFound`] for a connection the workspace does not have;
    /// [`OneError::Invalid`] for a repository of another host; the host's errors.
    async fn default_branch(
        &self,
        cx: &WriteCx,
        repo: &crate::RepoRef,
    ) -> Result<Option<String>, OneError>;

    /// The commit `git_ref` points at; `None` when it does not exist.
    ///
    /// # Errors
    /// As [`RepoWriteProvider::default_branch`].
    async fn resolve_ref(
        &self,
        cx: &WriteCx,
        repo: &crate::RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError>;

    /// Entries under `path` at `commit`, recursively, at most `limit`.
    ///
    /// # Errors
    /// As [`RepoWriteProvider::default_branch`].
    async fn tree(
        &self,
        cx: &WriteCx,
        repo: &crate::RepoRef,
        commit: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<crate::TreeEntry>, OneError>;

    /// A file's bytes at `commit`; `None` when absent.
    ///
    /// # Errors
    /// As [`RepoWriteProvider::default_branch`].
    async fn blob(
        &self,
        cx: &WriteCx,
        repo: &crate::RepoRef,
        commit: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError>;

    /// See [`crate::VcsProvider::create_branch`].
    ///
    /// # Errors
    /// As there, and as [`RepoWriteProvider::default_branch`].
    async fn create_branch(
        &self,
        cx: &WriteCx,
        repo: &crate::RepoRef,
        name: &str,
        from_sha: &str,
    ) -> Result<(), OneError>;

    /// See [`crate::VcsProvider::commit_files`].
    ///
    /// # Errors
    /// As there.
    async fn commit_files(
        &self,
        cx: &WriteCx,
        repo: &crate::RepoRef,
        branch: &str,
        parent_sha: &str,
        files: &[crate::FileChange],
        message: &str,
    ) -> Result<String, OneError>;

    /// See [`crate::VcsProvider::open_change_request`].
    ///
    /// # Errors
    /// As there.
    async fn open_change_request(
        &self,
        cx: &WriteCx,
        repo: &crate::RepoRef,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<crate::ChangeRequest, OneError>;

    /// See [`crate::VcsProvider::change_request`].
    ///
    /// # Errors
    /// As there.
    async fn change_request(
        &self,
        cx: &WriteCx,
        repo: &crate::RepoRef,
        number: u64,
    ) -> Result<Option<crate::ChangeRequestState>, OneError>;

    /// See [`crate::VcsProvider::close_change_request`].
    ///
    /// # Errors
    /// As there.
    async fn close_change_request(
        &self,
        cx: &WriteCx,
        repo: &crate::RepoRef,
        number: u64,
        comment: &str,
    ) -> Result<(), OneError>;

    /// See [`crate::VcsProvider::merge_change_request`]. Unsupported unless the writer says so.
    ///
    /// # Errors
    /// As there.
    async fn merge_change_request(
        &self,
        cx: &WriteCx,
        repo: &crate::RepoRef,
        number: u64,
    ) -> Result<String, OneError> {
        let _ = (cx, repo, number);
        Err(crate::source::unsupported(
            "repo-writer",
            "merge_change_request",
        ))
    }
}

/// The repository writer slot (spec 028 / H07): a `GitOps` target proposes changes to its
/// repository through it. Empty, every call answers [`OneError::NotConfigured`].
#[derive(Clone, Default)]
pub struct RepoWriter {
    inner: ever_one_core::BoundSlot<dyn RepoWriteProvider>,
}

ever_one_core::single_provider_slot!(RepoWriter, inner, dyn RepoWriteProvider);

impl std::fmt::Debug for RepoWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoWriter").finish_non_exhaustive()
    }
}

impl RepoWriter {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the provider.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        provider: Arc<dyn RepoWriteProvider>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(provider)
    }

    /// The installed provider.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] when none is installed.
    pub fn provider(&self) -> Result<Arc<dyn RepoWriteProvider>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no repository writer is installed".into()))
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::{OneError, WorkspaceId};

    use super::{
        LocatedRepo, RepoLocator, RepoReader, SourceCheckout, SourceHooks, SourceResolver,
        Visibility,
    };

    /// Spec 083 / H62: the empty reader answers `NotConfigured` on every call.
    #[tokio::test]
    async fn an_empty_reader_says_so() {
        let ws = super::ReadCx {
            workspace: WorkspaceId::new(),
            principal: ever_one_core::Principal::Anonymous,
        };
        let reader = RepoReader::new();
        assert!(!reader.is_installed());
        let located = LocatedRepo {
            repo: crate::RepoRef {
                host: "fake".into(),
                owner: "o".into(),
                repo: "r".into(),
            },
            connection: None,
            visibility: Visibility::Public,
            default_branch: "main".into(),
            base_url: None,
            external_id: None,
            html_url: None,
        };
        let locator = RepoLocator {
            address: "fake:o/r".into(),
            ..RepoLocator::default()
        };
        assert!(matches!(
            reader.locate(&ws, &locator).await,
            Err(OneError::NotConfigured(_))
        ));
        assert!(matches!(
            reader.tree(&ws, &located, "abc", "", 10).await,
            Err(OneError::NotConfigured(_))
        ));
        assert!(matches!(
            reader.blob(&ws, &located, "abc", "a", 10).await,
            Err(OneError::NotConfigured(_))
        ));
        assert!(matches!(
            reader.search_public(&ws, "fake", "x", 1).await,
            Err(OneError::NotConfigured(_))
        ));
        // A located repository reads back as written (the deploy flow keeps it in its record).
        let wire = serde_json::to_value(&located).unwrap();
        assert_eq!(wire["visibility"], "public");
        assert!(wire.get("connection").is_none(), "{wire}");
        assert_eq!(
            serde_json::from_value::<LocatedRepo>(wire).unwrap(),
            located
        );
    }

    #[tokio::test]
    async fn empty_slots_say_so() {
        let ws = WorkspaceId::new();
        assert!(matches!(
            SourceCheckout::new().checkout(ws, "res_x", None).await,
            Err(OneError::NotConfigured(_))
        ));
        assert!(matches!(
            SourceCheckout::new()
                .upload_url(
                    ws,
                    &super::UploadSource {
                        resource_id: "res_x".into(),
                        upload_id: "upl_x".into(),
                        sha256: "f".repeat(64),
                        size_bytes: 123,
                        entries: 1,
                    }
                )
                .await,
            Err(OneError::NotConfigured(_))
        ));
        assert!(matches!(
            SourceResolver::new().head(ws, "res_x").await,
            Err(OneError::NotConfigured(_))
        ));
        // No registry: no hook is known, and nothing is recorded.
        assert!(
            SourceHooks::new()
                .find("gitlab", "hk_x")
                .await
                .unwrap()
                .is_none()
        );
        SourceHooks::new()
            .delivered("gitlab", "hk_x", false)
            .await
            .unwrap();
    }
}
