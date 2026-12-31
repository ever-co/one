//! The slots other plugins reach the resource model through (spec 022 / H01 decisions 7a, 24).
//!
//! Each slot is a shared resource the composition root creates empty; its provider installs into
//! it at `init`, and a caller never depends on the provider plugin (constitution I). Every slot
//! answers [`OneError::NotConfigured`] (or an empty answer) while nobody has filled it.
//!
//! - [`Releases`]: create the immutable release row of decision 15 (spec H10's pipeline, and the
//!   `deployments` plugin for Zero renders, decision 16), and the image digests retention keeps
//!   (decision 17; read by spec H11's registry GC and H05's image prune). Filled by `resources`.
//! - [`Resources`]: per-ref instances of a resource (spec H12 fills the request type and the
//!   behaviour). Filled by `resources`.
//! - [`Placement`]: validates a placement against a target (spec H03; the `compute` plugin fills
//!   it). Empty, a placement is checked for its shape only.
//! - [`ObjectResolvers`]: "what is this id" for every `<prefix>_<ULID>` id, after the owner's own
//!   access check (the global lookup of specs H25 and H36).
//! - [`ResourceCatalog`]: reads of resources, environments and releases for the platform's own
//!   work (spec H09's configuration resolver and drift check). Filled by `resources`. It checks
//!   no permission: callers act for the platform, or check the person's permission first.
//! - [`PreviewShares`]: the template resources a preview reaches by name (spec H12 decision 15,
//!   `shared`), which the catalog's ref lookup asks last. Filled by `previews`.
//!
//! **A deliberate difference from the plan's sketch:** `Releases::create` takes no database
//! connection. Under per-plugin database roles (spec 010) a caller's connection cannot write
//! `p_resources`, so the provider writes in its own transaction and the caller records the
//! returned id in its own row.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{AccessScope, AccountId, OneError, Principal, SlotBinding, WorkspaceId};
use ever_one_deploy_api::workload::Workload;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{Condition, EnvironmentKind, Phase, PlacementSpec};
use crate::schema::Problem;

/// The binding of a single-provider shared slot of this module: the server binds a copy to each
/// plugin from the root's copy, and a bound copy cannot be bound again ([`SlotBinding`]), so no
/// plugin turns its copy into another plugin's or into the provider's.
macro_rules! bindable {
    ($slot:ident, $name:literal) => {
        impl $slot {
            #[doc = concat!(
                "A copy of this slot (the same provider, installed or not) bound to `plugin`, ",
                "which does not provide it: its `install` is refused. The server binds each ",
                "plugin's copy from the root's."
            )]
            ///
            /// # Errors
            /// `not-the-root` (forbidden) when this copy is bound already.
            pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
                Ok(Self {
                    inner: Arc::clone(&self.inner),
                    binding: self.binding.bind($name, plugin, false)?,
                })
            }

            #[doc = concat!(
                "[`", stringify!($slot), "::bound_to`] for the plugin that provides the slot: ",
                "its copy may also install the provider."
            )]
            ///
            /// # Errors
            /// `not-the-root` (forbidden) when this copy is bound already.
            pub fn bound_as_provider(&self, plugin: &'static str) -> Result<Self, OneError> {
                Ok(Self {
                    inner: Arc::clone(&self.inner),
                    binding: self.binding.bind($name, plugin, true)?,
                })
            }
        }
    };
}

bindable!(Releases, "releases");
bindable!(Resources, "resources");
bindable!(Placement, "placement");
bindable!(ResourceCatalog, "resource catalog");
bindable!(ResourceSpecs, "resource reader");

/// Where a new release belongs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseTarget {
    /// An existing resource, by id.
    Resource(String),
    /// The `zero-site` resource of a Zero project's environment (decision 16), created on first
    /// use.
    ZeroSite {
        /// The workspace.
        workspace: WorkspaceId,
        /// The project's id.
        project_id: String,
        /// The environment's name.
        environment: String,
    },
}

/// A first private container release. The signature is a full reference
/// alongside the S6 package. The three hashes identify the reviewed bytes.
/// They carry no approval. Ordinary image rollouts cannot consume this release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivateAppBundle {
    /// Immutable registry reference to the signature manifest.
    pub signature: String,
    /// SHA-256 of the signed attachment.
    pub attachment: String,
    /// SHA-256 of the trusted public key.
    pub publisher: String,
    /// SHA-256 of the packaged App document.
    pub document: String,
}

/// Where a release's content came from (stored as `source`; references and ids, never values).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseSource {
    /// Immutable App package reference for registry retention. It conveys no
    /// signature approval, permission or authorization to deploy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// Requires signed App stage reconciliation and gateway confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_app: Option<PrivateAppBundle>,
    /// The commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The ref it was built from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// The build that produced the images (spec H11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    /// The Zero deployment that recorded it (decision 16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    /// Image references by process, each `registry/repository@digest`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub images: BTreeMap<String, String>,
}

/// A release to create.
#[derive(Debug, Clone)]
pub struct NewRelease {
    /// Where it belongs.
    pub target: ReleaseTarget,
    /// The resolved workload (holds references, never secret values).
    pub workload: Workload,
    /// The hash of the non-secret configuration snapshot the workload was compiled with.
    pub config_hash: String,
    /// Where it came from.
    pub source: ReleaseSource,
    /// Why (`deploy`, `rollback`, `config-changed`).
    pub reason: Option<String>,
    /// Who.
    pub created_by: Option<AccountId>,
}

/// A release of a resource's current spec, compiled with its resolved configuration (spec H09):
/// what spec H10's pipeline asks for once a build has produced digests. The provider compiles the
/// kind's spec, asks the configuration resolver (`ever_one_secrets_api::config`) for every
/// process's environment (names, plain values and pinned secret references, never a secret value)
/// and stores the release with the configuration's hash.
#[derive(Debug, Clone, Default)]
pub struct SpecRelease {
    /// Require this exact spec generation for a source-pinned release.
    pub expected_generation: Option<i64>,
    /// The resource, by id.
    pub resource_id: String,
    /// Where its content came from (commit, ref and build become predefined values).
    pub source: ReleaseSource,
    /// The deployment that asks (`EVER_ONE_DEPLOYMENT`).
    pub deployment_id: Option<String>,
    /// Why (`deploy`, `config-changed`).
    pub reason: Option<String>,
    /// Who.
    pub created_by: Option<AccountId>,
}

/// A created release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreatedRelease {
    /// `rel_<ULID>`.
    pub id: String,
    /// The resource it belongs to.
    pub resource_id: String,
    /// The workload's hash.
    pub workload_hash: String,
}

/// Which releases a retention question is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepScope {
    /// Every workspace.
    All,
    /// One workspace.
    Workspace(WorkspaceId),
    /// One resource.
    Resource(String),
}

/// What a program observed of a resource on its target (decision 10: only programs write a
/// resource's status, from what targets report).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    /// The resource, by id.
    pub resource_id: String,
    /// The phase it is in now.
    pub phase: Phase,
    /// The generation the target has converged to, when the report is of a converged target.
    /// A resource's `observed_generation` never goes back.
    pub observed_generation: Option<i64>,
    /// The release the target converged to. When it is named, `observed_generation` advances
    /// only if that release was cut from the resource's spec as it stands: a rollback to an
    /// older release runs, but the resource has not converged to its newest spec.
    pub release_id: Option<String>,
    /// A condition to set, replacing the one of the same type.
    pub condition: Option<Condition>,
}

/// Identity the deployments controller reopens after live confirmation.
/// A matching replay can finish recording the original publication.
#[derive(Clone, Copy)]
pub struct PrivateActivation<'a> {
    /// Owning workspace.
    pub workspace: WorkspaceId,
    /// Original resource and reviewed generation.
    pub resource: &'a str,
    /// Generation the operator authorized.
    pub generation: i64,
    /// Controller deployment.
    pub deployment: &'a str,
    /// Immutable private release.
    pub release: &'a str,
}

/// What the `resources` plugin provides behind [`Releases`].
#[async_trait]
pub trait ReleaseStore: Send + Sync {
    /// Creates an immutable release row.
    ///
    /// # Errors
    /// An unknown resource, an invalid workload, storage failures.
    async fn create(&self, release: NewRelease) -> Result<CreatedRelease, OneError>;

    /// Image and App package references (`registry/repository@digest`) kept for rollback.
    ///
    /// # Errors
    /// Storage failures.
    async fn keep_set(&self, scope: KeepScope) -> Result<Vec<String>, OneError>;

    /// Records that a release's resource now runs it (a deployment went live, a promotion, a
    /// rollback): retention always keeps the current release (decision 17). Moving to a release
    /// never creates one, so a rollback creates no build.
    ///
    /// # Errors
    /// An unknown release, storage failures.
    async fn set_current(&self, release_id: &str) -> Result<(), OneError>;

    /// Record the first confirmed private App on this exact generation.
    ///
    /// # Errors
    /// Unsupported, different current release, changed generation or ownership.
    async fn activate_private(&self, _: PrivateActivation<'_>) -> Result<(), OneError> {
        Err(OneError::NotConfigured(
            "private App activation is unavailable".into(),
        ))
    }

