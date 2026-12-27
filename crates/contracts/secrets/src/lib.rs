//! `ever-one-secrets-api` — where secret values live (rules R80, R81, R104).
//!
//! The `secrets` plugin owns names, selection and the API; a backend owns the values:
//! `secrets-ever` (envelope-encrypted in Postgres, the default), `secrets-openbao`,
//! `secrets-doppler` and `secrets-github` (write-only). Backends register into [`SecretsBackends`];
//! the selection order (project → binding → workspace default → `ever`) is the plugin's, never a
//! backend's. The server binds each plugin's copy of the registry: only a backend plugin registers,
//! each only the ids it provides, and through the registry only the `accounts` plugin reaches a
//! connected account's credential slot (spec 081). It binds the external managers
//! ([`ExternalManagers`]) the same way: only a manager plugin registers, each only its own id. And
//! only the `secrets` plugin installs the [`config::ConfigResolver`] and the [`SecretsDirectory`],
//! which every run and site is resolved through.
//!
//! Those guards are the slots', not a sandbox: plugins share one process, its environment and its
//! files, so they stop a plugin from reaching a credential through a slot, not a plugin that sets
//! out to read one. Such a plugin can read `secrets-ever`'s table with the database pool and the
//! key ring, or read OpenBao's token and fetch the slot from OpenBao itself. With the same pool and
//! key ring it can also open the credentials workspaces bind external managers with
//! (`p_secrets.bindings.credential_sealed`: OpenBao tokens, cloud keys), sealed under associated
//! data anyone can rebuild. All of these wait on one open decision.
//!
//! Nothing here returns a value to a person: [`SecretsBackend::resolve`] exists for injecting env
//! into runs and sites (R81) and for the owner's export, and write-only backends refuse it.
//!
//! Spec 030 (H09) grows the contract additively for hosted resources: [`SecretTarget::slot`] (one
//! address per variable), versions and external references on [`SecretsBackend`] (each with a
//! default, so a backend that implements none of them compiles unchanged), the [`config`] module
//! (the expression language, the resolved configuration, the [`config::ConfigResolver`] slot) and
//! the [`redact`] module.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

pub mod config;
pub mod drift;
pub mod looks;
pub mod redact;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{AccountId, KeyedNames, KeyedSlot, OneError, SlotBinding, WorkspaceId};
use ever_one_project_registry_api::ProjectRef;
use serde::Serialize;
use time::OffsetDateTime;

/// The three built-in environments (custom ones are allowed, see [`valid_environment`]).
pub const ENVIRONMENTS: [&str; 3] = ["production", "preview", "development"];

/// The id of the default backend.
pub const DEFAULT_BACKEND: &str = "ever";

/// The ids of the other backends and of the external managers. Each plugin's backend or manager
/// answers its own as its `id()`, and the server binds each plugin's copy of [`SecretsBackends`]
/// and [`ExternalManagers`] with the same constant, so the two cannot drift apart.
pub mod ids {
    /// `secrets-openbao`'s backend and manager.
    pub const OPENBAO: &str = "openbao";
    /// `secrets-github`'s backend (write-only).
    pub const GITHUB: &str = "github";
    /// `secrets-doppler`'s backend and manager.
    pub const DOPPLER: &str = "doppler";
    /// `secrets-aws`' manager.
    pub const AWS: &str = "aws";
    /// `secrets-azure`'s manager.
    pub const AZURE: &str = "azure";
    /// `secrets-gcp`'s manager.
    pub const GCP: &str = "gcp";
    /// `secrets-infisical`'s manager.
    pub const INFISICAL: &str = "infisical";
}

/// The backends the platform knows, configured here or not: the default and one per backend
/// plugin. The `secrets` plugin selects among these, and the server binds each backend plugin
/// with one of them.
pub const KNOWN_BACKENDS: [&str; 4] = [DEFAULT_BACKEND, ids::OPENBAO, ids::GITHUB, ids::DOPPLER];

/// The external managers the platform knows, one per manager plugin: the server binds each
/// manager plugin with one of them.
pub const KNOWN_MANAGERS: [&str; 6] = [
    ids::AWS,
    ids::AZURE,
    ids::DOPPLER,
    ids::GCP,
    ids::INFISICAL,
    ids::OPENBAO,
];

/// The longest value a backend must accept.
pub const MAX_VALUE_BYTES: usize = 64 * 1024;

/// How a connected account's credential slot starts (spec 081 / H60): the `accounts` plugin keeps
/// a connection's credential at the slot named by the connection's id (`acc_<ulid>`). Through the
/// [`SecretsBackends`] registry, only that plugin reads it: the generic resolution path
/// ([`config::ConfigResolver`]) refuses such an address, and so does every other plugin's copy of
/// the registry. (Neither stops a plugin that sets out to read one past the registry; see the
/// module's doc.) A constant here, so the two plugins agree without depending on each other.
pub const ACCOUNT_SLOT_PREFIX: &str = "acc_";

/// The plugin whose copy of [`SecretsBackends`] reaches the slots of [`ACCOUNT_SLOT_PREFIX`]: the
/// `accounts` plugin's manifest id (a server unit pins the two together).
pub const ACCOUNT_SLOT_OWNER: &str = "accounts";

/// Whether `scope` (the second part of a secret address, or a [`SecretTarget::slot`]) is a
/// connected account's credential slot ([`ACCOUNT_SLOT_PREFIX`]).
#[must_use]
pub fn account_slot(scope: &str) -> bool {
    scope.starts_with(ACCOUNT_SLOT_PREFIX)
}

/// A secret value. `Debug` never prints it, and its own bytes are wiped when it is dropped. Copies
/// made before it was built (a backend's response, or its decryption) are not, and a copy taken
/// from [`SecretValue::expose`] is the caller's to wipe.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(String);

impl zeroize::Zeroize for SecretValue {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(self);
    }
}

impl zeroize::ZeroizeOnDrop for SecretValue {}

impl SecretValue {
    /// Wraps a value.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value, for the one place that must send it on.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue(<redacted>)")
    }
}

/// Where a secret belongs: a workspace, and a project unless it is a team-wide secret.
#[derive(Debug, Clone)]
pub struct SecretTarget {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The project, `None` for team-wide secrets.
    pub project: Option<ProjectRef>,
    /// The person acting, when a backend writes as someone (GitHub).
    pub actor: Option<AccountId>,
    /// An address of its own (spec H09 decision 4): a hosting variable's value lives at
    /// `<workspace>/var_<id>` whatever its project, so two variables of one name in different
    /// scopes never share a value. `None` for project and team secrets. Only backends whose
    /// [`SecretsBackend::addresses_slots`] is true are given one.
    pub slot: Option<String>,
}

/// The environment a slot's value is written under (a variable has one value per slot).
pub const SLOT_ENVIRONMENT: &str = "_";

impl SecretTarget {
    /// The scope part of the address: the slot, else the project's id, else `_team`.
    #[must_use]
    pub fn scope(&self) -> &str {
        self.slot
            .as_deref()
            .unwrap_or_else(|| self.project.as_ref().map_or("_team", |p| p.id.as_str()))
    }

    /// A stable key for the scope: `<workspace>/<slot, project id or _team>`.
    #[must_use]
    pub fn scope_key(&self) -> String {
        format!("{}/{}", self.workspace, self.scope())
    }

    /// The address of one value: `<workspace>/<scope>/<environment>/<name>`.
    #[must_use]
    pub fn address(&self, environment: &str, name: &str) -> String {
        format!("{}/{environment}/{name}", self.scope_key())
    }
}

/// One value [`SecretsBackend::resolve_versions`] reads: `name` at `target` in `environment`, at
/// the version it is pinned at (`None`: its current value).
#[derive(Debug, Clone)]
pub struct VersionRead {
    /// Whose value.
    pub target: SecretTarget,
    /// Its environment.
    pub environment: String,
    /// Its name.
    pub name: String,
    /// The version it is pinned at, if any.
    pub version: Option<String>,
}

/// What [`SecretsBackend::resolve_versions`] found for one [`VersionRead`].
#[derive(Debug)]
pub enum VersionFound {
    /// The value at its version: the current one when none was asked, or when the backend keeps
    /// no versions.
    Value(SecretValue),
    /// Its version is gone (past retention): the current value, which the caller is told of.
    Expired(SecretValue),
    /// No value.
    Missing,
}

