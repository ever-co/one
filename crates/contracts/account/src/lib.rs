//! `ever-one-account-api` — connected accounts (spec 081 / H60).
//!
//! H59 reads a machine; this contract reads **an account**: at a cloud provider (servers, volumes,
//! addresses, firewalls, load balancers, managed databases, buckets, clusters, DNS zones) or at
//! another platform (its projects). Everything here is a seam other crates plug into
//! (constitution I):
//!
//! - an [`AccountProvider`] says how a person connects ([`AccountProvider::connect_methods`]),
//!   checks a credential ([`AccountProvider::verify`]), and **reads** what the account holds
//!   ([`AccountProvider::list`], [`AccountProvider::describe`]). Read-only by contract: a provider
//!   makes list and get calls only, which the conformance kit ([`testing`], feature `testing`)
//!   proves on recorded requests. Providers register into the [`AccountProviders`] slot;
//! - [`kinds`]: the item kinds an account reports, each with the allow-list of facts that may
//!   be stored about it ([`kinds::facts_of`]);
//! - [`source`]: an account as a discovery source (`account.<provider>`): the [`source::AccountSource`]
//!   adapter a provider registers into H59's `Sources`, and the [`source::AccountScans`] slot the
//!   `accounts` plugin fills with the scan itself;
//! - [`cloud`]: [`cloud::CloudAccount`], an account provider over a cloud provider that has the
//!   `inventory` capability, so one plugin serves "create machines" and "see what is there";
//! - [`lend`]: the [`CredentialLender`] slot, through which the `accounts` plugin lends a
//!   connection's credential to another plugin for one purpose (spec 081 plan D2), audited per
//!   lend.
//!
//! A credential is a [`Credential`]: field names and [`SecretValue`]s, whose `Debug` prints the
//! names only. It is given to a provider for one call ([`AccountCx`]); the `accounts` plugin keeps
//! it in a secrets backend, by reference, never in its own tables.
//!
//! The contract grows additively: a new field has a default, a new kind is a registration.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod cloud;
pub mod kinds;
pub mod lend;
pub mod source;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use ever_one_discovery_api::State;
pub use ever_one_secrets_api::SecretValue;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use lend::{CredentialLender, Lend, LendError, LendPurpose, Lent, Unusable};
pub use source::{AccountScan, AccountScans, AccountSource};

/// What a provider's error message holds in place of a credential value it echoed
/// ([`Credential::redact`]). The assistant refuses it as a value (spec 081).
pub const REDACTED: &str = "<redacted>";

/// How a person proves they may read an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// An API token.
    Token,
    /// A key id and its private key (or an access key and its secret).
    KeyPair,
    /// A service account's key file.
    ServiceAccount,
    /// An OAuth authorisation (a token the platform refreshes).
    Oauth,
}

impl Method {
    /// The name on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::KeyPair => "key_pair",
            Self::ServiceAccount => "service_account",
            Self::Oauth => "oauth",
        }
    }

    /// The method named `text`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "token" => Some(Self::Token),
            "key_pair" => Some(Self::KeyPair),
            "service_account" => Some(Self::ServiceAccount),
            "oauth" => Some(Self::Oauth),
            _ => None,
        }
    }
}

/// What kind of account it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Family {
    /// A cloud provider: machines, storage, networks, managed services.
    Cloud,
    /// Another platform: projects with their repositories and settings.
    Platform,
    /// A DNS provider: zones only.
    Dns,
}

impl Family {
    /// The name on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cloud => "cloud",
            Self::Platform => "platform",
            Self::Dns => "dns",
        }
    }
}

/// One field a connect method asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Field {
    /// The field's name (`token`, `private_key`): lower-case letters, digits and `_`.
    pub name: &'static str,
    /// What a person reads next to it.
    pub label: &'static str,
    /// Its value is a secret: never logged, echoed, audited or returned.
    pub secret: bool,
    /// The value spans several lines (a key file).
    pub multiline: bool,
    /// One sentence of help (where to find it).
    pub help: &'static str,
}

