//! Installing a gateway: each target kind that can hold one says how, in the slot [`GatewayHosts`].

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{KeyedNames, KeyedSlot, OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The two shapes of the same program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Form {
    /// A process on a server, in a cluster or on this computer.
    Server,
    /// A worker in the customer's edge account.
    Worker,
}

/// Whether the gateway guards the target's routes yet (decision 24).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GatewayMode {
    /// It does not.
    #[default]
    Off,
    /// The old sign-in decides, and differences to the gateway's answer are counted.
    Shadow,
    /// It decides.
    On,
}

/// Whose machines the gateway runs on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    /// The customer's own.
    #[default]
    Yours,
    /// Those of the installation.
    Ours,
}

/// A gateway as it should be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayWish {
    /// The gateway (`gtw_…`).
    pub gateway: String,
    /// Its workspace: one gateway belongs to exactly one.
    pub workspace: WorkspaceId,
    /// Its target (`tgt_…`).
    pub target: String,
    /// The host of its home page.
    pub home_host: String,
    /// Its shape.
    pub form: Form,
    /// Whose machines it runs on.
    pub place: Place,
    /// Whether it decides.
    pub mode: GatewayMode,
    /// The program, by digest (`sha256:…`).
    pub digest: String,
    /// The public half of the workspace's policy key, as a JWK. The gateway keeps to it.
    pub policy_key: Value,
}

/// What an install or an update would do to one thing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanLine {
    /// The thing, in words (`a container beside the edge proxy`).
    pub what: String,
    /// What happens to it.
    pub action: PlanAction,
    /// What a person should know first (a cost, a limit, people who lose a way in).
    pub note: Option<String>,
}

/// What happens to a thing of a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanAction {
    /// It is there and stays.
    Keep,
    /// It is made.
    Create,
    /// It is changed in place.
    Change,
    /// It goes.
    Remove,
}

/// The steps of the programs that change the place itself (decisions 26, 29 and 33). Each looks at
/// what exists first, so running it again is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostStep {
    /// What the gateway needs around it: directories, networks, stores.
    Resources,
    /// The wanted digest, started beside whatever runs.
    Start,
    /// New requests go to the wanted digest; the old one ends after its open connections.
    Switch,
    /// New requests go to the digest before.
    Return,
    /// The gateway goes; its store is kept for 30 days.
    Remove,
}

/// What a target sees of a gateway.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostState {
    /// The digest that takes requests; none when nothing runs.
    pub serving: Option<String>,
    /// The digests that stay ready for the way back, newest first.
    pub kept: Vec<String>,
    /// Whether it answers its own checks.
    pub healthy: bool,
    /// Proven that nothing but the gateway reaches the apps behind it.
    pub private_network: bool,
    /// Why a step cannot go on by itself.
    pub waiting: Option<Waiting>,
}

/// A step that waits for a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    /// What is in the way.
    pub cause: String,
    /// What a person can do about it.
    pub remedy: String,
}

/// What a target plugin provides behind [`GatewayHosts`].
#[async_trait]
pub trait GatewayHost: Send + Sync {
    /// The kind of target it installs on (`node`, `kubernetes`).
    fn kind(&self) -> &'static str;

    /// The shapes it can run.
    fn forms(&self) -> &'static [Form];

    /// What [`Self::apply`] would do. Changes nothing.
    ///
    /// # Errors
    /// A target that cannot hold a gateway, with the reason.
    async fn plan(&self, wish: &GatewayWish) -> Result<Vec<PlanLine>, OneError>;

    /// Does one step and answers what is there afterwards.
    ///
    /// # Errors
    /// The target's. What a person has to do first is not an error but [`HostState::waiting`].
    async fn apply(&self, wish: &GatewayWish, step: HostStep) -> Result<HostState, OneError>;

    /// What is there now.
    ///
    /// # Errors
    /// The target's.
    async fn look(&self, workspace: WorkspaceId, gateway: &str) -> Result<HostState, OneError>;

    /// Lets somebody claim the gateway again (decision 47): `hash` is the SHA-256 of the secret in
    /// the claim link, which the target never sees.
    ///
    /// # Errors
    /// The target's, or a form whose owner does this without One.
    async fn reset_first_admin(
        &self,
        workspace: WorkspaceId,
        gateway: &str,
        hash: [u8; 32],
    ) -> Result<(), OneError>;
}

/// The registry's names in a refusal and its log line.
const HOSTS: KeyedNames = KeyedNames {
    slot: "gateway hosts",
    what: "gateway host",
    key: "target kind",
};

/// The slot of the hosts, by target kind. The server binds each plugin's copy as for every keyed
/// registry ([`KeyedSlot`]): a target plugin registers its own kind and no other.
#[derive(Clone)]
pub struct GatewayHosts {
    inner: KeyedSlot<&'static str, dyn GatewayHost>,
}

impl Default for GatewayHosts {
    fn default() -> Self {
        Self {
            inner: KeyedSlot::new(HOSTS),
        }
    }
}

impl std::fmt::Debug for GatewayHosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayHosts")
            .field("kinds", &self.kinds())
            .finish_non_exhaustive()
    }
}

impl GatewayHosts {
    /// An empty registry (the root's copy).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy bound to `plugin`, which registers none.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: self.inner.bound_to(plugin)?,
        })
    }

    /// A copy bound to `plugin`, which registers the hosts of `kinds` and no other.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_as_provider(
        &self,
        plugin: &'static str,
        kinds: &'static [&'static str],
    ) -> Result<Self, OneError> {
        Ok(Self {
            inner: self.inner.bound_as_provider(plugin, kinds)?,
        })
    }

    /// Adds a host under its kind.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy that does not provide this kind.
    pub fn register(&self, host: Arc<dyn GatewayHost>) -> Result<(), OneError> {
        self.inner.register(host, GatewayHost::kind)
    }

    /// The host of a target kind; none when a gateway cannot run there.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<Arc<dyn GatewayHost>> {
        self.inner.get(kind)
    }

    /// The target kinds a gateway can run on, sorted.
    #[must_use]
    pub fn kinds(&self) -> Vec<&'static str> {
        let mut kinds = self.inner.keys();
        kinds.sort_unstable();
        kinds
    }
}