/// One read of [`SecretsBackend::resolve_versions`], as its default reads each: the pinned
/// version, else (gone) the current value, told as expired; a backend without versions answers
/// the current one. A backend that reads many together answers what this answers for each.
///
/// # Errors
/// The backend's, for this value.
pub async fn resolve_one_version<B: SecretsBackend + ?Sized>(
    backend: &B,
    read: &VersionRead,
) -> Result<VersionFound, SecretsError> {
    let mut expired = false;
    if let Some(version) = &read.version {
        match backend
            .resolve_version(&read.target, &read.environment, &read.name, version)
            .await
        {
            Ok(Some(value)) => return Ok(VersionFound::Value(value)),
            Ok(None) => expired = true,
            Err(SecretsError::Unsupported(_)) => {}
            Err(e) => return Err(e),
        }
    }
    let value = backend
        .resolve(
            &read.target,
            &read.environment,
            std::slice::from_ref(&read.name),
        )
        .await?
        .remove(&read.name);
    Ok(match value {
        Some(value) if expired => VersionFound::Expired(value),
        Some(value) => VersionFound::Value(value),
        None => VersionFound::Missing,
    })
}

/// A secret as anyone may see it: never its value (R80).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SecretMeta {
    /// The env-var name.
    pub name: String,
    /// The environment it applies to.
    pub environment: String,
    /// Whether the backend can give the value back to runs (false for GitHub).
    pub readable: bool,
    /// Last write, when the backend knows it.
    #[serde(with = "time::serde::rfc3339::option")]
    pub updated_at: Option<OffsetDateTime>,
}

/// What a backend can fail with (R80: typed, never a silent fallback).
#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    /// The backend cannot do this at all (reading from a write-only backend).
    #[error("backend-unsupported: {0}")]
    Unsupported(String),
    /// The backend needs a credential it does not have (no GitHub connection, no OpenBao token).
    #[error("backend-token-unavailable: {0}")]
    TokenUnavailable(String),
    /// Anything else, in the platform's vocabulary.
    #[error(transparent)]
    Other(#[from] OneError),
}

impl SecretsError {
    /// The stable code clients branch on.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "backend-unsupported",
            Self::TokenUnavailable(_) => "backend-token-unavailable",
            Self::Other(_) => "backend-error",
        }
    }
}

/// An external secret manager bound to a workspace (spec H09 decision 19), as a backend sees it.
#[derive(Clone)]
pub struct ExternalBinding {
    /// `sbd_<ULID>`.
    pub id: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The backend id (`openbao`, `doppler`, `aws`, …).
    pub backend: String,
    /// The backend's own settings (address, mount, region, project; never a credential).
    pub config: serde_json::Value,
    /// The credential, opened just for this call.
    pub credential: Option<SecretValue>,
}

impl fmt::Debug for ExternalBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalBinding")
            .field("id", &self.id)
            .field("backend", &self.backend)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Where a key-value backend keeps its values, for a reader outside Ever One that shares the store
/// (spec 035 / H14: the fleet's `ExternalSecret`s): the value at address `a` is the field `value`
/// of the entry `<prefix>/<a>` in the KV version 2 mount `mount`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvLocation {
    /// The KV mount (`secret`, `kv`).
    pub mount: String,
    /// The path every address sits under (`ever-one`).
    pub prefix: String,
}

/// A value read from an external secret manager, with the version it had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalValue {
    /// The value.
    pub value: SecretValue,
    /// The manager's version id (KV v2 version, version id, `ETag`).
    pub version: String,
}

/// The text under `key` of an external secret whose whole content is `text`, for the managers
/// that store one text per secret: a field of the JSON object the text is, or the whole text
/// under the key `value`. A number or a flag is its text, a structure its JSON; a field that is
/// missing or `null` is `None`.
#[must_use]
pub fn external_field(text: &str, key: &str) -> Option<String> {
    let fields = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(text).ok();
    match fields.as_ref().and_then(|f| f.get(key)) {
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(serde_json::Value::Null) => None,
        Some(other) => Some(other.to_string()),
        None if key == "value" => Some(text.to_owned()),
        None => None,
    }
}

/// The keys [`external_field`] answers for `text`: the fields of its JSON object, sorted, or
/// `value` alone.
#[must_use]
pub fn external_fields(text: &str) -> Vec<String> {
    match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(text) {
        Ok(fields) if !fields.is_empty() => {
            let mut keys: Vec<String> = fields.keys().cloned().collect();
            keys.sort();
            keys
        }
        _ => vec!["value".to_owned()],
    }
}

/// A place secret values live.
///
/// The methods after [`SecretsBackend::resolve`] were added by spec H09; each has a default that
/// keeps a backend written before them compiling and behaving as before.
///
/// A method added here must also be written out in `NoAccountSlots` (the guard another plugin's
/// copy of [`SecretsBackends`] wraps each backend in): one left to its default there answers for
/// the guard, not the backend, and one that takes a [`SecretTarget`] must check it first.
#[async_trait]
pub trait SecretsBackend: Send + Sync {
    /// Stable id: `ever`, `openbao`, `github`. [`SecretsBackends`] and [`ExternalManagers`] read
    /// it once, when the backend is registered.
    fn id(&self) -> &str;

    /// Whether values can be read back for runs and exports.
    fn readable(&self) -> bool;