/// One way to connect an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ConnectMethod {
    /// The method.
    pub method: Method,
    /// The fields it asks for, in order.
    pub fields: &'static [Field],
    /// Which scopes the credential needs for what ("read is enough; …"): shown in the connect
    /// dialog.
    pub scopes: &'static str,
}

/// A credential: values by field name. `Debug` prints the field names only, never a value.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Credential {
    fields: BTreeMap<String, SecretValue>,
    external_id: Option<String>,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Credential").field(&self.names()).finish()
    }
}

impl Credential {
    /// An empty credential.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The same credential with the field `name` set to `value`.
    #[must_use]
    pub fn with(mut self, name: &str, value: impl Into<String>) -> Self {
        self.insert(name, SecretValue::new(value));
        self
    }

    /// Sets the field `name`.
    pub fn insert(&mut self, name: &str, value: SecretValue) {
        self.fields.insert(name.to_owned(), value);
    }

    /// Pin the provider identity verified for this connection. The binding is call metadata,
    /// separate from the fields stored in a secrets backend. Older connections can lack an ID.
    pub fn bind_external_id(&mut self, external_id: &str) {
        if self.external_id.is_none() && !external_id.trim().is_empty() {
            self.external_id = Some(external_id.to_owned());
        }
    }

    /// The verified account ID, if available. A provider returning identity on each response
    /// can check this before handing any inventory to discovery.
    #[must_use]
    pub fn external_id(&self) -> Option<&str> {
        self.external_id.as_deref()
    }

    /// The field `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&SecretValue> {
        self.fields.get(name)
    }

    /// The field names, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.fields.keys().map(String::as_str).collect()
    }

    /// Every field, sorted by name.
    pub fn fields(&self) -> impl Iterator<Item = (&str, &SecretValue)> {
        self.fields
            .iter()
            .map(|(name, value)| (name.as_str(), value))
    }

    /// How many fields it has.
    #[must_use]
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// Whether it has no field.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// `text` with every value of this credential (of 4 characters or more) replaced by
    /// [`REDACTED`]: a provider's error message is cleaned with it before anything stores or
    /// shows it, in case an upstream echoed what it was sent.
    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for value in self.fields.values() {
            let value = value.expose();
            if value.len() >= 4 && out.contains(value) {
                out = out.replace(value, REDACTED);
            }
        }
        out
    }
}

/// What a provider is given for one call.
#[derive(Debug, Clone, Copy)]
pub struct AccountCx<'a> {
    /// The workspace the connection belongs to.
    pub workspace: WorkspaceId,
    /// The connection's id (`acc_…`).
    pub connection: &'a str,
    /// The credential, opened for this call only.
    pub credential: &'a Credential,
    /// When the caller stops waiting: a provider sets its own request timeouts no later.
    pub deadline: Instant,
}

impl AccountCx<'_> {
    /// The time left before [`AccountCx::deadline`] (zero once it passed).
    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

/// What a successful verification says about the account.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Verified {
    /// The account's id at the provider (a team id, an account id).
    pub external_id: String,
    /// The account's name at the provider, as a person recognises it.
    pub external_name: String,
    /// The scopes the credential carries, when the provider says.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    /// Anything else worth showing (never a secret).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// How one object relates to another of the same account.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ObjectLink {
    /// The relation (`mounts`, `secured_by`, `routes_to`: H59's relations).
    pub rel: String,
    /// The other object's kind.
    pub kind: String,
    /// The other object's id at the provider.
    pub native_id: String,
}