    /// Creates a release from a resource's current spec and resolved configuration (spec H09). Not
    /// provided by default.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] by default; the provider's (a spec that does not compile,
    /// configuration that does not resolve, naming each problem).
    async fn create_from_spec(&self, release: SpecRelease) -> Result<CreatedRelease, OneError> {
        let _ = release;
        Err(OneError::NotConfigured(
            "this release store cannot compile specs".into(),
        ))
    }

    /// Records what a rollout observed of a resource: its phase, the generation its target has
    /// converged to and one condition (spec 024 / H03 decision 12). A deleted or unknown resource
    /// is not an error: the report is of something that is gone. Not provided by default.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] by default; storage failures.
    async fn report_status(&self, report: StatusReport) -> Result<(), OneError> {
        let _ = report;
        Err(OneError::NotConfigured(
            "this release store records no status".into(),
        ))
    }
}

/// The releases slot. The server binds each plugin's copy ([`Releases::bound_to`]); only the
/// root's copy and the providing plugin's install the store.
#[derive(Clone, Default)]
pub struct Releases {
    inner: Arc<RwLock<Option<Arc<dyn ReleaseStore>>>>,
    binding: SlotBinding,
}

impl std::fmt::Debug for Releases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Releases").finish_non_exhaustive()
    }
}

impl Releases {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the provider, through the root's copy or the providing plugin's only.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy; the provider is unchanged.
    pub fn install(&self, store: Arc<dyn ReleaseStore>) -> Result<(), OneError> {
        self.binding.may_install("releases")?;
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = Some(store);
        Ok(())
    }

    /// Whether a provider is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn store(&self) -> Result<Arc<dyn ReleaseStore>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no release store is installed".into()))
    }

    /// Creates a release (see [`ReleaseStore::create`]).
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn create(&self, release: NewRelease) -> Result<CreatedRelease, OneError> {
        if release.source.private_app.is_some() && self.binding.caller() != Some("deployments") {
            return Err(OneError::forbidden(
                "private releases require the deployments controller",
            ));
        }
        self.store()?.create(release).await
    }

    /// The digests retention keeps; empty without a provider (nothing is known to keep, and
    /// nothing may be collected on that basis: callers treat "not installed" as "keep all").
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn keep_set(&self, scope: KeepScope) -> Result<Vec<String>, OneError> {
        self.store()?.keep_set(scope).await
    }

    /// See [`ReleaseStore::set_current`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn set_current(&self, release_id: &str) -> Result<(), OneError> {
        self.store()?.set_current(release_id).await
    }

    /// See [`ReleaseStore::activate_private`]. Only deployments can
    /// report the live receipt of a private App.
    ///
    /// # Errors
    /// Wrong caller or a mismatch reported by the store.
    pub async fn activate_private(
        &self,
        activation: PrivateActivation<'_>,
    ) -> Result<(), OneError> {
        if self.binding.caller() != Some("deployments") {
            return Err(OneError::forbidden(
                "private activation requires the deployments controller",
            ));
        }
        self.store()?.activate_private(activation).await
    }

    /// See [`ReleaseStore::create_from_spec`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn create_from_spec(&self, release: SpecRelease) -> Result<CreatedRelease, OneError> {
        self.store()?.create_from_spec(release).await
    }

    /// See [`ReleaseStore::report_status`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn report_status(&self, report: StatusReport) -> Result<(), OneError> {
        self.store()?.report_status(report).await
    }
}

/// A per-ref instance of a template resource (spec 033 / H12 decision 2): the template's kind,
/// name and spec in its project's `preview` environment, under the ref's key. Only the `previews`
/// plugin asks for one.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InstanceRequest {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// Who asks (the audit names them): a person, or the platform for a trigger.
    pub principal: Principal,
    /// The template: a base resource of the workspace, by id.
    pub base: String,
    /// The ref key (`pr:42`, `branch:feature/x`), as the `deploy` contract's `PreviewRef::key`.
    pub ref_key: String,
    /// When the instance expires (its preview's lifetime); `None` for no expiry of its own.
    pub expires_at: Option<time::OffsetDateTime>,
    /// Its data is not exported before a destroy (H12 decision 17).
    pub disposable: bool,
    /// A JSON merge patch (RFC 7386) over the template's spec: what the instance runs differently
    /// (its source's ref, its size). `None`: the template's spec as it is.
    pub overrides: Option<Value>,
    /// For an untrusted head (decision 11): the instance is marked untrusted, and stays so once
    /// marked, whatever later requests say.
    pub untrusted: bool,
}

impl InstanceRequest {
    /// A request, for `principal` in `workspace`, for the instance of `base` at `ref_key`.
    #[must_use]
    pub fn new(
        workspace: WorkspaceId,
        principal: Principal,
        base: impl Into<String>,
        ref_key: impl Into<String>,
    ) -> Self {
        Self {
            workspace,
            principal,
            base: base.into(),
            ref_key: ref_key.into(),
            expires_at: None,
            disposable: false,
            overrides: None,
            untrusted: false,
        }
    }

    /// For an untrusted head (decision 11).
    #[must_use]
    pub const fn untrusted(mut self) -> Self {
        self.untrusted = true;
        self
    }

    /// With `patch` merged over the template's spec (RFC 7386: `null` removes a key).
    #[must_use]
    pub fn with_overrides(mut self, patch: Value) -> Self {
        self.overrides = Some(patch);
        self
    }

    /// Expiring at `at`.
    #[must_use]
    pub const fn expiring(mut self, at: time::OffsetDateTime) -> Self {
        self.expires_at = Some(at);
        self
    }

    /// With data that is not exported before a destroy.
    #[must_use]
    pub const fn disposable(mut self) -> Self {
        self.disposable = true;
        self
    }
}

/// Who asks the resource model about resources managed elsewhere (spec 080 / H59): the plugin that
/// registered their kind ([`crate::kinds::KindRegistration::owner`]), acting for a principal in a
/// workspace. The provider refuses another plugin, and a principal who is not a member of the
/// workspace (the platform's own clean-up, [`Principal::System`], may only remove).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OwnedBy {
    /// The plugin's manifest id.
    pub plugin: &'static str,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// Who asks (the audit names them).
    pub principal: Principal,
}

impl OwnedBy {
    /// `plugin`, for `principal` in `workspace`.
    #[must_use]
    pub const fn new(plugin: &'static str, workspace: WorkspaceId, principal: Principal) -> Self {
        Self {
            plugin,
            workspace,
            principal,
        }
    }
}

/// A resource a plugin keeps for something that runs outside the platform's deploys (spec 080 /
/// H59: an adopted thing). Its kind is one the plugin registered as
/// [`crate::kinds::KindRegistration::managed_elsewhere`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OwnedResource {
    /// Who asks: the kind's owner, for a member of the workspace.
    pub by: OwnedBy,
    /// The project, by id; it must be the workspace's.
    pub project_id: String,
    /// The environment, by name. A built-in one (`production`, `preview`, `development`) is made
    /// when the project lacks it; any other must exist.
    pub environment: String,
    /// The kind.
    pub kind: String,
    /// The name it should get, in any words: the provider makes a valid resource name of it and,
    /// when that is taken in the environment, adds `-2`, `-3`, … .
    pub name: String,
    /// The spec (checked against the kind's schema).
    pub spec: Value,
    /// Its labels; system ones (`ever.*`, such as [`crate::labels::RUNS_ON`]) included, which a
    /// person cannot change afterwards. None by default.
    pub labels: crate::labels::Labels,
}

impl OwnedResource {
    /// With these labels (see [`OwnedResource::labels`]).
    #[must_use]
    pub fn with_labels(mut self, labels: crate::labels::Labels) -> Self {
        self.labels = labels;
        self
    }

    /// A request for a resource of `kind` called after `name` in `project_id`'s `environment`.
    #[must_use]
    pub fn new(
        by: OwnedBy,
        project_id: impl Into<String>,
        environment: impl Into<String>,
        kind: impl Into<String>,
        name: impl Into<String>,
        spec: Value,
    ) -> Self {
        Self {
            by,
            project_id: project_id.into(),
            environment: environment.into(),
            kind: kind.into(),
            name: name.into(),
            spec,
            labels: crate::labels::Labels::new(),
        }
    }
}

/// Which resources managed elsewhere [`Resources::list_owned`] lists: a plugin's live resources of
/// one of its kinds, made before a moment, in id order (the owner's clean-up of resources it no
/// longer accounts for, spec 080 / H59).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OwnedQuery {
    /// The kind's owner (the provider refuses another plugin).
    pub plugin: &'static str,
    /// The kind.
    pub kind: String,
    /// Only resources at least this old (one being made is not listed).
    pub older_than: std::time::Duration,
    /// Only this workspace's; every workspace's when `None`.
    pub workspace: Option<WorkspaceId>,
    /// Only ids after this one (the next page).
    pub after: Option<String>,
    /// At most this many (the provider caps it).
    pub limit: u32,
}

impl OwnedQuery {
    /// The default page size.
    pub const PAGE: u32 = 500;

    /// `plugin`'s live resources of `kind` at least `older_than` old, in every workspace.
    #[must_use]
    pub fn new(
        plugin: &'static str,
        kind: impl Into<String>,
        older_than: std::time::Duration,
    ) -> Self {
        Self {
            plugin,
            kind: kind.into(),
            older_than,
            workspace: None,
            after: None,
            limit: Self::PAGE,
        }
    }