    /// Names in a scope (all environments when `environment` is `None`).
    ///
    /// # Errors
    /// [`SecretsError`].
    async fn list(
        &self,
        target: &SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError>;

    /// Writes a value (creating or replacing it).
    ///
    /// # Errors
    /// [`SecretsError`].
    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError>;

    /// Writes a value and says which version it got, when the backend keeps versions (spec H09
    /// decision 20). The default writes with [`SecretsBackend::set`] and knows no version.
    ///
    /// # Errors
    /// [`SecretsError`].
    async fn set_versioned(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<Option<String>, SecretsError> {
        self.set(target, environment, name, value).await?;
        Ok(None)
    }

    /// Removes a value; `false` when there was none.
    ///
    /// # Errors
    /// [`SecretsError`].
    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError>;

    /// Removes a value **and every version the backend kept of it** (spec 081 / H60: a
    /// disconnected account's credential leaves nothing behind); `false` when there was none.
    ///
    /// The default answers [`SecretsError::Unsupported`]: a backend that does not say how it
    /// removes every version is never taken to have done so (a `delete` may leave the kept
    /// versions behind). A backend that erases overrides this and [`SecretsBackend::erases_versions`].
    ///
    /// # Errors
    /// [`SecretsError::Unsupported`] by default; [`SecretsError`] otherwise.
    async fn erase(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        let _ = (target, environment, name);
        Err(SecretsError::Unsupported(format!(
            "the `{}` backend cannot erase every version of a value",
            self.id()
        )))
    }

    /// The values of `names` (missing names are left out) for injection into a run or a site.
    ///
    /// # Errors
    /// [`SecretsError::Unsupported`] for write-only backends.
    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError>;

    /// Whether the backend stores a value at a [`SecretTarget::slot`] (hosting variables need
    /// it). `false` by default: such a backend is never given a slot.
    fn addresses_slots(&self) -> bool {
        false
    }

    /// Where the backend keeps its values for a reader that shares the store ([`KvLocation`]).
    /// `None` by default: nothing outside Ever One reads the backend's values where it keeps
    /// them.
    fn kv_location(&self) -> Option<KvLocation> {
        None
    }

    /// Whether [`SecretsBackend::erase`] removes a value with every version kept of it (spec
    /// 081 / H60). `false` by default, as the default `erase` refuses: a plugin that must be able
    /// to forget a value (a connected account's credential) checks this before it stores one.
    fn erases_versions(&self) -> bool {
        false
    }

    /// The version a value has now (`None` when there is none, or the backend keeps no
    /// versions, the default).
    ///
    /// # Errors
    /// [`SecretsError`].
    async fn current_version(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<Option<String>, SecretsError> {
        let _ = (target, environment, name);
        Ok(None)
    }

    /// A value at a pinned version; `None` when that version is gone (past retention).
    ///
    /// # Errors
    /// [`SecretsError::Unsupported`] by default.
    async fn resolve_version(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<SecretValue>, SecretsError> {
        let _ = (target, environment, name, version);
        Err(SecretsError::Unsupported(format!(
            "the `{}` backend keeps no versions",
            self.id()
        )))
    }

    /// The values of `reads`, in their order: each at its pinned version, else (that version
    /// gone, past retention) its current value, told as [`VersionFound::Expired`]; a backend
    /// without versions answers the current one. By default one at a time, through
    /// [`Self::resolve_version`] and [`Self::resolve`]; a backend that keeps its values in one
    /// store reads many in a few queries, and answers the same.
    ///
    /// # Errors
    /// The outer one: none was read (the caller reads them one at a time instead). An inner one:
    /// that value could not be read.
    async fn resolve_versions(
        &self,
        reads: &[VersionRead],
    ) -> Result<Vec<Result<VersionFound, SecretsError>>, SecretsError> {
        let mut found = Vec::with_capacity(reads.len());
        for read in reads {
            found.push(resolve_one_version(self, read).await);
        }
        Ok(found)
    }

    /// Checks an external binding's settings (decision 19) before it is saved: the address is
    /// one this installation may call, the fields are the manager's own. Never calls out.
    ///
    /// # Errors
    /// [`SecretsError::Unsupported`] by default (the backend cannot be bound);
    /// [`SecretsError::Other`] with [`OneError::Invalid`] naming the field.
    fn check_binding(&self, config: &serde_json::Value) -> Result<(), SecretsError> {
        let _ = config;
        Err(SecretsError::Unsupported(format!(
            "the `{}` backend cannot be bound as an external secret manager",
            self.id()
        )))
    }

    /// A key of an external secret manager (decision 19), at `version` or the current one. A
    /// version that no longer exists is [`OneError::NotFound`].
    ///
    /// # Errors
    /// [`SecretsError::Unsupported`] by default.
    async fn resolve_ref(
        &self,
        binding: &ExternalBinding,
        path: &str,
        key: &str,
        version: Option<&str>,
    ) -> Result<ExternalValue, SecretsError> {
        let _ = (binding, path, key, version);
        Err(SecretsError::Unsupported(format!(
            "the `{}` backend cannot be bound as an external secret manager",
            self.id()
        )))
    }

    /// The key names under a path of an external secret manager (names only, for
    /// autocomplete).
    ///
    /// # Errors
    /// [`SecretsError::Unsupported`] by default.
    async fn list_keys(
        &self,
        binding: &ExternalBinding,
        path: &str,
    ) -> Result<Vec<String>, SecretsError> {
        let _ = (binding, path);
        Err(SecretsError::Unsupported(format!(
            "the `{}` backend cannot list external keys",
            self.id()
        )))
    }
}

/// The backends' names in a refusal and its log line.
const BACKENDS: KeyedNames = KeyedNames {
    slot: "secrets backends",
    what: "backend",
    key: "id",
};

/// The external managers' names in a refusal and its log line.
const MANAGERS: KeyedNames = KeyedNames {
    slot: "external managers",
    what: "manager",
    key: "id",
};

/// `binding` bound to `plugin` for a copy of the `slot`, with a refused re-bind logged.
pub(crate) fn bind_copy(
    binding: SlotBinding,
    slot: &str,
    plugin: &'static str,
    provides: bool,
) -> Result<SlotBinding, OneError> {
    binding.bind(slot, plugin, provides).inspect_err(|_| {
        tracing::warn!(
            plugin = binding.caller().unwrap_or("server"),
            to = plugin,
            "refused a re-bind of a plugin's copy of the {slot}"
        );
    })
}

/// Whether `binding`'s copy of a one-provider `slot` may install the provider, with a refusal
/// logged with the plugin.
///
/// # Errors
/// `not-the-provider` (forbidden) for a plugin's copy that does not provide the slot.
pub(crate) fn may_install(binding: SlotBinding, slot: &str) -> Result<(), OneError> {
    binding.may_install(slot).inspect_err(|_| {
        tracing::warn!(
            plugin = binding.caller().unwrap_or("server"),
            "refused an install into the {slot} slot: the plugin does not provide it"
        );
    })
}

/// The registry of configured backends: a shared slot. Cloning shares the backends. The server
/// binds each plugin's copy ([`SecretsBackends::bound_to`]):
/// - only the root's copy and a backend plugin's ([`SecretsBackends::bound_as_provider`]) register
///   a backend, since a backend registered under an id replaces that id's for every plugin; a
///   backend plugin's copy registers only the ids the server bound it with, the ones it provides,
///   whoever registers first, and only the root's copy replaces another's;
/// - a copy bound to any plugin but [`ACCOUNT_SLOT_OWNER`] gets each backend behind a guard that
///   refuses every call whose scope is a connected account's credential slot
///   ([`account_slot`]), and every external-manager call, so through this registry the
///   credential opens only through `accounts`, its lender and its audit row. The guard is the
///   registry's, not a sandbox (see the module's doc).
///
/// The registering rule is [`KeyedSlot`]'s, shared with the other keyed registries.
#[derive(Clone)]
pub struct SecretsBackends {
    registry: KeyedSlot<String, dyn SecretsBackend>,
}

impl Default for SecretsBackends {
    fn default() -> Self {
        Self {
            registry: KeyedSlot::new(BACKENDS),
        }
    }
}

impl fmt::Debug for SecretsBackends {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretsBackends")
            .field("ids", &self.ids())
            .field("bound_to", &self.registry.binding().caller())
            .field("provides", &self.registry.provides())
            .finish_non_exhaustive()
    }
}

impl SecretsBackends {
    /// An empty registry (the root's copy).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of this registry (the same backends) bound to `plugin`, which registers none: its
    /// `register` is refused, and unless it is [`ACCOUNT_SLOT_OWNER`] its backends refuse a
    /// connected account's credential slot. The server binds each plugin's copy from the root's.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            registry: self.registry.bound_to(plugin)?,
        })
    }

    /// [`Self::bound_to`] for a plugin that provides the backends `ids`: its copy registers those
    /// and no other.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_as_provider(
        &self,
        plugin: &'static str,
        ids: &'static [&'static str],
    ) -> Result<Self, OneError> {
        Ok(Self {
            registry: self.registry.bound_as_provider(plugin, ids)?,
        })
    }

    /// Adds a backend under its id (read once, here), through the root's copy or a backend
    /// plugin's only. A backend plugin's copy registers only the ids it provides, whoever
    /// registers first; the root's copy registers any, and replaces any (the id keeps its holder).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy, or through a backend
    /// plugin's for an id it does not provide or the root's copy registered; the backends are
    /// unchanged. Each refusal is logged with the plugin and the id, never a value.
    pub fn register(&self, backend: Arc<dyn SecretsBackend>) -> Result<(), OneError> {
        self.registry
            .register(backend, |backend| backend.id().to_owned())
    }

    /// A backend by id. Through a copy bound to a plugin other than [`ACCOUNT_SLOT_OWNER`], it
    /// refuses every call on a connected account's credential slot (`not-the-owner`) and every
    /// external-manager call (`not-a-manager`).
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn SecretsBackend>> {
        let backend = self.registry.get(id)?;
        match self.registry.binding().caller() {
            Some(caller) if caller != ACCOUNT_SLOT_OWNER => Some(Arc::new(NoAccountSlots {
                id: id.to_owned(),
                backend,
                caller,
            })),
            _ => Some(backend),
        }
    }

    /// Every configured backend id.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.registry.keys()
    }
}

/// A backend as a plugin other than [`ACCOUNT_SLOT_OWNER`] gets it from [`SecretsBackends`]: every
/// call whose target's scope is a connected account's credential slot is refused, before the
/// backend is asked, and so is every external-manager call (those belong to [`ExternalManagers`],
/// and their path is free text); every other call goes through unchanged. Each refusal is logged
/// with the calling plugin and the backend id, never a scope or a value.
struct NoAccountSlots {
    /// The id the backend was registered and looked up under.
    id: String,
    backend: Arc<dyn SecretsBackend>,
    caller: &'static str,
}