/// One object of an account, as its provider lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderObject {
    /// The item kind ([`kinds`]).
    pub kind: String,
    /// Its id at the provider.
    pub native_id: String,
    /// Its name at the provider.
    pub name: String,
    /// Whether it runs, when the kind has such a notion.
    #[serde(default)]
    pub state: State,
    /// Configuration facts. Only the kind's allow-list is ever stored ([`kinds::keep_facts`]);
    /// a provider still drops what it knows is sensitive (a connection string) itself.
    #[serde(default)]
    pub facts: BTreeMap<String, Value>,
    /// Its relations to other objects of the account.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<ObjectLink>,
    /// The provider's tags or labels, as text (`key=value` or a bare tag).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl ProviderObject {
    /// An object of `kind` with id `native_id`, named `name`.
    #[must_use]
    pub fn new(kind: &str, native_id: &str, name: &str) -> Self {
        Self {
            kind: kind.to_owned(),
            native_id: native_id.to_owned(),
            name: name.to_owned(),
            state: State::Unknown,
            facts: BTreeMap::new(),
            links: Vec::new(),
            tags: Vec::new(),
        }
    }

    /// The same object with the fact `name = value` (a `null` is left out).
    #[must_use]
    pub fn fact(mut self, name: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        if !value.is_null() {
            self.facts.insert(name.to_owned(), value);
        }
        self
    }
}

/// One page of a listing.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ListPage {
    /// The objects of this page.
    pub objects: Vec<ProviderObject>,
    /// The next page's token; `None` on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// How many calls to the provider this page took (counted against its budget).
    #[serde(default)]
    pub calls: u32,
}

/// One object described in full.
#[derive(Debug, Clone, PartialEq)]
pub struct Described {
    /// The object as a listing shows it.
    pub object: ProviderObject,
    /// What the provider says beyond the listing (configuration, never a secret).
    pub details: Value,
    /// Variable values, only when asked for and the provider gives them (a platform project's
    /// variables): they go straight to a secrets backend and are never stored or shown.
    pub values: Option<BTreeMap<String, SecretValue>>,
}

/// How many calls the provider allows, so a scan keeps to half of it (H27 decision 25).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateBudget {
    /// Calls per hour per account.
    pub per_hour: u32,
    /// Calls in a burst.
    pub burst: u32,
}

/// Why a provider did not answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccountError {
    /// The credential is refused (revoked, expired, wrong).
    #[error("the credential was refused: {0}")]
    Unauthorized(String),
    /// The credential works but may not read this kind.
    #[error("the credential may not read {kind}")]
    Forbidden {
        /// The kind it may not read.
        kind: String,
    },
    /// The provider asks to slow down.
    #[error("rate limited by the provider")]
    RateLimited {
        /// How long it asks to wait, when it says.
        retry_after: Option<Duration>,
    },
    /// No such object.
    #[error("not found")]
    NotFound,
    /// The provider cannot do this (a kind it does not list, values it does not give).
    #[error("not supported: {0}")]
    Unsupported(String),
    /// A failure that may pass (a timeout, a 5xx answer).
    #[error("the provider failed: {0}")]
    Transient(String),
    /// The request or the answer is malformed.
    #[error("invalid: {0}")]
    Invalid(String),
}

impl AccountError {
    /// The stable code clients and stored rows carry.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unauthorized(_) => "unauthorized",
            Self::Forbidden { .. } => "forbidden",
            Self::RateLimited { .. } => "rate_limited",
            Self::NotFound => "not_found",
            Self::Unsupported(_) => "unsupported",
            Self::Transient(_) => "transient",
            Self::Invalid(_) => "invalid",
        }
    }
}

/// One kind of account (a cloud provider, a platform). **Read-only by contract**: [`list`] and
/// [`describe`] make read calls only (GETs, or the POSTs of [`read_posts`] that only query), which
/// each provider's recorded-request test proves ([`testing`]).
///
/// [`list`]: AccountProvider::list
/// [`describe`]: AccountProvider::describe
/// [`read_posts`]: AccountProvider::read_posts
#[async_trait]
pub trait AccountProvider: Send + Sync {
    /// Stable id: lower-case letters, digits and `_` ([`valid_provider_id`]): `digitalocean`,
    /// `fake`.
    fn id(&self) -> &'static str;

    /// The discovery source kind of its accounts: `account.<id>`.
    fn source_kind(&self) -> &'static str;

    /// What a person calls it.
    fn title(&self) -> &'static str;

    /// What kind of account it is.
    fn family(&self) -> Family;

    /// The ways to connect, the first being the one offered first.
    fn connect_methods(&self) -> Vec<ConnectMethod>;