    /// Only `workspace`'s.
    #[must_use]
    pub const fn in_workspace(mut self, workspace: WorkspaceId) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// Only ids after `id`.
    #[must_use]
    pub fn after(mut self, id: impl Into<String>) -> Self {
        self.after = Some(id.into());
        self
    }

    /// At most `limit`.
    #[must_use]
    pub const fn limit(mut self, limit: u32) -> Self {
        self.limit = limit;
        self
    }
}

/// A resource [`Resources::list_owned`] lists.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OwnedListed {
    /// `res_<ULID>`.
    pub id: String,
    /// Its workspace.
    pub workspace: WorkspaceId,
}

impl OwnedListed {
    /// The resource `id` of `workspace`.
    #[must_use]
    pub fn new(id: impl Into<String>, workspace: WorkspaceId) -> Self {
        Self {
            id: id.into(),
            workspace,
        }
    }
}

/// A resource made through [`Resources::create_owned`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnedCreated {
    /// `res_<ULID>`.
    pub id: String,
    /// The name it got.
    pub name: String,
    /// The project's id.
    pub project_id: String,
    /// The environment's id.
    pub environment_id: String,
    /// The environment's name.
    pub environment: String,
}

/// What the `resources` plugin provides behind [`Resources`].
#[async_trait]
pub trait ResourceInstances: Send + Sync {
    /// Creates the per-ref instance, or returns the one that exists for the template and ref;
    /// its id.
    ///
    /// # Errors
    /// The provider's: a template that is not a live base resource of the workspace (not found),
    /// a ref key [`ever_one_deploy_api::PreviewRef::key`] could not have written (invalid), a
    /// project without a `preview` environment (not found), the name taken in it for that ref by
    /// another template's instance (conflict), a kind managed elsewhere (forbidden).
    async fn create_instance(&self, request: InstanceRequest) -> Result<String, OneError>;

    /// Removes a per-ref instance by id and purges its row at once, its definition archived. The
    /// caller has removed its workload first. An instance that is gone already is not an error.
    ///
    /// # Errors
    /// The provider's: an id that names a base resource (conflict).
    async fn remove_instance(&self, id: &str) -> Result<(), OneError>;

    /// Creates a resource of a kind managed elsewhere (spec 080), with its event and audit entry.
    /// Not provided by default.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] by default; the provider's: a kind that is not managed
    /// elsewhere or not `request.by.plugin`'s (forbidden), a principal who is not a member of the
    /// workspace, a project or environment that is not the workspace's (not found), a spec its
    /// kind refuses.
    async fn create_owned(&self, request: OwnedResource) -> Result<OwnedCreated, OneError> {
        let _ = request;
        Err(OneError::NotConfigured(
            "this resource store keeps no resources managed elsewhere".into(),
        ))
    }

    /// Removes the resource `id` of `kind`, a kind managed elsewhere (spec 080): what it stood for
    /// is not touched. A resource that is gone already is not an error. Not provided by default.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] by default; the provider's: a kind that is not `by.plugin`'s
    /// (forbidden), a principal who is not a member of the workspace (the platform,
    /// [`Principal::System`], may remove), a resource of another kind (invalid).
    async fn remove_owned(&self, by: &OwnedBy, kind: &str, id: &str) -> Result<(), OneError> {
        let _ = (by, kind, id);
        Err(OneError::NotConfigured(
            "this resource store keeps no resources managed elsewhere".into(),
        ))
    }

    /// Lists live resources of a kind managed elsewhere (see [`OwnedQuery`]), in id order. Not
    /// provided by default.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] by default; the provider's: a kind that is not
    /// `query.plugin`'s (forbidden).
    async fn list_owned(&self, query: OwnedQuery) -> Result<Vec<OwnedListed>, OneError> {
        let _ = query;
        Err(OneError::NotConfigured(
            "this resource store keeps no resources managed elsewhere".into(),
        ))
    }

    /// Whether `by` may create resources of `kind`: the checks of
    /// [`ResourceInstances::create_owned`] that depend only on who asks (the kind's owner, a
    /// member of the workspace). [`Resources::owned_maker`] asks once for many resources. Not
    /// provided by default.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] by default; the provider's, as `create_owned`'s.
    async fn may_create_owned(&self, by: &OwnedBy, kind: &str) -> Result<(), OneError> {
        let _ = (by, kind);
        Err(OneError::NotConfigured(
            "this resource store keeps no resources managed elsewhere".into(),
        ))
    }

    /// [`ResourceInstances::create_owned`] for a request whose `by` and `kind` already passed
    /// [`ResourceInstances::may_create_owned`]: reached only through an [`OwnedMaker`], which
    /// holds the provider and checks that each request is the one it was made for. By default,
    /// `create_owned` (which asks again).
    ///
    /// # Errors
    /// As `create_owned`'s, without those about who asks.
    async fn create_owned_checked(&self, request: OwnedResource) -> Result<OwnedCreated, OneError> {
        self.create_owned(request).await
    }
}

/// Makes resources of one kind managed elsewhere for one principal of one plugin in one workspace,
/// the right to do so asked once ([`Resources::owned_maker`]): an adoption of 200 items does not
/// look the principal's permissions up 200 times. It lives as long as the work it was made for; a
/// principal who loses the right meanwhile is refused by the next maker, not by this one.
pub struct OwnedMaker {
    provider: Arc<dyn ResourceInstances>,
    by: OwnedBy,
    kind: String,
}

impl std::fmt::Debug for OwnedMaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedMaker")
            .field("by", &self.by)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl OwnedMaker {
    /// Makes one resource (see [`ResourceInstances::create_owned`]) without asking again whether
    /// its `by` may.
    ///
    /// # Errors
    /// [`OneError::Invalid`] (`not-this-maker`) for a request of another plugin, workspace,
    /// principal or kind than the maker's; the provider's.
    pub async fn create(&self, request: OwnedResource) -> Result<OwnedCreated, OneError> {
        if request.by.plugin != self.by.plugin
            || request.by.workspace != self.by.workspace
            || request.by.principal != self.by.principal
            || request.kind != self.kind
        {
            return Err(OneError::invalid(format!(
                "not-this-maker: this maker makes `{}` resources for the `{}` plugin and one \
                 principal of one workspace",
                self.kind, self.by.plugin
            )));
        }
        self.provider.create_owned_checked(request).await
    }
}

/// The resources slot. The host gives each plugin its own copy, bound to it
/// ([`Resources::bound_to`]): what it asks about resources managed elsewhere is asked for that
/// plugin only (a request naming another plugin, a string any caller can write, is refused before
/// it reaches the provider). Only the copy of the plugin that provides the resource model
/// ([`Resources::bound_as_provider`]) and the root's own copy install the provider.
#[derive(Clone, Default)]
pub struct Resources {
    inner: Arc<RwLock<Option<Arc<dyn ResourceInstances>>>>,
    binding: SlotBinding,
}

impl std::fmt::Debug for Resources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resources").finish_non_exhaustive()
    }
}

impl Resources {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Refuses a request that names another plugin than the one this copy is bound to
    /// (`OwnedBy::plugin`, `OwnedQuery::plugin`).
    fn speaks_for(&self, plugin: &str) -> Result<(), OneError> {
        self.binding.speaks_for("resources", plugin)
    }

    /// Installs the provider, through the root's own copy or the providing plugin's
    /// ([`Self::bound_as_provider`]) only: every copy shares the provider, so any other plugin's
    /// would replace it for every plugin.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy; the provider is unchanged.
    pub fn install(&self, provider: Arc<dyn ResourceInstances>) -> Result<(), OneError> {
        self.binding.may_install("resources")?;
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = Some(provider);
        Ok(())
    }

    /// Whether a provider is installed (without one, no resource can be made through the slot).
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn provider(&self) -> Result<Arc<dyn ResourceInstances>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no resource store is installed".into()))
    }

    /// See [`ResourceInstances::create_instance`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn create_instance(&self, request: InstanceRequest) -> Result<String, OneError> {
        self.provider()?.create_instance(request).await
    }

    /// See [`ResourceInstances::remove_instance`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn remove_instance(&self, id: &str) -> Result<(), OneError> {
        self.provider()?.remove_instance(id).await
    }

    /// See [`ResourceInstances::create_owned`].
    ///
    /// # Errors
    /// `not-the-caller` (forbidden) for another plugin than this copy's;
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn create_owned(&self, request: OwnedResource) -> Result<OwnedCreated, OneError> {
        self.speaks_for(request.by.plugin)?;
        self.provider()?.create_owned(request).await
    }

    /// A maker of `kind` resources for `by`, once the provider said `by` may make them
    /// ([`ResourceInstances::may_create_owned`]); see [`OwnedMaker`].
    ///
    /// # Errors
    /// `not-the-caller` (forbidden) for another plugin than this copy's;
    /// [`OneError::NotConfigured`] without a provider; the provider's refusal.
    pub async fn owned_maker(&self, by: OwnedBy, kind: &str) -> Result<OwnedMaker, OneError> {
        self.speaks_for(by.plugin)?;
        let provider = self.provider()?;
        provider.may_create_owned(&by, kind).await?;
        Ok(OwnedMaker {
            provider,
            by,
            kind: kind.to_owned(),
        })
    }

    /// See [`ResourceInstances::remove_owned`].
    ///
    /// # Errors
    /// `not-the-caller` (forbidden) for another plugin than this copy's;
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn remove_owned(&self, by: &OwnedBy, kind: &str, id: &str) -> Result<(), OneError> {
        self.speaks_for(by.plugin)?;
        self.provider()?.remove_owned(by, kind, id).await
    }

    /// See [`ResourceInstances::list_owned`].
    ///
    /// # Errors
    /// `not-the-caller` (forbidden) for another plugin than this copy's;
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn list_owned(&self, query: OwnedQuery) -> Result<Vec<OwnedListed>, OneError> {
        self.speaks_for(query.plugin)?;
        self.provider()?.list_owned(query).await
    }
}