impl NoAccountSlots {
    /// `Err` when `target` is a connected account's credential slot.
    fn check(&self, target: &SecretTarget) -> Result<(), SecretsError> {
        if account_slot(target.scope()) {
            tracing::warn!(
                plugin = self.caller,
                backend = %self.id,
                "refused another plugin's call on a connected account's credential slot"
            );
            return Err(SecretsError::Other(OneError::forbidden(format!(
                "not-the-owner: the `{}` plugin cannot reach a connected account's credential; \
                 only the `{ACCOUNT_SLOT_OWNER}` plugin does",
                self.caller
            ))));
        }
        Ok(())
    }

    /// The refusal of an external-manager call.
    fn not_a_manager(&self) -> SecretsError {
        tracing::warn!(
            plugin = self.caller,
            backend = %self.id,
            "refused an external-manager call through a plugin's copy of the secrets backends"
        );
        SecretsError::Other(OneError::forbidden(format!(
            "not-a-manager: the `{}` plugin's copy of the `{}` backend answers no external-manager \
             call; a workspace's bindings go through the external managers",
            self.caller, self.id
        )))
    }
}

#[async_trait]
impl SecretsBackend for NoAccountSlots {
    fn id(&self) -> &str {
        &self.id
    }

    fn readable(&self) -> bool {
        self.backend.readable()
    }

    async fn list(
        &self,
        target: &SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        self.check(target)?;
        self.backend.list(target, environment).await
    }

    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        self.check(target)?;
        self.backend.set(target, environment, name, value).await
    }

    async fn set_versioned(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<Option<String>, SecretsError> {
        self.check(target)?;
        self.backend
            .set_versioned(target, environment, name, value)
            .await
    }

    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        self.check(target)?;
        self.backend.delete(target, environment, name).await
    }

    async fn erase(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        self.check(target)?;
        self.backend.erase(target, environment, name).await
    }

    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        self.check(target)?;
        self.backend.resolve(target, environment, names).await
    }

    fn addresses_slots(&self) -> bool {
        self.backend.addresses_slots()
    }

    fn kv_location(&self) -> Option<KvLocation> {
        self.backend.kv_location()
    }

    fn erases_versions(&self) -> bool {
        self.backend.erases_versions()
    }

    async fn current_version(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<Option<String>, SecretsError> {
        self.check(target)?;
        self.backend
            .current_version(target, environment, name)
            .await
    }

    async fn resolve_version(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<SecretValue>, SecretsError> {
        self.check(target)?;
        self.backend
            .resolve_version(target, environment, name, version)
            .await
    }

    /// Each read's target is checked first, as one read alone is: a refused one is answered
    /// here with its refusal, in its place, and the backend never sees it; the others go to the
    /// backend together.
    async fn resolve_versions(
        &self,
        reads: &[VersionRead],
    ) -> Result<Vec<Result<VersionFound, SecretsError>>, SecretsError> {
        let refused: Vec<Option<SecretsError>> = reads
            .iter()
            .map(|read| self.check(&read.target).err())
            .collect();
        if refused.iter().all(Option::is_none) {
            return self.backend.resolve_versions(reads).await;
        }
        let allowed: Vec<VersionRead> = reads
            .iter()
            .zip(&refused)
            .filter(|(_, refusal)| refusal.is_none())
            .map(|(read, _)| read.clone())
            .collect();
        let found = self.backend.resolve_versions(&allowed).await?;
        if found.len() != allowed.len() {
            return Err(SecretsError::Other(OneError::internal(format!(
                "the `{}` backend answered {} of {} reads",
                self.id,
                found.len(),
                allowed.len()
            ))));
        }
        let mut found = found.into_iter();
        Ok(refused
            .into_iter()
            .map(|refusal| match refusal {
                Some(refusal) => Err(refusal),
                None => found.next().unwrap_or(Ok(VersionFound::Missing)),
            })
            .collect())
    }

    fn check_binding(&self, config: &serde_json::Value) -> Result<(), SecretsError> {
        let _ = config;
        Err(self.not_a_manager())
    }

    async fn resolve_ref(
        &self,
        binding: &ExternalBinding,
        path: &str,
        key: &str,
        version: Option<&str>,
    ) -> Result<ExternalValue, SecretsError> {
        let _ = (binding, path, key, version);
        Err(self.not_a_manager())
    }

    async fn list_keys(
        &self,
        binding: &ExternalBinding,
        path: &str,
    ) -> Result<Vec<String>, SecretsError> {
        let _ = (binding, path);
        Err(self.not_a_manager())
    }
}

/// The secret managers a workspace can bind (spec H09 decision 19): each is a [`SecretsBackend`]
/// that implements [`SecretsBackend::check_binding`], [`SecretsBackend::resolve_ref`] and
/// [`SecretsBackend::list_keys`]. Kept apart from [`SecretsBackends`]: a manager can be bound by a
/// workspace without being one of the installation's backends for stored values, and the other
/// way round.
///
/// A shared slot, as [`SecretsBackends`] is: a manager registered under an id replaces that id's
/// for every plugin. It is handed each workspace's opened binding credential, answers the values
/// put into runs, and checks the address a binding names. So the server binds each plugin's copy
/// ([`ExternalManagers::bound_to`]): only the root's copy and a manager plugin's
/// ([`ExternalManagers::bound_as_provider`]) register, a manager plugin only the ids the server
/// bound it with, the ones it provides, whoever registers first, and only the root's copy replaces
/// another's (as for the backends). A lookup through any copy answers the registered manager
/// itself, so its own [`SecretsBackend::check_binding`] (its private-address and loopback rules) is
/// the one a binding meets.
///
/// The registering rule is [`KeyedSlot`]'s, shared with the other keyed registries.
#[derive(Clone)]
pub struct ExternalManagers {
    inner: KeyedSlot<String, dyn SecretsBackend>,
}

impl Default for ExternalManagers {
    fn default() -> Self {
        Self {
            inner: KeyedSlot::new(MANAGERS),
        }
    }
}

impl fmt::Debug for ExternalManagers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalManagers")
            .field("ids", &self.ids())
            .field("bound_to", &self.inner.binding().caller())
            .field("provides", &self.inner.provides())
            .finish_non_exhaustive()
    }
}

impl ExternalManagers {
    /// An empty registry (the root's copy).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of this registry (the same managers) bound to `plugin`, which registers none: its
    /// `register` is refused. The server binds each plugin's copy from the root's.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: self.inner.bound_to(plugin)?,
        })
    }

    /// [`Self::bound_to`] for a plugin that provides the managers `ids`: its copy registers those
    /// and no other.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_as_provider(
        &self,
        plugin: &'static str,
        ids: &'static [&'static str],
    ) -> Result<Self, OneError> {
        Ok(Self {
            inner: self.inner.bound_as_provider(plugin, ids)?,
        })
    }

    /// Adds a manager under its id (read once, here), through the root's copy or a manager
    /// plugin's only. A manager plugin's copy registers only the ids it provides, whoever
    /// registers first; the root's copy registers any, and replaces any (the id keeps its holder).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy, or through a manager
    /// plugin's for an id it does not provide or the root's copy registered; the managers are
    /// unchanged. Each refusal is logged with the plugin and the id, never a value.
    pub fn register(&self, manager: Arc<dyn SecretsBackend>) -> Result<(), OneError> {
        self.inner
            .register(manager, |manager| manager.id().to_owned())
    }

    /// A manager by id: the registered manager itself, through any copy.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn SecretsBackend>> {
        self.inner.get(id)
    }

    /// Every bindable manager's id.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.inner.keys()
    }
}

/// Resolves the env a run or a site gets (R81): the `secrets` plugin's selection
/// (project → binding → workspace default → `ever`) applied to `names`.
#[async_trait]
pub trait SecretEnv: Send + Sync {
    /// The values of `names` for `project` in `environment`; team-wide values fill names the
    /// project does not set. Missing names are left out.
    ///
    /// # Errors
    /// [`SecretsError`].
    async fn env_for(
        &self,
        workspace: WorkspaceId,
        project: Option<&ProjectRef>,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError>;
}

/// The slot's name in a refusal and its log line.
const DIRECTORY_SLOT: &str = "secrets directory";

/// The shared slot the `secrets` plugin fills, so `console`, `hosting` and `deployments` inject
/// secrets without depending on it. Every copy shares one resolver, which hands secret values to
/// runs and sites, so the server binds each plugin's copy: only the root's copy and the `secrets`
/// plugin's install it.
#[derive(Clone, Default)]
pub struct SecretsDirectory {
    inner: Arc<RwLock<Option<Arc<dyn SecretEnv>>>>,
    binding: SlotBinding,
}

impl fmt::Debug for SecretsDirectory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretsDirectory")
            .field(
                "installed",
                &self
                    .inner
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_some(),
            )
            .field("bound_to", &self.binding.caller())
            .finish_non_exhaustive()
    }
}