    /// The item kinds it lists ([`kinds`]).
    fn capabilities(&self) -> Vec<&'static str>;

    /// Its rate limit per account.
    fn rate_budget(&self) -> RateBudget;

    /// Requests to reserve for one credential check and the default cost per page.
    /// Providers that validate scope with an additional API read must include it.
    fn read_cost(&self) -> u32 {
        1
    }

    /// Requests to reserve for a page of this kind, including any identity check.
    /// The reservation applies even when the last request fails.
    fn inventory_read_cost(&self, _kind: &str, _page: Option<&str>) -> u32 {
        self.read_cost()
    }

    /// The POST paths that only read (a query API), so the read-only proof accepts them.
    fn read_posts(&self) -> &'static [&'static str] {
        &[]
    }

    /// Whether [`AccountProvider::describe`] with `values` can answer a project's variable values
    /// (a platform that keeps them): what an import offers to copy. `false` by default.
    fn gives_values(&self) -> bool {
        false
    }

    /// Checks the credential using the declared number of authenticated reads.
    ///
    /// # Errors
    /// [`AccountError::Unauthorized`] for a refused credential; the others as they come.
    async fn verify(&self, cx: &AccountCx<'_>) -> Result<Verified, AccountError>;

    /// One page of the objects of `kind` (`page` = the previous page's `next`).
    ///
    /// # Errors
    /// [`AccountError::Forbidden`] when the credential may not read the kind,
    /// [`AccountError::RateLimited`] with the provider's `Retry-After`, the others as they come.
    async fn list(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        page: Option<&str>,
    ) -> Result<ListPage, AccountError>;

    /// One object in full; with `values`, also the variable values the provider gives (a
    /// provider that gives none answers [`AccountError::Unsupported`]).
    ///
    /// # Errors
    /// [`AccountError::NotFound`], and the others as they come.
    async fn describe(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        native_id: &str,
        values: bool,
    ) -> Result<Described, AccountError>;
}

/// Whether `id` is a provider id: a lower-case letter, then lower-case letters, digits and `_`,
/// at most 40 characters (no hyphen: it becomes a discovery source kind, `account.<id>`).
#[must_use]
pub fn valid_provider_id(id: &str) -> bool {
    let mut chars = id.chars();
    id.len() <= 40
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// The source kind of a provider's accounts.
#[must_use]
pub fn source_kind_of(provider: &str) -> String {
    format!("account.{provider}")
}

/// Why a provider was not registered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegisterError {
    /// Its id, source kind, fields or kinds are malformed.
    #[error("account provider `{id}` is malformed: {why}")]
    Malformed {
        /// The id it gave.
        id: String,
        /// What is wrong.
        why: &'static str,
    },
    /// Another provider holds the id.
    #[error("account provider `{0}` is registered twice")]
    Taken(String),
}

/// Checks a provider's shape: id, source kind, methods and their fields, kinds.
fn check(provider: &dyn AccountProvider) -> Result<(), &'static str> {
    if !valid_provider_id(provider.id()) {
        return Err("the id is not lower-case letters, digits and `_` (at most 40)");
    }
    if provider.source_kind() != source_kind_of(provider.id()) {
        return Err("the source kind is not `account.<id>`");
    }
    let methods = provider.connect_methods();
    if methods.is_empty() {
        return Err("it offers no connect method");
    }
    for method in &methods {
        if method.fields.is_empty() {
            return Err("a connect method asks for no field");
        }
        for field in method.fields {
            if !valid_provider_id(field.name) {
                return Err("a field name is not lower-case letters, digits and `_`");
            }
        }
    }
    if provider
        .capabilities()
        .iter()
        .any(|kind| !ever_one_discovery_api::kinds::valid_kind(kind))
    {
        return Err("a capability is not an item kind id");
    }
    Ok(())
}