/// What a placement is checked against.
#[derive(Debug, Clone, Copy)]
pub struct PlacementRequest<'a> {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// Who asks (their right to use the target is part of the check).
    pub principal: &'a Principal,
    /// The resource's kind.
    pub kind: &'a str,
    /// The environment's name.
    pub environment: &'a str,
    /// The placement.
    pub placement: &'a PlacementSpec,
    /// The resource's workload, when its kind compiles one from the spec as it stands (an image
    /// named by tag is resolved only at release time, so there is none then): what the target's
    /// capabilities are checked against. `None` for an environment's default placement.
    pub workload: Option<&'a ever_one_deploy_api::workload::Workload>,
    /// The resource is already placed on this target and only its spec changes: the workspace's
    /// policy and the offer are not applied again (a policy applies to the next placement), only
    /// what the changed workload needs of the target is checked.
    pub placed: bool,
}

/// What the `compute` plugin provides behind [`Placement`] (spec H03).
#[async_trait]
pub trait PlacementValidator: Send + Sync {
    /// The problems with a placement; empty when it is acceptable.
    ///
    /// # Errors
    /// Storage failures (a refusal is a problem, not an error).
    async fn validate(&self, request: PlacementRequest<'_>) -> Result<Vec<Problem>, OneError>;
}

/// The placement slot. The server binds each plugin's copy ([`Placement::bound_to`]); only the
/// root's copy and the providing plugin's install the validator.
#[derive(Clone, Default)]
pub struct Placement {
    inner: Arc<RwLock<Option<Arc<dyn PlacementValidator>>>>,
    binding: SlotBinding,
}

impl std::fmt::Debug for Placement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Placement").finish_non_exhaustive()
    }
}

impl Placement {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the validator, through the root's copy or the providing plugin's only.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy; the validator is unchanged.
    pub fn install(&self, validator: Arc<dyn PlacementValidator>) -> Result<(), OneError> {
        self.binding.may_install("placement")?;
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = Some(validator);
        Ok(())
    }

    /// Whether a validator is installed (without one, no target exists to run anything on).
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// The problems with a placement: none without a validator (its shape was checked when it
    /// was parsed; spec H03 checks targets).
    ///
    /// # Errors
    /// The validator's.
    pub async fn validate(&self, request: PlacementRequest<'_>) -> Result<Vec<Problem>, OneError> {
        let validator = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match validator {
            Some(v) => v.validate(request).await,
            None => Ok(Vec::new()),
        }
    }
}

/// What an id names, for a caller allowed to read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObjectRef {
    /// The id.
    pub id: String,
    /// What it is (`environment`, `resource`, `release`).
    pub kind: String,
    /// Its name, for a person.
    pub name: String,
    /// The project it belongs to, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// The console path that shows it.
    pub path: String,
    /// Anything else the owner adds (non-secret).
    #[serde(skip_serializing_if = "Value::is_null")]
    pub extra: Value,
}

/// Answers "what is this id" for one prefix, after its owner's own access check.
#[async_trait]
pub trait ObjectResolver: Send + Sync {
    /// The object `id` names, or `None` when there is none **or the caller may not read it**
    /// (the two are indistinguishable, the tenancy rule).
    ///
    /// # Errors
    /// Storage failures.
    async fn resolve(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ObjectRef>, OneError>;
}

/// Why a prefix was not registered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrefixError {
    /// Not 2–8 lower-case letters.
    #[error("`{0}` is not an id prefix")]
    Invalid(String),
    /// Another owner registered it.
    #[error("id prefix `{0}` is registered twice")]
    Taken(String),
}

/// The global id lookup: one resolver per prefix.
#[derive(Clone, Default)]
pub struct ObjectResolvers {
    inner: Arc<RwLock<BTreeMap<String, Arc<dyn ObjectResolver>>>>,
}

impl std::fmt::Debug for ObjectResolvers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectResolvers")
            .field("prefixes", &self.prefixes())
            .finish()
    }
}

impl ObjectResolvers {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the resolver of `prefix`.
    ///
    /// # Errors
    /// An invalid prefix, or one another owner holds.
    pub fn register(
        &self,
        prefix: &str,
        resolver: Arc<dyn ObjectResolver>,
    ) -> Result<(), PrefixError> {
        if !crate::ids::valid_prefix(prefix) {
            return Err(PrefixError::Invalid(prefix.to_owned()));
        }
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if map.contains_key(prefix) {
            return Err(PrefixError::Taken(prefix.to_owned()));
        }
        map.insert(prefix.to_owned(), resolver);
        Ok(())
    }

    /// Every registered prefix, sorted.
    #[must_use]
    pub fn prefixes(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// What `id` names for `principal` in `workspace`: `None` for a malformed id, an unknown
    /// prefix, a missing object or one the caller may not read.
    ///
    /// # Errors
    /// The resolver's storage failures.
    pub async fn resolve(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ObjectRef>, OneError> {
        let Some(prefix) = crate::ids::prefix_of(id) else {
            return Ok(None);
        };
        let resolver = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(prefix)
            .cloned();
        match resolver {
            Some(r) => r.resolve(principal, workspace, id).await,
            None => Ok(None),
        }
    }
}

/// A resource as the catalog reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResourceInfo {
    /// `res_<ULID>`.
    pub id: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The project's id.
    pub project_id: String,
    /// The environment's id.
    pub environment_id: String,
    /// The environment's name.
    pub environment_name: String,
    /// The environment's kind.
    pub environment_kind: EnvironmentKind,
    /// The resource's name.
    pub name: String,
    /// The kind.
    pub kind: String,
    /// The desired spec.
    pub spec: Value,
    /// The release it runs now.
    pub current_release_id: Option<String>,
    /// A per-ref instance's ref (`pr:42`; spec 033 / H12), empty for a base resource.
    pub ref_key: String,
    /// Made for an untrusted head (spec 033 / H12 decision 11): its builds and releases get no
    /// secrets, its builds run only on isolated builders, and no deploy hook deploys it.
    pub untrusted: bool,
}

/// An environment as the catalog reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnvironmentInfo {
    /// `env_<ULID>`.
    pub id: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The project's id.
    pub project_id: String,
    /// The name.
    pub name: String,
    /// The kind.
    pub kind: EnvironmentKind,
    /// Protected (H23 adds approvals on top; a protected environment keeps superseded builds).
    pub protected: bool,
    /// Its deploy settings (windows, queue default, group concurrency).
    pub deploy: crate::deploy::EnvironmentDeploy,
}

/// A release as the catalog reads it (never its workload's secret values: it holds none).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseInfo {
    /// Immutable package reference when retained.
    pub package: Option<String>,
    /// Only the private App controller may run a release carrying this metadata.
    pub private_app: Option<PrivateAppBundle>,
    /// Original deployment that cut this release.
    pub deployment_id: Option<String>,
    /// `rel_<ULID>`.
    pub id: String,
    /// The resource.
    pub resource_id: String,
    /// The workload.
    pub workload: Workload,
    /// The workload's hash.
    pub workload_hash: String,
    /// The configuration's hash when it was made.
    pub config_hash: String,
    /// The commit its images were built from, when they were built from one (spec 089 / H68: the
    /// App document of what runs).
    pub commit: Option<String>,
}

/// Which live resources a catalog listing covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogScope {
    /// Every resource of the workspace.
    Workspace,
    /// One project's.
    Project(String),
    /// One environment's.
    Environment(String),
}