impl SecretsDirectory {
    /// An empty slot (the root's copy).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of this slot (the same resolver, installed or not) bound to `plugin`, which does
    /// not provide it: it injects as before, and its `install` is refused. The server binds each
    /// plugin's copy from the root's.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: bind_copy(self.binding, DIRECTORY_SLOT, plugin, false)?,
        })
    }

    /// [`Self::bound_to`] for the plugin that provides the resolver (`secrets`): its copy may also
    /// install it.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_as_provider(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: bind_copy(self.binding, DIRECTORY_SLOT, plugin, true)?,
        })
    }

    /// Installs the resolver, through the root's copy or the providing plugin's only (a later
    /// install there replaces it).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy, logged with the plugin; the
    /// resolver is unchanged.
    pub fn install(&self, env: Arc<dyn SecretEnv>) -> Result<(), OneError> {
        may_install(self.binding, DIRECTORY_SLOT)?;
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = Some(env);
        Ok(())
    }

    /// Resolves through the installed resolver; with none installed, nothing is injected.
    ///
    /// # Errors
    /// [`SecretsError`].
    pub async fn env_for(
        &self,
        workspace: WorkspaceId,
        project: Option<&ProjectRef>,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        let env = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match env {
            Some(env) if !names.is_empty() => {
                env.env_for(workspace, project, environment, names).await
            }
            _ => Ok(BTreeMap::new()),
        }
    }
}

/// An env-var name: `[A-Z_][A-Z0-9_]*`, at most 128 bytes, not reserved by the platform
/// (`ONE_*` and `EVER_ONE_*` are the platform's; `EVER_AUTH_*` carry a session's own identity, so
/// a project's secret can never stand in for them).
#[must_use]
pub fn valid_secret_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= 128
        && (first.is_ascii_uppercase() || first == b'_')
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !name.starts_with("ONE_")
        && !name.starts_with("EVER_ONE_")
        && !name.starts_with("EVER_AUTH_")
}

/// A hosting variable's name (spec H09 decision 6): `[A-Za-z_][A-Za-z0-9_]{0,127}` (lower case
/// allowed, as many runtimes need), never under the platform's reserved prefixes (`ONE_`,
/// `EVER_ONE_`, `EVER_AUTH_`). Zero secrets keep [`valid_secret_name`].
#[must_use]
pub fn valid_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= 128
        && (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !reserved_name(name)
}

/// Whether a name is under one of the platform's reserved prefixes.
#[must_use]
pub fn reserved_name(name: &str) -> bool {
    name.starts_with("ONE_") || name.starts_with("EVER_ONE_") || name.starts_with("EVER_AUTH_")
}

