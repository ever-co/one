//! What One says to a running gateway and hears from it, beside the document itself; and what One answers
//! a gateway that asks over the link ([`GatewayControls`]).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{BoundSlot, KeyedNames, KeyedSlot, OneError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::apps::AppRef;
use crate::hosts::Form;

/// The answer of a slot that the `app-gateway` plugin fills, without it.
pub(crate) fn no_plugin() -> OneError {
    OneError::NotConfigured("no app gateway plugin is installed".into())
}

/// Tells gateways of one form that a newer document waits.
#[async_trait]
pub trait GatewayLink: Send + Sync {
    /// The form it reaches.
    fn form(&self) -> Form;

    /// Tells `gateway` (`gtw_…`) that `version` waits. A server asks for it itself; a worker is sent
    /// it. A nudge that gets lost does no harm: both ask again by themselves.
    ///
    /// # Errors
    /// A gateway that did not answer.
    async fn nudge(&self, gateway: &str, version: u64) -> Result<(), OneError>;
}

/// The registry's names in a refusal and its log line.
const LINKS: KeyedNames = KeyedNames {
    slot: "gateway links",
    what: "gateway link",
    key: "form",
};

/// The slot of the links, one per form.
#[derive(Clone)]
pub struct GatewayLinks {
    inner: KeyedSlot<&'static str, dyn GatewayLink>,
}

impl Default for GatewayLinks {
    fn default() -> Self {
        Self {
            inner: KeyedSlot::new(LINKS),
        }
    }
}

impl std::fmt::Debug for GatewayLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayLinks").finish_non_exhaustive()
    }
}

const fn form_key(form: Form) -> &'static str {
    match form {
        Form::Server => "server",
        Form::Worker => "worker",
    }
}

impl GatewayLinks {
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

    /// A copy bound to `plugin`, which registers the links of `forms` (`server`, `worker`) and no
    /// other.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_as_provider(
        &self,
        plugin: &'static str,
        forms: &'static [&'static str],
    ) -> Result<Self, OneError> {
        Ok(Self {
            inner: self.inner.bound_as_provider(plugin, forms)?,
        })
    }

    /// Adds a link under its form.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy that does not provide this form.
    pub fn register(&self, link: Arc<dyn GatewayLink>) -> Result<(), OneError> {
        self.inner.register(link, |link| form_key(link.form()))
    }

    /// The link to gateways of `form`.
    #[must_use]
    pub fn get(&self, form: Form) -> Option<Arc<dyn GatewayLink>> {
        self.inner.get(form_key(form))
    }
}

/// One test call to one version of an app (decisions 77 and 83).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeCall {
    /// The app.
    pub app: AppRef,
    /// The release to call, whether it takes visitors yet or not.
    pub version: String,
    /// A path the app's document names for its health or for the check after a release.
    pub path: String,
    /// The method.
    pub method: ProbeMethod,
    /// Whether to come as the built-in test identity. Without it a private path has to refuse.
    pub signed_in: bool,
}

/// The methods of a test call: it changes nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ProbeMethod {
    /// `GET`
    #[default]
    Get,
    /// `HEAD`
    Head,
}

/// What a test call brings back: never the body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// The status.
    pub status: u16,
    /// How long it took.
    pub milliseconds: u32,
    /// The SHA-256 of the body, in hexadecimal digits.
    pub body_sha256: String,
}

/// What the `app-gateway` plugin provides behind [`AppProbes`].
#[async_trait]
pub trait AppProbe: Send + Sync {
    /// Makes one call through the app's gateway.
    ///
    /// # Errors
    /// `test_path_refused` (forbidden) for a path the document does not name; a gateway that did not
    /// answer.
    async fn call(&self, probe: &ProbeCall) -> Result<ProbeResult, OneError>;
}

/// The slot of the test call.
#[derive(Clone, Default)]
pub struct AppProbes {
    inner: BoundSlot<dyn AppProbe>,
}

ever_one_core::single_provider_slot!(AppProbes, inner, dyn AppProbe);

impl std::fmt::Debug for AppProbes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppProbes").finish_non_exhaustive()
    }
}

impl AppProbes {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the probe.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy that does not provide the slot.
    pub fn install(&self, probe: Arc<dyn AppProbe>) -> Result<(), OneError> {
        self.inner.install(probe)
    }

    /// The probe.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without an `app-gateway` plugin.
    pub fn get(&self) -> Result<Arc<dyn AppProbe>, OneError> {
        self.inner.get().ok_or_else(no_plugin)
    }
}

/// What a gateway's document says about the platform's services. Their own contract (S3) says what
/// stands inside.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServicesPart {
    /// `services` of each app, by its id (`app_…`).
    pub apps: BTreeMap<String, Map<String, Value>>,
    /// `limits` of the gateway.
    pub limits: Map<String, Value>,
}

/// What a gateway reported about the services: numbered entries, by list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceReport {
    /// The entries of each list.
    pub lists: BTreeMap<String, Vec<Value>>,
}

/// How far each list of a [`ServiceReport`] was taken in: the gateway sends what comes after again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acks {
    /// The number of the last entry kept, by list.
    pub lists: BTreeMap<String, u64>,
}

/// What the plugin of the platform's services provides behind [`GatewayServices`].
#[async_trait]
pub trait ServicesSource: Send + Sync {
    /// The part of `gateway`'s document that belongs to the services.
    ///
    /// # Errors
    /// The store's.
    async fn part(&self, gateway: &str) -> Result<ServicesPart, OneError>;