/// What the `resources` plugin provides behind [`ResourceCatalog`].
#[async_trait]
pub trait CatalogReader: Send + Sync {
    /// A live resource by id.
    ///
    /// # Errors
    /// Storage failures.
    async fn resource(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ResourceInfo>, OneError>;

    /// A live resource by name in an environment.
    ///
    /// # Errors
    /// Storage failures.
    async fn resource_named(
        &self,
        workspace: WorkspaceId,
        environment_id: &str,
        name: &str,
    ) -> Result<Option<ResourceInfo>, OneError>;

    /// A live resource by name in an environment, for a resource of `ref_key` (spec 033 / H12
    /// decision 5): the same-ref instance when there is one, else the base resource. An empty
    /// `ref_key` is [`CatalogReader::resource_named`].
    ///
    /// # Errors
    /// Storage failures.
    async fn resource_named_at(
        &self,
        workspace: WorkspaceId,
        environment_id: &str,
        name: &str,
        ref_key: &str,
    ) -> Result<Option<ResourceInfo>, OneError> {
        let _ = ref_key;
        self.resource_named(workspace, environment_id, name).await
    }

    /// Live resources (at most 5,000, by environment and name).
    ///
    /// # Errors
    /// Storage failures.
    async fn resources(
        &self,
        workspace: WorkspaceId,
        scope: CatalogScope,
    ) -> Result<Vec<ResourceInfo>, OneError>;

    /// A live environment by id.
    ///
    /// # Errors
    /// Storage failures.
    async fn environment(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<EnvironmentInfo>, OneError>;

    /// A live environment by name in a project.
    ///
    /// # Errors
    /// Storage failures.
    async fn environment_named(
        &self,
        workspace: WorkspaceId,
        project_id: &str,
        name: &str,
    ) -> Result<Option<EnvironmentInfo>, OneError>;

    /// A release by id.
    ///
    /// # Errors
    /// Storage failures.
    async fn release(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ReleaseInfo>, OneError>;

    /// The access scope of `object` (spec 044 / H23 decision 9): what other plugins check a role
    /// binding against for their objects that live in a project, an environment or a resource.
    /// `None` when there is no such object in `workspace`.
    ///
    /// # Errors
    /// Storage failures; [`OneError::NotConfigured`] from a reader that reads no scopes.
    async fn access_scope(
        &self,
        workspace: WorkspaceId,
        object: ScopeOf<'_>,
    ) -> Result<Option<AccessScope>, OneError> {
        let _ = (workspace, object);
        Err(OneError::NotConfigured(
            "this resource catalog reads no access scopes".into(),
        ))
    }
}

/// What [`CatalogReader::access_scope`] is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeOf<'a> {
    /// A project (`prj_…`).
    Project(&'a str),
    /// An environment (`env_…`).
    Environment(&'a str),
    /// An environment by name in a project (`prj_…`). The project's built-in environments are made
    /// first, as any write in them would make them; a name that is still not there answers with
    /// the project's scope and the name, so a binding on the project, or a condition on
    /// `env.name`, still applies.
    EnvironmentNamed {
        /// The project's id.
        project_id: &'a str,
        /// The environment's name.
        name: &'a str,
    },
    /// A resource (`res_…`), deleted ones included.
    Resource(&'a str),
}

/// The resource catalog slot. The server binds each plugin's copy
/// ([`ResourceCatalog::bound_to`]); only the root's copy and the providing plugin's install the
/// reader.
#[derive(Clone, Default)]
pub struct ResourceCatalog {
    inner: Arc<RwLock<Option<Arc<dyn CatalogReader>>>>,
    binding: SlotBinding,
}

impl std::fmt::Debug for ResourceCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceCatalog").finish_non_exhaustive()
    }
}

impl ResourceCatalog {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the reader, through the root's copy or the providing plugin's only.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy; the reader is unchanged.
    pub fn install(&self, reader: Arc<dyn CatalogReader>) -> Result<(), OneError> {
        self.binding.may_install("resource catalog")?;
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = Some(reader);
        Ok(())
    }

    /// Whether a reader is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn reader(&self) -> Result<Arc<dyn CatalogReader>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no resource catalog is installed".into()))
    }

    /// See [`CatalogReader::resource`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a reader; the reader's.
    pub async fn resource(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ResourceInfo>, OneError> {
        self.reader()?.resource(workspace, id).await
    }

    /// See [`CatalogReader::resource_named`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a reader; the reader's.
    pub async fn resource_named(
        &self,
        workspace: WorkspaceId,
        environment_id: &str,
        name: &str,
    ) -> Result<Option<ResourceInfo>, OneError> {
        self.reader()?
            .resource_named(workspace, environment_id, name)
            .await
    }

    /// See [`CatalogReader::resource_named_at`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; the provider's.
    pub async fn resource_named_at(
        &self,
        workspace: WorkspaceId,
        environment_id: &str,
        name: &str,
        ref_key: &str,
    ) -> Result<Option<ResourceInfo>, OneError> {
        self.reader()?
            .resource_named_at(workspace, environment_id, name, ref_key)
            .await
    }

    /// See [`CatalogReader::resources`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a reader; the reader's.
    pub async fn resources(
        &self,
        workspace: WorkspaceId,
        scope: CatalogScope,
    ) -> Result<Vec<ResourceInfo>, OneError> {
        self.reader()?.resources(workspace, scope).await
    }

    /// See [`CatalogReader::environment`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a reader; the reader's.
    pub async fn environment(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<EnvironmentInfo>, OneError> {
        self.reader()?.environment(workspace, id).await
    }

    /// See [`CatalogReader::environment_named`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a reader; the reader's.
    pub async fn environment_named(
        &self,
        workspace: WorkspaceId,
        project_id: &str,
        name: &str,
    ) -> Result<Option<EnvironmentInfo>, OneError> {
        self.reader()?
            .environment_named(workspace, project_id, name)
            .await
    }

    /// See [`CatalogReader::release`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a reader; the reader's.
    pub async fn release(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ReleaseInfo>, OneError> {
        self.reader()?.release(workspace, id).await
    }

    /// See [`CatalogReader::access_scope`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a reader; the reader's.
    pub async fn access_scope(
        &self,
        workspace: WorkspaceId,
        object: ScopeOf<'_>,
    ) -> Result<Option<AccessScope>, OneError> {
        self.reader()?.access_scope(workspace, object).await
    }
}

/// A resource as the model holds it, for plugins that index part of its spec (spec 029 / H08: the
/// `sources` plugin mirrors the `source` block into its bindings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceSnapshot {
    /// `res_<ULID>`.
    pub id: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The project.
    pub project_id: String,
    /// The environment (`env_<ULID>`).
    pub environment_id: String,
    /// The environment's name.
    pub environment: String,
    /// The kind.
    pub kind: String,
    /// The name.
    pub name: String,
    /// The desired spec.
    pub spec: Value,
    /// The spec's generation.
    pub generation: i64,
    /// Whether it is deleted (a tombstone in its grace period).
    pub deleted: bool,
    /// Where it is placed, when it is (its own placement, or its environment's default).
    pub placement: Option<PlacementSpec>,
    /// The release it runs now.
    pub current_release_id: Option<String>,
    /// A per-ref instance's ref (`pr:42`; spec 033 / H12), empty for a base resource.
    pub ref_key: String,
    /// Made for an untrusted head (spec 033 / H12 decision 11): its builds and releases get no
    /// secrets, its builds run only on isolated builders, and no deploy hook deploys it.
    pub untrusted: bool,
}

/// What the `resources` plugin provides behind [`ResourceSpecs`].
#[async_trait]
pub trait ResourceReader: Send + Sync {
    /// One resource by id, deleted ones included; `None` when there is no such row (purged).
    ///
    /// # Errors
    /// Storage failures.
    async fn get(&self, id: &str) -> Result<Option<ResourceSnapshot>, OneError>;
}

/// The resource reader slot (filled by `resources`): plugins that index part of a resource's spec
/// read it here after a `resource.*` event, rather than trusting the event's order (the outbox's
/// rule for consumers that apply state).
///
/// The server binds each plugin's copy ([`ResourceSpecs::bound_to`]); only the root's copy and the
/// providing plugin's install the reader.
#[derive(Clone, Default)]
pub struct ResourceSpecs {
    inner: Arc<RwLock<Option<Arc<dyn ResourceReader>>>>,
    binding: SlotBinding,
}

impl std::fmt::Debug for ResourceSpecs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceSpecs").finish_non_exhaustive()
    }
}

impl ResourceSpecs {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the reader, through the root's copy or the providing plugin's only.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy; the reader is unchanged.
    pub fn install(&self, reader: Arc<dyn ResourceReader>) -> Result<(), OneError> {
        self.binding.may_install("resource reader")?;
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = Some(reader);
        Ok(())
    }

    /// Whether a reader is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// See [`ResourceReader::get`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a reader; the reader's.
    pub async fn get(&self, id: &str) -> Result<Option<ResourceSnapshot>, OneError> {
        let reader = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no resource reader is installed".into()))?;
        reader.get(id).await
    }
}

/// A spec about to be written, for a [`SpecCheck`].
#[derive(Debug, Clone, Copy)]
pub struct SpecCheckRequest<'a> {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// Who asks.
    pub principal: &'a Principal,
    /// The resource's kind.
    pub kind: &'a str,
    /// The spec (already valid against the kind's schema).
    pub spec: &'a Value,
    /// The spec this one replaces on a resource that exists (an update, a manifest's update);
    /// `None` for a new resource (created, cloned, imported, a ref's instance). Spec 035 / H14:
    /// a database past its end of life keeps its version, but a new one is refused it.
    pub previous: Option<&'a Value>,
}

/// A check of a spec that needs a plugin's own state (spec 029 / H08: a source's connection must
/// belong to the resource's workspace). It sees every spec of every kind and answers problems for
/// the part it owns.
#[async_trait]
pub trait SpecCheck: Send + Sync {
    /// The problems with the spec; empty when the part this check owns is acceptable (or absent).
    ///
    /// # Errors
    /// Storage failures (a refusal is a problem, not an error).
    async fn check(&self, request: SpecCheckRequest<'_>) -> Result<Vec<Problem>, OneError>;
}

/// The spec checks slot: every installed check runs when a resource is created, changed, cloned
/// or imported; none installed, nothing beyond the kind's schema is checked.
#[derive(Clone, Default)]
pub struct SpecChecks {
    inner: Arc<RwLock<Vec<Arc<dyn SpecCheck>>>>,
}

impl std::fmt::Debug for SpecChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpecChecks").finish_non_exhaustive()
    }
}