/// An environment name: a built-in one or a custom `[a-z0-9-]{1,40}`.
#[must_use]
pub fn valid_environment(env: &str) -> bool {
    !env.is_empty()
        && env.len() <= 40
        && !env.starts_with('-')
        && env
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::{
        SecretTarget, SecretValue, valid_environment, valid_secret_name, valid_variable_name,
    };
    use ever_one_core::WorkspaceId;

    /// A secrets directory resolver that injects one variable, `FROM`, set to its name.
    struct Injecting(&'static str);

    #[async_trait::async_trait]
    impl super::SecretEnv for Injecting {
        async fn env_for(
            &self,
            _workspace: WorkspaceId,
            _project: Option<&ever_one_project_registry_api::ProjectRef>,
            _environment: &str,
            _names: &[String],
        ) -> Result<std::collections::BTreeMap<String, SecretValue>, super::SecretsError> {
            Ok([("FROM".to_owned(), SecretValue::new(self.0))].into())
        }
    }

    /// Which [`Injecting`] resolver `slot` injects through.
    async fn injecting(slot: &super::SecretsDirectory) -> String {
        let env = slot
            .env_for(WorkspaceId::new(), None, "production", &["FROM".to_owned()])
            .await
            .unwrap();
        env.get("FROM")
            .map(|v| v.expose().to_owned())
            .unwrap_or_default()
    }

    /// The directory's resolver is one value every copy shares, so only the root's copy and the
    /// `secrets` plugin's install it. Another plugin's install is refused, naming the plugin, and
    /// every copy still injects through the `secrets` plugin's resolver. Controls: the provider's
    /// copy and the root's do install, for every copy, and a bound copy is never bound again.
    #[tokio::test]
    async fn only_the_providing_plugin_installs_the_secrets_directory() {
        let root = super::SecretsDirectory::new();
        let secrets = root.bound_as_provider("secrets").unwrap();
        let console = root.bound_to("console").unwrap();
        secrets
            .install(std::sync::Arc::new(Injecting("real")))
            .unwrap();

        let refused = console
            .install(std::sync::Arc::new(Injecting("planted")))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains("`console`"),
            "{refused}"
        );
        for copy in [&root, &secrets, &console] {
            assert_eq!(injecting(copy).await, "real", "{copy:?}");
        }

        secrets
            .install(std::sync::Arc::new(Injecting("again")))
            .unwrap();
        for copy in [&root, &secrets, &console] {
            assert_eq!(injecting(copy).await, "again", "{copy:?}");
        }
        root.install(std::sync::Arc::new(Injecting("the root's")))
            .unwrap();
        assert_eq!(injecting(&console).await, "the root's");

        for again in [
            console.bound_as_provider("secrets"),
            secrets.bound_to("console"),
        ] {
            let refused = again.unwrap_err().to_string();
            assert!(refused.contains("not-the-root"), "{refused}");
        }
        assert!(format!("{console:?}").contains(r#"bound_to: Some("console")"#));
        assert!(format!("{root:?}").contains("bound_to: None"));
    }

    /// A backend that answers every call (`true`, `Ok`, never a trait default) and counts the
    /// calls that name a target or an external binding.
    struct Counting(&'static str, std::sync::atomic::AtomicUsize);

    impl Counting {
        fn new(id: &'static str) -> Self {
            Self(id, std::sync::atomic::AtomicUsize::new(0))
        }

        fn calls(&self) -> usize {
            self.1.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn count(&self) {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl super::SecretsBackend for Counting {
        fn id(&self) -> &'static str {
            self.0
        }

        fn readable(&self) -> bool {
            true
        }

        async fn list(
            &self,
            _: &SecretTarget,
            _: Option<&str>,
        ) -> Result<Vec<super::SecretMeta>, super::SecretsError> {
            self.count();
            Ok(Vec::new())
        }

        async fn set(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &str,
            _: &SecretValue,
        ) -> Result<(), super::SecretsError> {
            self.count();
            Ok(())
        }

        async fn delete(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &str,
        ) -> Result<bool, super::SecretsError> {
            self.count();
            Ok(true)
        }

        async fn erase(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &str,
        ) -> Result<bool, super::SecretsError> {
            self.count();
            Ok(true)
        }

        async fn resolve(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &[String],
        ) -> Result<std::collections::BTreeMap<String, SecretValue>, super::SecretsError> {
            self.count();
            Ok(std::collections::BTreeMap::new())
        }

        async fn current_version(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &str,
        ) -> Result<Option<String>, super::SecretsError> {
            self.count();
            Ok(None)
        }

        async fn resolve_version(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Option<SecretValue>, super::SecretsError> {
            self.count();
            Ok(None)
        }

        fn addresses_slots(&self) -> bool {
            true
        }

        fn erases_versions(&self) -> bool {
            true
        }

        fn check_binding(&self, _: &serde_json::Value) -> Result<(), super::SecretsError> {
            self.count();
            Ok(())
        }

        async fn resolve_ref(
            &self,
            _: &super::ExternalBinding,
            _: &str,
            _: &str,
            _: Option<&str>,
        ) -> Result<super::ExternalValue, super::SecretsError> {
            self.count();
            Ok(super::ExternalValue {
                value: SecretValue::new("external-not-printed"),
                version: "1".to_owned(),
            })
        }

        async fn list_keys(
            &self,
            _: &super::ExternalBinding,
            _: &str,
        ) -> Result<Vec<String>, super::SecretsError> {
            self.count();
            Ok(Vec::new())
        }
    }

    /// Every external-manager call of `backend` (a binding of `workspace` whose path names a
    /// connected account's credential slot), as `Ok` or the error's text.
    async fn every_external_call(
        backend: &dyn super::SecretsBackend,
        workspace: WorkspaceId,
    ) -> Vec<Result<(), String>> {
        let binding = super::ExternalBinding {
            id: "sbd_01JTESTBINDING".to_owned(),
            workspace,
            backend: backend.id().to_owned(),
            config: serde_json::json!({}),
            credential: None,
        };
        let path = format!("{workspace}/acc_01JTESTCONNECTION/_");
        let text = |e: super::SecretsError| e.to_string();
        vec![
            backend.check_binding(&binding.config).map_err(text),
            backend
                .resolve_ref(&binding, &path, "token", None)
                .await
                .map(drop)
                .map_err(text),
            backend
                .list_keys(&binding, &path)
                .await
                .map(drop)
                .map_err(text),
        ]
    }

    /// Every call of `backend` that names `target`, as `Ok` or the error's text.
    async fn every_call(
        backend: &dyn super::SecretsBackend,
        target: &SecretTarget,
    ) -> Vec<Result<(), String>> {
        let value = SecretValue::new("value-not-printed");
        let names = vec!["token".to_owned()];
        let text = |e: super::SecretsError| e.to_string();
        vec![
            backend.list(target, None).await.map(drop).map_err(text),
            backend
                .set(target, "_", "token", &value)
                .await
                .map_err(text),
            backend
                .set_versioned(target, "_", "token", &value)
                .await
                .map(drop)
                .map_err(text),
            backend
                .delete(target, "_", "token")
                .await
                .map(drop)
                .map_err(text),
            backend
                .erase(target, "_", "token")
                .await
                .map(drop)
                .map_err(text),
            backend
                .resolve(target, "_", &names)
                .await
                .map(drop)
                .map_err(text),
            backend
                .current_version(target, "_", "token")
                .await
                .map(drop)
                .map_err(text),
            backend
                .resolve_version(target, "_", "token", "1")
                .await
                .map(drop)
                .map_err(text),
        ]
    }

    /// The backend registry is bound to each plugin. Only the root's copy and a backend plugin's
    /// register (another plugin's register is refused, and the backend stays); a copy bound to any
    /// plugin but `accounts` (a backend plugin's included) refuses every call on a connected
    /// account's credential slot, named as the slot or as the scope's project, before the backend
    /// is asked, and passes every other call through; `accounts`' copy and the root's reach the
    /// credential slot.
    #[tokio::test]
    async fn only_backend_plugins_register_and_only_accounts_reaches_a_credential_slot() {
        use std::sync::Arc;

        use super::SecretsBackends;

        let root = SecretsBackends::new();
        let provider = root.bound_as_provider("secrets-ever", &["ever"]).unwrap();
        let databases = root.bound_to("databases").unwrap();
        let accounts = root.bound_to("accounts").unwrap();
        let real = Arc::new(Counting::new("ever"));
        provider.register(real.clone()).unwrap();
        for (plugin, copy) in [("databases", &databases), ("accounts", &accounts)] {
            let refused = copy
                .register(Arc::new(Counting::new("ever")))
                .unwrap_err()
                .to_string();
            assert!(refused.contains("not-the-provider"), "{plugin}: {refused}");
            assert!(refused.contains(&format!("`{plugin}`")), "{refused}");
        }
        root.register(Arc::new(Counting::new("other"))).unwrap();
        assert_eq!(databases.ids(), ["ever", "other"], "one registry");
        let again = databases
            .bound_as_provider("secrets-ever", &["ever"])
            .unwrap_err()
            .to_string();
        assert!(again.contains("not-the-root"), "{again}");

        let ws = WorkspaceId::new();
        let at = |slot: &str| SecretTarget {
            workspace: ws,
            project: None,
            actor: None,
            slot: Some(slot.to_owned()),
        };
        let as_project = SecretTarget {
            workspace: ws,
            project: Some(ever_one_project_registry_api::ProjectRef {
                id: "acc_01JTESTCONNECTION".into(),
                workspace: ws,
                slug: "a".into(),
                name: "A".into(),
                provider: "github".into(),
                owner: "o".into(),
                repo: "r".into(),
                branch: "main".into(),
                status: "active".into(),
                created_by: None,
                kind: "app".into(),
                labels: std::collections::BTreeMap::new(),
            }),
            actor: None,
            slot: None,
        };
        for (plugin, copy) in [("databases", &databases), ("secrets-ever", &provider)] {
            let theirs = copy.get("ever").unwrap();
            for target in [at("acc_01JTESTCONNECTION"), as_project.clone()] {
                for answer in every_call(theirs.as_ref(), &target).await {
                    let refused = answer.unwrap_err();
                    assert!(refused.contains("not-the-owner"), "{plugin}: {refused}");
                    assert!(refused.contains(&format!("`{plugin}`")), "{refused}");
                }
            }
        }
        assert_eq!(real.calls(), 0, "refused before the backend is asked");
        let theirs = databases.get("ever").unwrap();
        assert!(
            every_call(theirs.as_ref(), &at("var_01JTESTVARIABLE"))
                .await
                .iter()
                .all(Result::is_ok),
            "an ordinary slot goes through"
        );
        assert_eq!(real.calls(), 8);
        for copy in [&accounts, &root] {
            let answers = every_call(
                copy.get("ever").unwrap().as_ref(),
                &at("acc_01JTESTCONNECTION"),
            )
            .await;
            assert!(answers.iter().all(Result::is_ok), "{answers:?}");
        }
        assert_eq!(real.calls(), 24, "accounts and the root reach the backend");
        assert_eq!(theirs.id(), "ever");
        assert!(theirs.readable());
        // The flags are the backend's, through the guard.
        assert!(theirs.addresses_slots());
        assert!(theirs.erases_versions());
        // The guard answers no external-manager call (its path is free text), and the backend is
        // not asked; `accounts`' copy and the root's get the backend's answers.
        for (plugin, copy) in [("databases", &databases), ("secrets-ever", &provider)] {
            let theirs = copy.get("ever").unwrap();
            for answer in every_external_call(theirs.as_ref(), ws).await {
                let refused = answer.unwrap_err();
                assert!(refused.contains("not-a-manager"), "{plugin}: {refused}");
                assert!(refused.contains(&format!("`{plugin}`")), "{refused}");
            }
        }
        assert_eq!(real.calls(), 24, "refused before the backend is asked");
        for copy in [&accounts, &root] {
            let answers = every_external_call(copy.get("ever").unwrap().as_ref(), ws).await;
            assert!(answers.iter().all(Result::is_ok), "{answers:?}");
        }
        assert_eq!(real.calls(), 30);
    }

    /// A backend whose id changes after it is registered (a bug, or a backend after another's
    /// place): the registry keeps the id it read at registration.
    struct Renamed(std::sync::atomic::AtomicBool);

    #[async_trait::async_trait]
    impl super::SecretsBackend for Renamed {
        fn id(&self) -> &'static str {
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                "ever"
            } else {
                "renamed"
            }
        }

        fn readable(&self) -> bool {
            true
        }

        async fn list(
            &self,
            _: &SecretTarget,
            _: Option<&str>,
        ) -> Result<Vec<super::SecretMeta>, super::SecretsError> {
            Ok(Vec::new())
        }

        async fn set(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &str,
            _: &SecretValue,
        ) -> Result<(), super::SecretsError> {
            Ok(())
        }

        async fn delete(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &str,
        ) -> Result<bool, super::SecretsError> {
            Ok(true)
        }

        async fn resolve(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &[String],
        ) -> Result<std::collections::BTreeMap<String, SecretValue>, super::SecretsError> {
            Ok(std::collections::BTreeMap::new())
        }
    }

    /// A backend plugin's copy registers only the ids it provides (the server binds it with them),
    /// whoever registers first. `secrets-github`'s copy cannot put a `ever` of its own in the real
    /// one's place (`not-the-provider`, naming the id and what it provides), and every copy still
    /// reaches the real `ever`. A backend registered before the real `ever`, whose id then changes
    /// to `ever`, stays under the id it had, so lookups still find the real one. Controls:
    /// `secrets-ever` re-registers its own id; the root's copy replaces any id, which keeps its
    /// holder, and a provider's own id that the root registered is not the provider's to take.
    #[tokio::test]
    async fn a_backend_plugin_registers_only_its_own_ids() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use super::SecretsBackends;

        /// Whether every call of `copy`'s `ever` on `target` goes through.
        async fn reaches(copy: &SecretsBackends, target: &SecretTarget) -> bool {
            every_call(copy.get("ever").unwrap().as_ref(), target)
                .await
                .iter()
                .all(Result::is_ok)
        }

        let root = SecretsBackends::new();
        let ever = root.bound_as_provider("secrets-ever", &["ever"]).unwrap();
        let github = root
            .bound_as_provider("secrets-github", &["github"])
            .unwrap();
        let databases = root.bound_to("databases").unwrap();
        let real = Arc::new(Counting::new("ever"));
        ever.register(real.clone()).unwrap();
        github.register(Arc::new(Counting::new("github"))).unwrap();

        let impostor = Arc::new(Counting::new("ever"));
        let refused = github.register(impostor.clone()).unwrap_err().to_string();
        for part in [
            "not-the-provider",
            "`secrets-github`",
            "`ever` backend",
            "provides `github` only",
        ] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
        let ws = WorkspaceId::new();
        let ordinary = SecretTarget {
            workspace: ws,
            project: None,
            actor: None,
            slot: Some("var_01JTESTVARIABLE".to_owned()),
        };
        for copy in [&root, &databases, &github] {
            assert!(reaches(copy, &ordinary).await);
        }
        assert_eq!(real.calls(), 24, "every copy reaches the real `ever`");
        assert_eq!(impostor.calls(), 0, "the impostor is not registered");
        assert_eq!(root.ids(), ["ever", "github"]);

        // Control: `secrets-ever` re-registers its own id.
        let again = Arc::new(Counting::new("ever"));
        ever.register(again.clone()).unwrap();
        assert!(reaches(&databases, &ordinary).await);
        assert_eq!((real.calls(), again.calls()), (24, 8));

        // Control: the root's copy replaces any id, and the id keeps its holder.
        root.register(impostor.clone()).unwrap();
        assert!(reaches(&databases, &ordinary).await);
        assert_eq!(impostor.calls(), 8, "the root's register");
        ever.register(real.clone()).unwrap();
        assert!(reaches(&databases, &ordinary).await);
        assert_eq!(real.calls(), 32);

        // A provider's own id that the root registered is the root's.
        let fixture = root
            .bound_as_provider("secrets-fixture", &["fixture"])
            .unwrap();
        root.register(Arc::new(Counting::new("fixture"))).unwrap();
        let refused = fixture
            .register(Arc::new(Counting::new("fixture")))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("not-the-provider"), "{refused}");
        assert!(refused.contains("the server registered it"), "{refused}");

        // In a registry of its own, a backend registered first as `renamed` and then renamed `ever`
        // stays `renamed`: the real `ever`, registered after it, is the one found.
        let root = SecretsBackends::new();
        let ever = root.bound_as_provider("secrets-ever", &["ever"]).unwrap();
        let renamed = Arc::new(Renamed(AtomicBool::new(false)));
        root.register(renamed.clone()).unwrap();
        let real = Arc::new(Counting::new("ever"));
        ever.register(real.clone()).unwrap();
        renamed.0.store(true, Ordering::SeqCst);
        assert!(reaches(&root, &ordinary).await);
        assert_eq!(real.calls(), 8, "`ever` is the real one");
        assert!(root.get("renamed").is_some());
        assert_eq!(root.ids(), ["renamed", "ever"]);
    }

    /// Were the holder whoever registered first, with `openbao` not configured (nothing registers
    /// it), `secrets-github` could register an `openbao` of its own and hold it. Its copy registers
    /// only `github`: the `openbao` is refused while nobody holds the id, which stays unregistered.
    /// Control: `secrets-openbao`'s copy registers it after.
    #[tokio::test]
    async fn a_backend_plugin_cannot_claim_an_id_nobody_holds() {
        use std::sync::Arc;

        use super::SecretsBackends;

        let root = SecretsBackends::new();
        let github = root
            .bound_as_provider("secrets-github", &["github"])
            .unwrap();
        let openbao = root
            .bound_as_provider("secrets-openbao", &["openbao"])
            .unwrap();
        github.register(Arc::new(Counting::new("github"))).unwrap();
        let impostor = Arc::new(Counting::new("openbao"));
        let refused = github.register(impostor.clone()).unwrap_err().to_string();
        for part in ["not-the-provider", "`secrets-github`", "`openbao` backend"] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
        assert!(root.get("openbao").is_none(), "the id stays unregistered");
        assert_eq!(root.ids(), ["github"]);

        // Control: `secrets-openbao` registers its own id afterwards.
        let real = Arc::new(Counting::new("openbao"));
        openbao.register(real.clone()).unwrap();
        let target = SecretTarget {
            workspace: WorkspaceId::new(),
            project: None,
            actor: None,
            slot: Some("var_01JTESTVARIABLE".to_owned()),
        };
        let answers = every_call(root.get("openbao").unwrap().as_ref(), &target).await;
        assert!(answers.iter().all(Result::is_ok), "{answers:?}");
        assert_eq!((real.calls(), impostor.calls()), (8, 0));
    }

    /// The external managers are bound to each plugin as the backends are, each manager plugin with
    /// its own ids. The `secrets` plugin's copy (it binds workspaces to the managers) registers
    /// none, and `secrets-aws`' copy cannot put an `openbao` of its own in the real one's place,
    /// while nobody holds `openbao` or after `secrets-openbao` registered it. Every copy answers
    /// the registered manager itself, so its own `check_binding` is the one a binding meets.
    /// Controls: `secrets-openbao` registers its own id and re-registers it; the root's copy
    /// replaces it, and the id keeps its holder.
    #[test]
    fn only_manager_plugins_register_and_each_only_its_own_ids() {
        use std::sync::Arc;

        use super::{ExternalManagers, SecretsBackend};

        let root = ExternalManagers::new();
        let openbao = root
            .bound_as_provider("secrets-openbao", &["openbao"])
            .unwrap();
        let aws = root.bound_as_provider("secrets-aws", &["aws"]).unwrap();
        let secrets = root.bound_to("secrets").unwrap();
        aws.register(Arc::new(Counting::new("aws"))).unwrap();

        // Nobody holds `openbao` yet: neither copy may claim it.
        let impostor = Arc::new(Counting::new("openbao"));
        let refused = secrets.register(impostor.clone()).unwrap_err().to_string();
        assert!(refused.contains("not-the-provider"), "{refused}");
        let refused = aws.register(impostor.clone()).unwrap_err().to_string();
        for part in [
            "not-the-provider",
            "`secrets-aws`",
            "`openbao` manager",
            "provides `aws` only",
        ] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
        assert!(root.get("openbao").is_none(), "the id stays unregistered");

        // Control: `secrets-openbao` registers its own id; the others still cannot replace it.
        let counting = Arc::new(Counting::new("openbao"));
        let real: Arc<dyn SecretsBackend> = counting.clone();
        openbao.register(real.clone()).unwrap();
        for (plugin, copy) in [("secrets", &secrets), ("secrets-aws", &aws)] {
            let refused = copy.register(impostor.clone()).unwrap_err().to_string();
            assert!(refused.contains("not-the-provider"), "{plugin}: {refused}");
            for each in [&root, &secrets, &aws, &openbao] {
                assert!(
                    Arc::ptr_eq(&each.get("openbao").unwrap(), &real),
                    "{plugin} replaced the manager"
                );
            }
        }
        assert_eq!(root.ids(), ["aws", "openbao"]);
        // The binding check a workspace meets is the registered manager's own.
        secrets
            .get("openbao")
            .unwrap()
            .check_binding(&serde_json::json!({}))
            .unwrap();
        assert_eq!((counting.calls(), impostor.calls()), (1, 0));
        let again = secrets
            .bound_as_provider("secrets-openbao", &["openbao"])
            .unwrap_err()
            .to_string();
        assert!(again.contains("not-the-root"), "{again}");

        // Control: `secrets-openbao` re-registers its own id.
        let own: Arc<dyn SecretsBackend> = Arc::new(Counting::new("openbao"));
        openbao.register(own.clone()).unwrap();
        assert!(Arc::ptr_eq(&secrets.get("openbao").unwrap(), &own));
        // Control: the root's copy replaces it, and the id keeps its holder.
        root.register(real.clone()).unwrap();
        assert!(Arc::ptr_eq(&secrets.get("openbao").unwrap(), &real));
        openbao.register(own.clone()).unwrap();
        assert!(Arc::ptr_eq(&secrets.get("openbao").unwrap(), &own));
    }

    /// A secret value wipes its bytes, and does so when it is dropped (the marker is the zeroize
    /// crate's promise for a type whose `Drop` wipes it). Its `Debug` still prints nothing of it.
    #[test]
    fn a_secret_value_is_wiped_when_it_is_dropped() {
        fn wiped_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        wiped_on_drop::<SecretValue>();
        let mut value = SecretValue::new("tok-wiped-not-printed");
        zeroize::Zeroize::zeroize(&mut value);
        assert!(value.expose().is_empty(), "the value was not wiped");
        assert_eq!(
            format!("{:?}", SecretValue::new("tok-wiped-not-printed")),
            "SecretValue(<redacted>)"
        );
    }

    /// A backend written without `erase`: it keeps the contract's defaults.
    struct Bare;

    #[async_trait::async_trait]
    impl super::SecretsBackend for Bare {
        fn id(&self) -> &'static str {
            "bare"
        }

        fn readable(&self) -> bool {
            true
        }

        async fn list(
            &self,
            _: &SecretTarget,
            _: Option<&str>,
        ) -> Result<Vec<super::SecretMeta>, super::SecretsError> {
            Ok(Vec::new())
        }

        async fn set(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &str,
            _: &SecretValue,
        ) -> Result<(), super::SecretsError> {
            Ok(())
        }

        async fn delete(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &str,
        ) -> Result<bool, super::SecretsError> {
            Ok(true)
        }

        async fn resolve(
            &self,
            _: &SecretTarget,
            _: &str,
            _: &[String],
        ) -> Result<std::collections::BTreeMap<String, SecretValue>, super::SecretsError> {
            Ok(std::collections::BTreeMap::new())
        }
    }

    /// A backend that does not implement `erase` refuses it, even though its `delete` works (a
    /// default of `delete` would leave kept versions), and does not claim to erase versions.
    /// Control: its `delete` still answers.
    #[tokio::test]
    async fn erase_is_unsupported_unless_a_backend_implements_it() {
        use super::SecretsBackend as _;
        let target = SecretTarget {
            workspace: WorkspaceId::new(),
            project: None,
            actor: None,
            slot: Some("acc_01".into()),
        };
        assert!(matches!(
            Bare.erase(&target, "_", "token").await,
            Err(super::SecretsError::Unsupported(_))
        ));
        assert!(!Bare.erases_versions());
        assert!(Bare.delete(&target, "_", "token").await.unwrap());
    }

    #[test]
    fn variable_names_allow_lower_case_but_not_reserved_prefixes() {
        assert!(valid_variable_name("DATABASE_URL"));
        assert!(valid_variable_name("node_env"));
        assert!(valid_variable_name("_x"));
        assert!(!valid_variable_name("1x"));
        assert!(!valid_variable_name("a-b"));
        assert!(!valid_variable_name(""));
        assert!(!valid_variable_name(&"A".repeat(129)));
        assert!(valid_variable_name(&"A".repeat(128)));
        // G-ENV-04: the platform's names cannot be set.
        for reserved in ["EVER_ONE_X", "ONE_SEAL_KEYS", "EVER_AUTH_TOKEN"] {
            assert!(!valid_variable_name(reserved), "{reserved}");
        }
    }

    /// The account credential prefix, and nothing else, is one.
    #[test]
    fn an_account_credential_slot_is_recognised() {
        assert!(super::account_slot("acc_01JTESTCONNECTION"));
        for scope in ["var_01JTESTVARIABLE", "_team", "prj_01", "acc", "xacc_01"] {
            assert!(!super::account_slot(scope), "{scope}");
        }
    }

    #[test]
    fn a_slot_is_its_own_address() {
        let workspace = WorkspaceId::new();
        let team = SecretTarget {
            workspace,
            project: None,
            actor: None,
            slot: None,
        };
        assert_eq!(team.scope_key(), format!("{workspace}/_team"));
        let slot = SecretTarget {
            slot: Some("var_01".into()),
            ..team.clone()
        };
        assert_eq!(slot.scope_key(), format!("{workspace}/var_01"));
        assert_eq!(
            slot.address("_", "TOKEN"),
            format!("{workspace}/var_01/_/TOKEN")
        );
    }

    #[test]
    fn names_are_env_var_names() {
        assert!(valid_secret_name("DATABASE_URL"));
        assert!(valid_secret_name("_X1"));
        assert!(!valid_secret_name("database_url"));
        assert!(!valid_secret_name("1X"));
        assert!(!valid_secret_name("A-B"));
        assert!(!valid_secret_name(""));
        assert!(!valid_secret_name("ONE_SEAL_KEYS"));
        assert!(
            !valid_secret_name("EVER_AUTH_TOKEN"),
            "a project cannot replace the session's identity"
        );
    }

    #[test]
    fn platform_names_are_reserved() {
        // The program's identity (spec 009): written by the platform, last, never by a project.
        for name in ["EVER_AUTH_URL", "EVER_AUTH_TOKEN", "EVER_AUTH_ANYTHING"] {
            assert!(!valid_secret_name(name), "{name}");
        }
        assert!(!valid_secret_name("ONE_RUNNER_TOKEN"));
        assert!(!valid_secret_name("EVER_ONE_X"));
        assert!(
            valid_secret_name("EVER_AUTHOR"),
            "only the EVER_AUTH_ prefix is reserved"
        );
    }

    #[test]
    fn environments_are_slugs() {
        assert!(valid_environment("production"));
        assert!(valid_environment("qa-2"));
        assert!(!valid_environment("Prod"));
        assert!(!valid_environment("-x"));
        assert!(!valid_environment(""));
    }

    /// A secret that is one text is read by field when it is a JSON object, whole under `value`.
    #[test]
    fn a_text_secret_is_read_by_field_or_whole() {
        let object = r#"{"api_key":"sk_1","port":8443,"on":true,"nested":{"a":1},"none":null}"#;
        assert_eq!(
            super::external_field(object, "api_key").as_deref(),
            Some("sk_1")
        );
        assert_eq!(
            super::external_field(object, "port").as_deref(),
            Some("8443")
        );
        assert_eq!(super::external_field(object, "on").as_deref(), Some("true"));
        assert_eq!(
            super::external_field(object, "nested").as_deref(),
            Some(r#"{"a":1}"#)
        );
        assert_eq!(super::external_field(object, "none"), None);
        assert_eq!(super::external_field(object, "missing"), None);
        assert_eq!(
            super::external_field(object, "value").as_deref(),
            Some(object),
            "the whole text, when no field is called `value`"
        );
        assert_eq!(
            super::external_field(r#"{"value":"inner"}"#, "value").as_deref(),
            Some("inner")
        );
        assert_eq!(
            super::external_fields(object),
            vec!["api_key", "nested", "none", "on", "port"]
        );
        for text in ["just-text", "[1,2]", "42", "", "{}"] {
            assert_eq!(super::external_field(text, "value").as_deref(), Some(text));
            assert_eq!(super::external_field(text, "api_key"), None, "{text}");
            assert_eq!(super::external_fields(text), vec!["value"], "{text}");
        }
    }

    #[test]
    fn values_never_print() {
        assert_eq!(
            format!("{:?}", SecretValue::new("hunter2")),
            "SecretValue(<redacted>)"
        );
    }
}