/// A bounded one-time listing for providers without a verifiable durable identity.
/// A preview has no connection ID, discovery source, renewal or adoption capability.
#[async_trait]
pub trait InventoryPreview: Send + Sync {
    /// Stable plugin identifier shown separately from persistent providers.
    fn id(&self) -> &'static str;
    /// Human-readable provider name.
    fn title(&self) -> &'static str;
    /// List at most 500 servers. Refuse incomplete results and drop all temporary
    /// credential and inventory state when the call ends.
    async fn preview(
        &self,
        credential: &Credential,
        deadline: Instant,
    ) -> Result<Vec<ProviderObject>, AccountError>;
}

/// Separate from [`AccountProviders`] so a preview can never be used to connect,
/// schedule a scan, lend a credential or adopt a machine.
#[derive(Clone, Default)]
pub struct InventoryPreviews {
    inner: Arc<RwLock<BTreeMap<&'static str, Arc<dyn InventoryPreview>>>>,
}

impl InventoryPreviews {
    /// Register a provider for one-time previews.
    ///
    /// # Errors
    /// Refuses malformed and duplicate provider IDs.
    pub fn register(&self, preview: Arc<dyn InventoryPreview>) -> Result<(), RegisterError> {
        let id = preview.id();
        if !valid_provider_id(id) || preview.title().trim().is_empty() {
            return Err(RegisterError::Malformed {
                id: id.to_owned(),
                why: "a preview needs a valid id and a title",
            });
        }
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if map.contains_key(id) {
            return Err(RegisterError::Taken(id.to_owned()));
        }
        map.insert(id, preview);
        Ok(())
    }

    /// Look up the selected preview without holding the registry lock across I/O.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn InventoryPreview>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// Installed previews in stable provider order.
    #[must_use]
    pub fn all(&self) -> Vec<Arc<dyn InventoryPreview>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }
}

/// The slot account providers register into. Cloning shares the same registry.
#[derive(Clone, Default)]
pub struct AccountProviders {
    inner: Arc<RwLock<BTreeMap<&'static str, Arc<dyn AccountProvider>>>>,
}

impl fmt::Debug for AccountProviders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.ids()).finish()
    }
}

impl AccountProviders {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `provider`. The first provider of an id stays.
    ///
    /// # Errors
    /// [`RegisterError::Malformed`] (a hyphen or upper case in the id, a source kind that is not
    /// `account.<id>`, no method, a malformed field or kind); [`RegisterError::Taken`].
    pub fn register(&self, provider: Arc<dyn AccountProvider>) -> Result<(), RegisterError> {
        let id = provider.id();
        check(provider.as_ref()).map_err(|why| RegisterError::Malformed {
            id: id.to_owned(),
            why,
        })?;
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if map.contains_key(id) {
            return Err(RegisterError::Taken(id.to_owned()));
        }
        map.insert(id, provider);
        Ok(())
    }

    /// The provider `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn AccountProvider>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// Every provider, sorted by id.
    #[must_use]
    pub fn all(&self) -> Vec<Arc<dyn AccountProvider>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// The registered ids, sorted.
    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::{
        AccountCx, AccountError, AccountProvider, AccountProviders, ConnectMethod, Credential,
        Described, Family, Field, ListPage, Method, RateBudget, RegisterError, Verified,
        valid_provider_id,
    };

    const TOKEN: &[Field] = &[Field {
        name: "token",
        label: "Token",
        secret: true,
        multiline: false,
        help: "",
    }];

    struct Named(&'static str, &'static str);