impl SpecChecks {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a check.
    pub fn install(&self, check: Arc<dyn SpecCheck>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(check);
    }

    /// Every installed check's problems, in installation order.
    ///
    /// # Errors
    /// A check's error.
    pub async fn check(&self, request: SpecCheckRequest<'_>) -> Result<Vec<Problem>, OneError> {
        let checks = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut out = Vec::new();
        for check in checks {
            out.extend(check.check(request).await?);
        }
        Ok(out)
    }
}

/// A placement about to be accepted, for a [`PlacementCheck`].
#[derive(Debug, Clone, Copy)]
pub struct PlacementCheckRequest<'a> {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// Who asks.
    pub principal: &'a Principal,
    /// The resource's kind.
    pub kind: &'a str,
    /// The resource's spec (already valid against the kind's schema and every [`SpecCheck`]).
    pub spec: &'a Value,
    /// The placement (its shape checked, and accepted by the [`Placement`] validator).
    pub placement: &'a PlacementSpec,
    /// The resource is already placed on this target and only its spec changes.
    pub placed: bool,
}

/// A check of a placement that needs a plugin's own state and the resource's spec (spec 035 /
/// H14 decision 9: a database's licence decides whether Ever-managed capacity may run it). It
/// sees every placement of every kind and answers problems for the kinds it owns. Unlike the
/// one [`PlacementValidator`], any number are installed.
#[async_trait]
pub trait PlacementCheck: Send + Sync {
    /// The problems with the placement; empty when the part this check owns is acceptable.
    ///
    /// # Errors
    /// Storage failures (a refusal is a problem, not an error).
    async fn check(&self, request: PlacementCheckRequest<'_>) -> Result<Vec<Problem>, OneError>;
}

/// The placement checks slot: every installed check runs after the [`Placement`] validator
/// accepted a resource's placement (an environment's default placement has no resource, so none
/// runs for it); none installed, nothing more is checked.
#[derive(Clone, Default)]
pub struct PlacementChecks {
    inner: Arc<RwLock<Vec<Arc<dyn PlacementCheck>>>>,
}

impl std::fmt::Debug for PlacementChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlacementChecks").finish_non_exhaustive()
    }
}

impl PlacementChecks {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a check.
    pub fn install(&self, check: Arc<dyn PlacementCheck>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(check);
    }

    /// Every installed check's problems, in installation order.
    ///
    /// # Errors
    /// A check's error.
    pub async fn check(
        &self,
        request: PlacementCheckRequest<'_>,
    ) -> Result<Vec<Problem>, OneError> {
        let checks = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut out = Vec::new();
        for check in checks {
            out.extend(check.check(request).await?);
        }
        Ok(out)
    }
}

/// The template resources a preview shares (spec 033 / H12 decision 15, database mode `shared`):
/// the `previews` plugin answers which ones a live, trusted preview of a project's ref reaches
/// by name, past its same-ref sibling and the preview environment's base resource.
#[async_trait]
pub trait PreviewShare: Send + Sync {
    /// The ids of the template resources the preview of `project_id` at `ref_key` shares; empty
    /// when there is no such preview, it shares nothing, or its head is untrusted.
    ///
    /// # Errors
    /// Storage failures.
    async fn shared(
        &self,
        workspace: WorkspaceId,
        project_id: &str,
        ref_key: &str,
    ) -> Result<Vec<String>, OneError>;
}

/// The preview shares slot (one provider, the `previews` plugin); empty, a preview shares
/// nothing.
#[derive(Clone, Default)]
pub struct PreviewShares {
    inner: ever_one_core::BoundSlot<dyn PreviewShare>,
}

ever_one_core::single_provider_slot!(PreviewShares, inner, dyn PreviewShare);

impl std::fmt::Debug for PreviewShares {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewShares").finish_non_exhaustive()
    }
}

impl PreviewShares {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Fills the slot.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, share: Arc<dyn PreviewShare>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(share)
    }

    /// See [`PreviewShare::shared`]; empty while nobody filled the slot.
    ///
    /// # Errors
    /// The provider's.
    pub async fn shared(
        &self,
        workspace: WorkspaceId,
        project_id: &str,
        ref_key: &str,
    ) -> Result<Vec<String>, OneError> {
        let share = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match share {
            Some(share) => share.shared(workspace, project_id, ref_key).await,
            None => Ok(Vec::new()),
        }
    }
}

/// Where a placed resource runs (spec 035 / H14): its target, and the namespace its Services answer
/// in there (`None` off a cluster).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourcePlace {
    /// The placement's target id.
    pub target: String,
    /// The namespace on that target's cluster ([`WorkloadTarget::service_namespace`]).
    ///
    /// [`WorkloadTarget::service_namespace`]: ever_one_deploy_api::workload_target::WorkloadTarget::service_namespace
    pub cluster_namespace: Option<String>,
}

/// Why a consumer at `consumer` may not take output `resource.output`, an address output (spec 035
/// / H14) of a resource at `producer`; `None` when it may: the resource answers outside any cluster
/// namespace, the consumer is not placed yet (its rollout resolves again once it is), or it runs in
/// the same namespace of the same target.
#[must_use]
pub fn out_of_reach(
    resource: &str,
    output: &str,
    producer: &ResourcePlace,
    consumer: Option<&ResourcePlace>,
) -> Option<String> {
    let namespace = producer.cluster_namespace.as_deref()?;
    let consumer = consumer?;
    let runs = if consumer.target == producer.target {
        match consumer.cluster_namespace.as_deref() {
            Some(theirs) if theirs == namespace => return None,
            Some(theirs) => format!("in namespace `{theirs}`"),
            None => "outside any namespace of that cluster".to_owned(),
        }
    } else {
        "on another target".to_owned()
    };
    Some(format!(
        "out-of-cluster: `{resource}.{output}` answers only inside namespace `{namespace}` of its cluster, and this resource runs {runs}; a consumer outside it is not in this build yet"
    ))
}

/// Where resources answer on a cluster (spec 035 / H14): the `resources` plugin reads a resource's
/// placement and asks its target ([`WorkloadTarget::service_namespace`]), so every caller of a
/// kind's outputs, and a kind's own consumers, name the same host.
///
/// [`WorkloadTarget::service_namespace`]: ever_one_deploy_api::workload_target::WorkloadTarget::service_namespace
#[async_trait]
pub trait ClusterNamespace: Send + Sync {
    /// Where resource `resource_id` runs; `None` when it is not placed (or gone).
    ///
    /// # Errors
    /// Storage failures; a target that cannot say.
    async fn place(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
    ) -> Result<Option<ResourcePlace>, OneError>;
}

/// The cluster namespaces slot (one provider, the `resources` plugin); empty, no resource is on
/// a cluster.
#[derive(Clone, Default)]
pub struct ClusterNamespaces {
    inner: ever_one_core::BoundSlot<dyn ClusterNamespace>,
}

ever_one_core::single_provider_slot!(ClusterNamespaces, inner, dyn ClusterNamespace);

impl std::fmt::Debug for ClusterNamespaces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterNamespaces").finish_non_exhaustive()
    }
}