    /// Takes in what `gateway` reported.
    ///
    /// # Errors
    /// The store's: nothing was taken in.
    async fn reported(&self, gateway: &str, report: &ServiceReport) -> Result<Acks, OneError>;
}

/// The slot of the services' part.
#[derive(Clone, Default)]
pub struct GatewayServices {
    inner: BoundSlot<dyn ServicesSource>,
}

ever_one_core::single_provider_slot!(GatewayServices, inner, dyn ServicesSource);

impl std::fmt::Debug for GatewayServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayServices").finish_non_exhaustive()
    }
}

impl GatewayServices {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the source.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy that does not provide the slot.
    pub fn install(&self, source: Arc<dyn ServicesSource>) -> Result<(), OneError> {
        self.inner.install(source)
    }

    /// The services' part of `gateway`'s document; empty without a source: no app has a service then.
    ///
    /// # Errors
    /// The source's.
    pub async fn part(&self, gateway: &str) -> Result<ServicesPart, OneError> {
        match self.inner.get() {
            Some(source) => source.part(gateway).await,
            None => Ok(ServicesPart::default()),
        }
    }

    /// Hands on what `gateway` reported. Without a source nothing is taken in, and the gateway keeps
    /// it.
    ///
    /// # Errors
    /// The source's.
    pub async fn reported(&self, gateway: &str, report: &ServiceReport) -> Result<Acks, OneError> {
        match self.inner.get() {
            Some(source) => source.reported(gateway, report).await,
            None => Ok(Acks::default()),
        }
    }
}

/// Whether a report was taken in ([`GatewayControl::report`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reported {
    /// It is new, and kept.
    Taken,
    /// Its number was taken before: a request sent again. Nothing changed.
    Seen,
}

/// What One answers its gateways over the link (`/v1/app-gateway/link/*`, plan section 3), once a request is
/// proven by the gateway's control key. The `app-gateway` plugin will fill it; the router of
/// `ever-one-app-gateway-link` proves each request and then asks it.
#[async_trait]
pub trait GatewayControl: Send + Sync {
    /// The public control key of `gateway` whose thumbprint is `key`, as the installation gave it to One
    /// (decision 27): a JWK. `None` for a key that is not this gateway's.
    ///
    /// # Errors
    /// The store's.
    async fn key(&self, gateway: &str, key: &str) -> Result<Option<Map<String, Value>>, OneError>;

    /// A document of `gateway` newer than version `after`, as the gateway takes it (`head`,
    /// `signature`, `nextSignature`). It answers as soon as there is one and at the latest after `hold`,
    /// with `None` when there is none by then.
    ///
    /// # Errors
    /// The store's.
    async fn newer(
        &self,
        gateway: &str,
        after: u64,
        hold: Duration,
    ) -> Result<Option<Value>, OneError>;

    /// The bytes of the part with `digest` of a document of `gateway`; `None` when none of its documents
    /// has it.
    ///
    /// # Errors
    /// The store's.
    async fn part(&self, gateway: &str, digest: &str) -> Result<Option<Vec<u8>>, OneError>;

    /// Recheck enrollment at delivery and at receipt of a private test
    /// order. A report, even one containing a receipt, cannot answer it.
    ///
    /// # Errors
    /// The store's. No order or result may pass on failure.
    async fn probe(
        &self,
        _gateway: &str,
        _key: &str,
        _program: &str,
        _policy: u64,
    ) -> Result<bool, OneError> {
        Ok(false)
    }

    /// Store local changes proven by the gateway's current control key.
    /// The delivery status has no effect on a policy's `localSeen`.
    ///
    /// # Errors
    /// The store's. The entire batch is retried.
    async fn changes(
        &self,
        _key: &str,
        _batch: &crate::changes::Batch,
    ) -> Result<crate::changes::Delivery, OneError> {
        Ok(crate::changes::Delivery::Unavailable)
    }

    /// Takes in report `number` of `gateway` (S2 section 5, rule 7). A number counts once, by its value
    /// and not by its order: the copies of one gateway share one counter, so their reports come in any
    /// order. [`Reported::Seen`] for a number taken before. The numbers seen are kept 24 hours, as long
    /// as the gateway keeps its reports, so that they stay bounded.
    ///
    /// # Errors
    /// The store's: nothing was taken in.
    async fn report(
        &self,
        gateway: &str,
        number: u64,
        report: &Value,
    ) -> Result<Reported, OneError>;
}

/// The slot of the link's answers.
#[derive(Clone, Default)]
pub struct GatewayControls {
    inner: BoundSlot<dyn GatewayControl>,
}

ever_one_core::single_provider_slot!(GatewayControls, inner, dyn GatewayControl);

impl std::fmt::Debug for GatewayControls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayControls").finish_non_exhaustive()
    }
}

impl GatewayControls {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs what answers.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy that does not provide the slot.
    pub fn install(&self, control: Arc<dyn GatewayControl>) -> Result<(), OneError> {
        self.inner.install(control)
    }

    /// What answers.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without an `app-gateway` plugin.
    pub fn get(&self) -> Result<Arc<dyn GatewayControl>, OneError> {
        self.inner.get().ok_or_else(no_plugin)
    }
}