    #[async_trait]
    impl AccountProvider for Named {
        fn id(&self) -> &'static str {
            self.0
        }
        fn source_kind(&self) -> &'static str {
            self.1
        }
        fn title(&self) -> &'static str {
            "Named"
        }
        fn family(&self) -> Family {
            Family::Cloud
        }
        fn connect_methods(&self) -> Vec<ConnectMethod> {
            vec![ConnectMethod {
                method: Method::Token,
                fields: TOKEN,
                scopes: "read",
            }]
        }
        fn capabilities(&self) -> Vec<&'static str> {
            vec!["cloud.server"]
        }
        fn rate_budget(&self) -> RateBudget {
            RateBudget {
                per_hour: 100,
                burst: 5,
            }
        }
        async fn verify(&self, _cx: &AccountCx<'_>) -> Result<Verified, AccountError> {
            Ok(Verified::default())
        }
        async fn list(
            &self,
            _cx: &AccountCx<'_>,
            _kind: &str,
            _page: Option<&str>,
        ) -> Result<ListPage, AccountError> {
            Ok(ListPage::default())
        }
        async fn describe(
            &self,
            _cx: &AccountCx<'_>,
            _kind: &str,
            _native_id: &str,
            _values: bool,
        ) -> Result<Described, AccountError> {
            Err(AccountError::NotFound)
        }
    }

    #[test]
    fn a_provider_id_with_a_hyphen_or_upper_case_is_refused() {
        let providers = AccountProviders::new();
        for (id, kind) in [
            ("frontend-cloud", "account.frontend-cloud"),
            ("Upper", "account.Upper"),
            ("", "account."),
            ("1st", "account.1st"),
        ] {
            assert!(
                matches!(
                    providers.register(Arc::new(Named(id, kind))),
                    Err(RegisterError::Malformed { .. })
                ),
                "{id}"
            );
        }
        // A source kind that is not `account.<id>` is refused too.
        assert!(
            providers
                .register(Arc::new(Named("fake", "account.other")))
                .is_err()
        );
        // Control: a well-formed provider registers, once.
        assert_eq!(
            providers.register(Arc::new(Named("app_platform", "account.app_platform"))),
            Ok(())
        );
        assert_eq!(
            providers.register(Arc::new(Named("app_platform", "account.app_platform"))),
            Err(RegisterError::Taken("app_platform".into()))
        );
        assert_eq!(providers.ids(), vec!["app_platform"]);
        assert!(providers.clone().get("app_platform").is_some());
        assert!(valid_provider_id("digitalocean") && !valid_provider_id("a.b"));
    }

    #[test]
    fn a_credential_prints_its_field_names_and_never_a_value() {
        let credential = Credential::new()
            .with("token", "SENTINEL-H60-token-value")
            .with("private_key", "SENTINEL-H60-key-value");
        let printed = format!("{credential:?}");
        assert!(!printed.contains("SENTINEL"), "{printed}");
        // Control: the field names are there.
        assert!(
            printed.contains("token") && printed.contains("private_key"),
            "{printed}"
        );
        let pretty = format!("{credential:#?}");
        assert!(!pretty.contains("SENTINEL"), "{pretty}");
        assert_eq!(credential.names(), vec!["private_key", "token"]);
        // A provider's message that echoes a value is cleaned before it is stored.
        assert_eq!(
            credential.redact("bad token SENTINEL-H60-token-value given"),
            "bad token <redacted> given"
        );
        assert_eq!(credential.redact("nothing here"), "nothing here");
    }

    #[test]
    fn account_identity_is_pinned_outside_credential_fields() {
        let mut credential = Credential::new().with("token", "fixture");
        credential.bind_external_id("");
        assert_eq!(credential.external_id(), None);
        credential.bind_external_id("account-one");
        credential.bind_external_id("account-two");
        assert_eq!(credential.clone().external_id(), Some("account-one"));
        assert!(!format!("{credential:?}").contains("account-one"));
        assert_eq!(credential.names(), vec!["token"]);
        assert_eq!(credential.fields().count(), 1);
        assert_eq!(credential.len(), 1);
        assert!(credential.get("external_id").is_none());
    }

    #[test]
    fn methods_and_errors_have_stable_names() {
        for method in [
            Method::Token,
            Method::KeyPair,
            Method::ServiceAccount,
            Method::Oauth,
        ] {
            assert_eq!(Method::parse(method.as_str()), Some(method));
            assert_eq!(
                serde_json::to_value(method).unwrap(),
                serde_json::json!(method.as_str())
            );
        }
        assert_eq!(Method::parse("password"), None);
        assert_eq!(Family::Platform.as_str(), "platform");
        assert_eq!(
            AccountError::RateLimited { retry_after: None }.code(),
            "rate_limited"
        );
        assert_eq!(
            AccountError::Forbidden {
                kind: "cloud.bucket".into()
            }
            .to_string(),
            "the credential may not read cloud.bucket"
        );
    }
}