impl ClusterNamespaces {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Fills the slot.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        provider: Arc<dyn ClusterNamespace>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(provider)
    }

    /// See [`ClusterNamespace::place`]; `None` while nobody filled the slot.
    ///
    /// # Errors
    /// The provider's.
    pub async fn place(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
    ) -> Result<Option<ResourcePlace>, OneError> {
        let provider = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match provider {
            Some(provider) => provider.place(workspace, resource_id).await,
            None => Ok(None),
        }
    }

    /// The namespace resource `resource_id`'s Services answer in; `None` when it is not placed
    /// on a cluster (or not placed, or gone).
    ///
    /// # Errors
    /// The provider's.
    pub async fn of(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
    ) -> Result<Option<String>, OneError> {
        Ok(self
            .place(workspace, resource_id)
            .await?
            .and_then(|p| p.cluster_namespace))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::{AccountId, OneError, Principal, WorkspaceId};
    use serde_json::Value;

    use super::{
        InstanceRequest, ObjectRef, ObjectResolver, ObjectResolvers, Placement, PlacementRequest,
        PrefixError, Releases, Resources,
    };
    use crate::model::PlacementSpec;

    struct OnlyIn(WorkspaceId);

    #[async_trait]
    impl ObjectResolver for OnlyIn {
        async fn resolve(
            &self,
            _principal: &Principal,
            workspace: WorkspaceId,
            id: &str,
        ) -> Result<Option<ObjectRef>, OneError> {
            Ok((workspace == self.0).then(|| ObjectRef {
                id: id.to_owned(),
                kind: "thing".into(),
                name: "thing".into(),
                project_id: None,
                path: "/things".into(),
                extra: Value::Null,
            }))
        }
    }

    fn person() -> Principal {
        Principal::Assistant {
            on_behalf_of: AccountId::new(),
            team_sso: false,
        }
    }

    #[tokio::test]
    async fn the_lookup_routes_by_prefix_and_answers_only_the_owner_allows() {
        let home = WorkspaceId::new();
        let resolvers = ObjectResolvers::new();
        resolvers.register("thg", Arc::new(OnlyIn(home))).unwrap();
        assert_eq!(
            resolvers.register("thg", Arc::new(OnlyIn(home))),
            Err(PrefixError::Taken("thg".into()))
        );
        assert!(matches!(
            resolvers.register("T", Arc::new(OnlyIn(home))),
            Err(PrefixError::Invalid(_))
        ));
        let id = crate::ids::new_id("thg");
        // Known-good control: the owner answers in its workspace.
        assert!(
            resolvers
                .resolve(&person(), home, &id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            resolvers
                .resolve(&person(), WorkspaceId::new(), &id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            resolvers
                .resolve(&person(), home, "thg_nope")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            resolvers
                .resolve(&person(), home, &crate::ids::new_id("zzz"))
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A provider written before spec 080 (per-ref instances only) still compiles, and says it
    /// keeps no resources managed elsewhere.
    struct InstancesOnly;

    #[async_trait]
    impl super::ResourceInstances for InstancesOnly {
        async fn create_instance(&self, _: InstanceRequest) -> Result<String, OneError> {
            Ok("res_x".into())
        }

        async fn remove_instance(&self, _: &str) -> Result<(), OneError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn owned_resources_are_not_configured_until_a_provider_keeps_them() {
        let p = person();
        let ws = WorkspaceId::new();
        let by = super::OwnedBy::new("discovery", ws, p.clone());
        let request = || {
            super::OwnedResource::new(
                by.clone(),
                "p1",
                "production",
                "adopted",
                "shop",
                serde_json::json!({}),
            )
        };
        let query = || {
            super::OwnedQuery::new("discovery", "adopted", std::time::Duration::from_secs(60))
                .in_workspace(ws)
        };
        // The query's defaults and builders.
        let q = super::OwnedQuery::new("discovery", "adopted", std::time::Duration::from_secs(5));
        assert_eq!(
            (q.workspace, q.after.as_deref(), q.limit),
            (None, None, super::OwnedQuery::PAGE)
        );
        let q = q.in_workspace(ws).after("res_a").limit(7);
        assert_eq!(
            (q.workspace, q.after.as_deref(), q.limit),
            (Some(ws), Some("res_a"), 7)
        );
        assert_eq!(request().by.plugin, "discovery");
        let slot = Resources::new();
        assert!(!slot.is_installed());
        assert!(matches!(
            slot.create_owned(request()).await,
            Err(OneError::NotConfigured(_))
        ));
        assert!(matches!(
            slot.list_owned(query()).await,
            Err(OneError::NotConfigured(_))
        ));
        slot.install(Arc::new(InstancesOnly)).unwrap();
        assert!(slot.is_installed());
        // Control: the provider answers what it does provide.
        assert_eq!(
            slot.create_instance(InstanceRequest::new(
                WorkspaceId::new(),
                Principal::System,
                "res_b",
                "pr:1"
            ))
            .await
            .unwrap(),
            "res_x"
        );
        assert!(matches!(
            slot.create_owned(request()).await,
            Err(OneError::NotConfigured(_))
        ));
        assert!(matches!(
            slot.remove_owned(&by, "adopted", "res_x").await,
            Err(OneError::NotConfigured(_))
        ));
        assert!(matches!(
            slot.list_owned(query()).await,
            Err(OneError::NotConfigured(_))
        ));
    }

    /// A provider that keeps resources managed elsewhere and counts what it is asked.
    #[derive(Default)]
    struct Counting {
        asked: std::sync::Mutex<Vec<&'static str>>,
    }

    impl Counting {
        fn note(&self, what: &'static str) {
            self.asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(what);
        }

        fn asked(&self) -> Vec<&'static str> {
            self.asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    #[async_trait]
    impl super::ResourceInstances for Counting {
        async fn create_instance(&self, _: InstanceRequest) -> Result<String, OneError> {
            Ok("res_x".into())
        }

        async fn remove_instance(&self, _: &str) -> Result<(), OneError> {
            Ok(())
        }

        async fn create_owned(
            &self,
            request: super::OwnedResource,
        ) -> Result<super::OwnedCreated, OneError> {
            self.note("may");
            self.create_owned_checked(request).await
        }

        async fn may_create_owned(&self, _: &super::OwnedBy, _: &str) -> Result<(), OneError> {
            self.note("may");
            Ok(())
        }

        async fn create_owned_checked(
            &self,
            request: super::OwnedResource,
        ) -> Result<super::OwnedCreated, OneError> {
            self.note("create");
            Ok(super::OwnedCreated {
                id: format!("res_{}", request.name),
                name: request.name,
                project_id: request.project_id,
                environment_id: "env_1".into(),
                environment: request.environment,
            })
        }

        async fn remove_owned(&self, _: &super::OwnedBy, _: &str, _: &str) -> Result<(), OneError> {
            self.note("remove");
            Ok(())
        }

        async fn list_owned(
            &self,
            _: super::OwnedQuery,
        ) -> Result<Vec<super::OwnedListed>, OneError> {
            self.note("list");
            Ok(Vec::new())
        }
    }

    fn owned(by: &super::OwnedBy, kind: &str, name: &str) -> super::OwnedResource {
        super::OwnedResource::new(
            by.clone(),
            "p1",
            "production",
            kind,
            name,
            serde_json::json!({}),
        )
    }

    /// A plugin's copy of the slot speaks for that plugin only; a request naming another plugin
    /// never reaches the provider. Controls: the plugin's own requests go through, and the root's
    /// unbound copy passes each to the provider (which checks the kind's owner itself).
    #[tokio::test]
    async fn a_bound_slot_speaks_only_for_its_plugin() {
        let provider = Arc::new(Counting::default());
        let root = Resources::new();
        root.install(provider.clone()).unwrap();
        let projects = root.bound_to("projects").unwrap();
        let ws = WorkspaceId::new();
        let as_discovery = super::OwnedBy::new("discovery", ws, person());
        let forbidden = |got: Result<(), OneError>| matches!(got, Err(OneError::Forbidden(why)) if why.starts_with("not-the-caller"));
        assert!(forbidden(
            projects
                .create_owned(owned(&as_discovery, "adopted", "a"))
                .await
                .map(|_| ())
        ));
        assert!(forbidden(
            projects
                .owned_maker(as_discovery.clone(), "adopted")
                .await
                .map(|_| ())
        ));
        assert!(forbidden(
            projects
                .remove_owned(&as_discovery, "adopted", "res_a")
                .await
        ));
        assert!(forbidden(
            projects
                .list_owned(super::OwnedQuery::new(
                    "discovery",
                    "adopted",
                    std::time::Duration::ZERO
                ))
                .await
                .map(|_| ())
        ));
        assert!(provider.asked().is_empty(), "{:?}", provider.asked());

        // Controls: the plugin's own copy, and the root's.
        let discovery = root.bound_to("discovery").unwrap();
        assert!(discovery.is_installed(), "the same provider");
        discovery
            .create_owned(owned(&as_discovery, "adopted", "a"))
            .await
            .unwrap();
        discovery
            .remove_owned(&as_discovery, "adopted", "res_a")
            .await
            .unwrap();
        root.create_owned(owned(&as_discovery, "adopted", "b"))
            .await
            .unwrap();
        assert_eq!(
            provider.asked(),
            ["may", "create", "remove", "may", "create"]
        );
    }

    /// Every copy of the slot shares its provider, so a plugin's copy cannot install one (it would
    /// replace the resource model for every plugin); the root's copy and the providing plugin's
    /// can. The provider's copy still speaks only for its own plugin.
    #[tokio::test]
    async fn only_the_root_and_the_providing_plugin_install_the_provider() {
        let root = Resources::new();
        let first = Arc::new(Counting::default());
        root.install(first.clone()).unwrap();
        let discovery = root.bound_to("discovery").unwrap();
        let rogue = Arc::new(Counting::default());
        let got = discovery.install(rogue.clone());
        assert!(
            matches!(&got, Err(OneError::Forbidden(why)) if why.starts_with("not-the-provider")),
            "{got:?}"
        );
        // Still the first provider, for every copy.
        let by = super::OwnedBy::new("discovery", WorkspaceId::new(), person());
        discovery
            .create_owned(owned(&by, "adopted", "a"))
            .await
            .unwrap();
        assert_eq!(first.asked(), ["may", "create"]);
        assert!(rogue.asked().is_empty());

        // Controls: the providing plugin's copy installs, and every copy reaches what it installed.
        let resources = root.bound_as_provider("resources").unwrap();
        let second = Arc::new(Counting::default());
        resources.install(second.clone()).unwrap();
        discovery
            .create_owned(owned(&by, "adopted", "b"))
            .await
            .unwrap();
        assert_eq!(second.asked(), ["may", "create"]);
        let got = resources
            .create_owned(owned(&by, "adopted", "c"))
            .await
            .map(|_| ());
        assert!(
            matches!(&got, Err(OneError::Forbidden(why)) if why.starts_with("not-the-caller")),
            "{got:?}"
        );
    }

    /// A provider of every single-provider slot of this module that knows nothing.
    struct Nobody;

    #[async_trait]
    impl super::ReleaseStore for Nobody {
        async fn create(&self, _: super::NewRelease) -> Result<super::CreatedRelease, OneError> {
            Err(OneError::NotConfigured("nobody".into()))
        }

        async fn keep_set(&self, _: super::KeepScope) -> Result<Vec<String>, OneError> {
            Ok(Vec::new())
        }

        async fn set_current(&self, _: &str) -> Result<(), OneError> {
            Ok(())
        }
    }

    #[async_trait]
    impl super::CatalogReader for Nobody {
        async fn resource(
            &self,
            _: WorkspaceId,
            _: &str,
        ) -> Result<Option<super::ResourceInfo>, OneError> {
            Ok(None)
        }

        async fn resource_named(
            &self,
            _: WorkspaceId,
            _: &str,
            _: &str,
        ) -> Result<Option<super::ResourceInfo>, OneError> {
            Ok(None)
        }

        async fn resources(
            &self,
            _: WorkspaceId,
            _: super::CatalogScope,
        ) -> Result<Vec<super::ResourceInfo>, OneError> {
            Ok(Vec::new())
        }

        async fn environment(
            &self,
            _: WorkspaceId,
            _: &str,
        ) -> Result<Option<super::EnvironmentInfo>, OneError> {
            Ok(None)
        }

        async fn environment_named(
            &self,
            _: WorkspaceId,
            _: &str,
            _: &str,
        ) -> Result<Option<super::EnvironmentInfo>, OneError> {
            Ok(None)
        }

        async fn release(
            &self,
            _: WorkspaceId,
            _: &str,
        ) -> Result<Option<super::ReleaseInfo>, OneError> {
            Ok(None)
        }
    }

    #[async_trait]
    impl super::ResourceReader for Nobody {
        async fn get(&self, _: &str) -> Result<Option<super::ResourceSnapshot>, OneError> {
            Ok(None)
        }
    }

    #[async_trait]
    impl super::PlacementValidator for Nobody {
        async fn validate(
            &self,
            _: PlacementRequest<'_>,
        ) -> Result<Vec<crate::schema::Problem>, OneError> {
            Ok(Vec::new())
        }
    }

    /// For every single-provider shared slot of this module, a bound copy is never bound again (not
    /// to another plugin, not as the provider), so a plugin cannot rebind its copy and install, or
    /// rebind it and speak for another plugin; another plugin's copy cannot install; the providing
    /// plugin's copy and the root's can, and every copy then reaches what was installed.
    #[test]
    fn every_shared_slot_is_bound_once_and_filled_by_its_provider_only() {
        let not = |got: Result<(), OneError>, code: &str| {
            assert!(
                matches!(&got, Err(OneError::Forbidden(why)) if why.starts_with(code)),
                "{code}: {got:?}"
            );
        };
        macro_rules! check {
            ($slot:ty, $provider:expr) => {{
                let root = <$slot>::new();
                let teams = root.bound_to("teams").unwrap();
                let provider = root.bound_as_provider("resources").unwrap();
                for copy in [&teams, &provider] {
                    not(copy.bound_to("discovery").map(|_| ()), "not-the-root");
                    not(copy.bound_as_provider("teams").map(|_| ()), "not-the-root");
                }
                not(teams.install($provider), "not-the-provider");
                assert!(
                    !root.is_installed(),
                    "another plugin's copy installed nothing"
                );
                provider.install($provider).unwrap();
                assert!(teams.is_installed(), "the provider's, for every copy");
                root.install($provider).unwrap();
            }};
        }
        check!(Releases, Arc::new(Nobody));
        check!(super::ResourceCatalog, Arc::new(Nobody));
        check!(super::ResourceSpecs, Arc::new(Nobody));
        check!(Placement, Arc::new(Nobody));
        check!(Resources, Arc::new(InstancesOnly));

        // Rebind-and-remove: a plugin's copy cannot become discovery's to remove in its name.
        let root = Resources::new();
        let teams = root.bound_to("teams").unwrap();
        not(teams.bound_to("discovery").map(|_| ()), "not-the-root");
    }

    /// A maker asks the provider once whether its principal may make the kind, then makes as many
    /// as it is given; a request for another principal or kind is not its to make. Control:
    /// `create_owned` asks each time.
    #[tokio::test]
    async fn an_owned_maker_asks_once_for_many() {
        let provider = Arc::new(Counting::default());
        let root = Resources::new();
        let slot = root.bound_to("discovery").unwrap();
        let ws = WorkspaceId::new();
        let by = super::OwnedBy::new("discovery", ws, person());
        assert!(matches!(
            slot.owned_maker(by.clone(), "adopted").await,
            Err(OneError::NotConfigured(_))
        ));
        root.install(provider.clone()).unwrap();
        let maker = slot.owned_maker(by.clone(), "adopted").await.unwrap();
        for name in ["a", "b", "c"] {
            assert_eq!(
                maker
                    .create(owned(&by, "adopted", name))
                    .await
                    .unwrap()
                    .name,
                name
            );
        }
        assert_eq!(provider.asked(), ["may", "create", "create", "create"]);
        let someone_else = super::OwnedBy::new("discovery", ws, person());
        for wrong in [
            owned(&someone_else, "adopted", "d"),
            owned(&by, "other", "d"),
            owned(
                &super::OwnedBy::new("discovery", WorkspaceId::new(), by.principal.clone()),
                "adopted",
                "d",
            ),
        ] {
            assert!(matches!(
                maker.create(wrong).await,
                Err(OneError::Invalid(why)) if why.starts_with("not-this-maker")
            ));
        }
        assert_eq!(provider.asked().len(), 4, "the provider was not asked");
        slot.create_owned(owned(&by, "adopted", "e")).await.unwrap();
        slot.create_owned(owned(&by, "adopted", "f")).await.unwrap();
        assert_eq!(
            provider.asked()[4..],
            ["may", "create", "may", "create"],
            "create_owned asks each time"
        );
        // A provider written before makers asks again: its `create_owned` is the default.
        let older = Resources::new();
        older.install(Arc::new(InstancesOnly)).unwrap();
        assert!(matches!(
            older.owned_maker(by, "adopted").await,
            Err(OneError::NotConfigured(_))
        ));
    }

    #[tokio::test]
    async fn empty_slots_say_so() {
        let releases = Releases::new();
        assert!(!releases.is_installed());
        assert!(matches!(
            releases.keep_set(super::KeepScope::All).await,
            Err(OneError::NotConfigured(_))
        ));
        assert!(matches!(
            Resources::new()
                .create_instance(InstanceRequest::new(
                    WorkspaceId::new(),
                    Principal::System,
                    "res_x",
                    "pr:1"
                ))
                .await,
            Err(OneError::NotConfigured(_))
        ));
        let placement = PlacementSpec::parse(&serde_json::json!({ "target": "t" })).unwrap();
        let p = person();
        let problems = Placement::new()
            .validate(PlacementRequest {
                workspace: WorkspaceId::new(),
                principal: &p,
                kind: "app",
                environment: "production",
                placement: &placement,
                workload: None,
                placed: false,
            })
            .await
            .unwrap();
        assert!(problems.is_empty());
    }

    /// Spec 035 / H14: an address output inside a cluster namespace reaches only consumers in it;
    /// one placed on another target, or in another namespace, is refused with a reason that names
    /// the output, the namespace and where it runs.
    #[test]
    fn an_address_inside_a_namespace_reaches_only_that_namespace() {
        use super::{ResourcePlace, out_of_reach};
        let at = |target: &str, namespace: Option<&str>| ResourcePlace {
            target: target.to_owned(),
            cluster_namespace: namespace.map(str::to_owned),
        };
        let db = at("tgt_a", Some("ever-p-production"));
        assert_eq!(
            out_of_reach(
                "main",
                "url",
                &db,
                Some(&at("tgt_a", Some("ever-p-production")))
            ),
            None,
            "the same namespace"
        );
        assert_eq!(
            out_of_reach("main", "url", &db, None),
            None,
            "not placed yet"
        );
        let node = at("tgt_node", None);
        assert_eq!(
            out_of_reach("main", "host", &node, Some(&at("tgt_a", Some("x")))),
            None,
            "outside any cluster, as before"
        );
        let elsewhere = out_of_reach("main", "url", &db, Some(&node)).unwrap();
        assert!(
            elsewhere.starts_with(
                "out-of-cluster: `main.url` answers only inside namespace `ever-p-production`"
            ) && elsewhere.contains("runs on another target"),
            "{elsewhere}"
        );
        let other = out_of_reach(
            "main",
            "host",
            &db,
            Some(&at("tgt_a", Some("ever-q-production"))),
        )
        .unwrap();
        assert!(
            other.contains("runs in namespace `ever-q-production`"),
            "{other}"
        );
        let no_namespace = out_of_reach("main", "host", &db, Some(&at("tgt_a", None))).unwrap();
        assert!(
            no_namespace.contains("outside any namespace"),
            "{no_namespace}"
        );
    }
}
