//! What a connected cloud account holds (spec 081 decision 6, arriving early in the shape of spec
//! 048 / H27 decisions 3–4): the optional `inventory` capability of a [`crate::CloudProvider`].
//!
//! A provider that has it lists its servers and the other kinds **without One's labels**, read
//! only, so the same plugin and the same credential serve "create machines" (H27) and "see what is
//! there" (H60). [`CloudError`] is H27's typed error, used only by these methods until H27's
//! contract v2 adopts it for the rest.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Credentials;

/// A provider's typed failure (H27 decision 4).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CloudError {
    /// The request is malformed (the provider's message).
    #[error("invalid: {0}")]
    Invalid(String),
    /// The credential is refused.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    /// The credential may not do this.
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// The account is at a quota.
    #[error("quota exceeded: {resource} ({used} of {limit})")]
    QuotaExceeded {
        /// What is limited.
        resource: String,
        /// The limit.
        limit: u64,
        /// How much is used.
        used: u64,
    },
    /// The size is not available in the region now.
    #[error("{size} is out of stock in {region}")]
    OutOfStock {
        /// The size.
        size: String,
        /// The region.
        region: String,
    },
    /// The provider asks to slow down.
    #[error("rate limited")]
    RateLimited {
        /// How long it asks to wait, when it says.
        retry_after: Option<Duration>,
    },
    /// Something of that name exists.
    #[error("conflict: {0}")]
    Conflict(String),
    /// No such object.
    #[error("not found")]
    NotFound,
    /// A failure that may pass (a timeout, a 5xx answer).
    #[error("transient: {0}")]
    Transient(String),
    /// The provider does not implement this.
    #[error("unsupported: {0}")]
    Unsupported(String),
}

/// The account a credential belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudAccountInfo {
    /// The account's (or team's) id at the provider.
    pub id: String,
    /// Its name, as a person recognises it.
    pub name: String,
}

/// How one listed object relates to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudLink {
    /// The relation (`mounts`, `secured_by`, `routes_to`).
    pub rel: String,
    /// The other object's kind.
    pub kind: String,
    /// The other object's id at the provider.
    pub native_id: String,
}

/// One object of a cloud account (the fields of an account item).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloudObject {
    /// The item kind (`cloud.server`, `cloud.volume`, …, `dns.zone`).
    pub kind: String,
    /// Its id at the provider.
    pub native_id: String,
    /// Its name at the provider.
    pub name: String,
    /// `running`, `stopped`, `failed` or `unknown`.
    #[serde(default)]
    pub state: String,
    /// Configuration facts, never a secret (an adapter drops a database's connection fields).
    #[serde(default)]
    pub facts: BTreeMap<String, Value>,
    /// Its relations to other objects of the account.
    #[serde(default)]
    pub links: Vec<CloudLink>,
    /// The provider's tags, as text.
    #[serde(default)]
    pub tags: Vec<String>,
}

/// One page of a listing.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct InventoryPage {
    /// The objects of this page.
    pub objects: Vec<CloudObject>,
    /// The next page's token; `None` on the last page.
    #[serde(default)]
    pub next: Option<String>,
    /// How many calls to the provider the page took.
    #[serde(default)]
    pub calls: u32,
}

/// A provider's rate limit per account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryBudget {
    /// Calls per hour.
    pub per_hour: u32,
    /// Calls in a burst.
    pub burst: u32,
}

/// Lists what a cloud account holds. **Read-only**: list and get calls only.
#[async_trait]
pub trait CloudInventory: Send + Sync {
    /// The item kinds it lists.
    fn kinds(&self) -> Vec<&'static str>;

    /// Its rate limit per account.
    fn rate_budget(&self) -> InventoryBudget;

    /// The account `credentials` belong to (one cheap authenticated call).
    ///
    /// # Errors
    /// [`CloudError::Unauthorized`] for a refused credential; the others as they come.
    async fn whoami(&self, credentials: &Credentials) -> Result<CloudAccountInfo, CloudError>;

    /// One page of the objects of `kind`.
    ///
    /// # Errors
    /// [`CloudError::RateLimited`] with the provider's `Retry-After`, the others as they come.
    async fn list(
        &self,
        credentials: &Credentials,
        kind: &str,
        page: Option<&str>,
    ) -> Result<InventoryPage, CloudError>;

    /// One object, `None` when it is gone.
    ///
    /// # Errors
    /// As [`CloudInventory::list`].
    async fn describe(
        &self,
        credentials: &Credentials,
        kind: &str,
        native_id: &str,
    ) -> Result<Option<CloudObject>, CloudError>;
}
