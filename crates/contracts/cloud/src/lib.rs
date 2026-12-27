//! `ever-one-cloud-api` — cloud providers that create servers (spec 004 §1; plan risk "one provider
//! integration per cloud"; rules R120, R123).
//!
//! `compute` creates **managed** servers with the installation's own cloud account
//! ([`Credentials::Platform`]) and servers in a team's **connected cloud** with the team's token
//! ([`Credentials::Token`]). Either way the new server boots the runner agent, which connects back
//! with a server token, exactly as a hand-installed BYO server does. `cloud-digitalocean` is the
//! first provider; each other cloud is its own plugin.
//!
//! A provider may also have the optional [`inventory::CloudInventory`] capability (spec 081):
//! read-only listing of what a connected account already holds ([`CloudProvider::inventory`]).

pub mod inventory;

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::OneError;
use serde::{Deserialize, Serialize};

/// A server size from a provider's catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    /// The platform's key (`micro`, `small`, `medium`, `large`, `xl`, `xxl`).
    pub key: String,
    /// The display name.
    pub name: String,
    /// Thousandths of a vCPU (250 = a quarter).
    pub millicpu: u32,
    /// Memory in MiB.
    pub memory_mib: u32,
    /// What the provider charges per month, in cents (the metering weight, R123).
    pub monthly_minor: i64,
    /// The provider's own slug.
    pub slug: String,
}

/// A region.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Region {
    /// The provider's slug (`fra1`).
    pub key: String,
    /// The display name.
    pub name: String,
}

/// Whose account a server is created in.
#[derive(Clone, PartialEq, Eq)]
pub enum Credentials {
    /// The installation's own account (managed servers, metered as node minutes).
    Platform,
    /// A team's connected cloud (BYO, metered as BYO server minutes).
    Token(String),
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Platform => f.write_str("Platform"),
            Self::Token(_) => f.write_str("Token(<redacted>)"),
        }
    }
}

/// What to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRequest {
    /// A DNS-safe name.
    pub name: String,
    /// A [`Size::key`].
    pub size: String,
    /// A [`Region::key`].
    pub region: String,
    /// Cloud-init user data (installs and starts the runner agent).
    pub user_data: String,
    /// Tags (the platform tags every server it creates).
    pub tags: Vec<String>,
}

/// A server as the provider reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CloudServer {
    /// The provider's id.
    pub id: String,
    /// The provider's status (`new`, `active`, `off`, `archive`).
    pub status: String,
    /// The public IPv4 address, once assigned.
    pub ipv4: Option<String>,
}

/// A cloud provider.
#[async_trait]
pub trait CloudProvider: Send + Sync {
    /// Stable id (`digitalocean`).
    fn id(&self) -> &str;

    /// The display name.
    fn name(&self) -> &str;

    /// Whether the installation has its own account here (managed servers are offered).
    fn has_platform_account(&self) -> bool;

    /// The size catalogue.
    fn sizes(&self) -> Vec<Size>;

    /// The regions.
    fn regions(&self) -> Vec<Region>;

    /// Checks that `credentials` work (connecting a cloud).
    ///
    /// # Errors
    /// [`OneError::Invalid`] for credentials the provider refuses; upstream failures.
    async fn verify(&self, credentials: &Credentials) -> Result<(), OneError>;

    /// Creates a server.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for an unknown size or region; [`OneError::NotConfigured`] for
    /// platform credentials the installation does not have; upstream failures.
    async fn create(
        &self,
        credentials: &Credentials,
        request: &ServerRequest,
    ) -> Result<CloudServer, OneError>;

    /// A server's current state, `None` once it is gone.
    ///
    /// # Errors
    /// Upstream failures.
    async fn get(
        &self,
        credentials: &Credentials,
        id: &str,
    ) -> Result<Option<CloudServer>, OneError>;

    /// Deletes a server (idempotent).
    ///
    /// # Errors
    /// Upstream failures.
    async fn delete(&self, credentials: &Credentials, id: &str) -> Result<(), OneError>;

    /// The optional `inventory` capability (spec 081 decision 6): read-only listing of what a
    /// connected account holds. `None` by default; a provider that has it is also an account
    /// provider (through `ever-one-account-api`'s `CloudAccount`).
    fn inventory(&self) -> Option<&dyn inventory::CloudInventory> {
        None
    }
}

/// The registry of configured cloud providers.
#[derive(Clone, Default)]
pub struct Clouds {
    inner: Arc<RwLock<Vec<Arc<dyn CloudProvider>>>>,
}

impl std::fmt::Debug for Clouds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Clouds").finish_non_exhaustive()
    }
}

impl Clouds {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a provider (replacing one with the same id).
    pub fn register(&self, provider: Arc<dyn CloudProvider>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|p| p.id() != provider.id());
        list.push(provider);
    }

    /// A provider by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn CloudProvider>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|p| p.id() == id)
            .cloned()
    }

    /// Every provider, in registration order.
    #[must_use]
    pub fn all(&self) -> Vec<Arc<dyn CloudProvider>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::Credentials;

    #[test]
    fn tokens_never_print() {
        assert_eq!(
            format!("{:?}", Credentials::Token("dop_v1_secret".into())),
            "Token(<redacted>)"
        );
    }
}
