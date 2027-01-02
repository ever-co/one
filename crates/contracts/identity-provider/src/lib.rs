//! `ever-one-identity-provider-api` — the contract every sign-in provider implements.
//!
//! GitHub, Google, LinkedIn, Facebook, Ever ID (ZITADEL at `auth.ever.co`) and generic OIDC
//! (Rauthy at `auth.ever.co` as a preset) are each a plugin implementing [`IdentityProvider`].
//! At `init` a configured provider registers itself into the shared [`IdentityProviders`]
//! registry (a resource the composition root provides, with the operator's offer list); the
//! `identity` plugin lists and uses whatever is registered. Neither side names the other — that
//! is what keeps providers swappable and optional.

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::OneError;
use serde::Serialize;

/// What a provider proved about the person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalIdentity {
    /// The provider id (`github`, `google`, …).
    pub provider: String,
    /// The provider's stable subject id.
    pub subject: String,
    /// The email, if the provider shared one.
    pub email: Option<String>,
    /// Whether the provider vouches the email is verified. Only verified emails link accounts.
    pub email_verified: bool,
    /// Whether that vouching is a stated claim (`email_verified`, GitHub's `verified`), so the
    /// address may sign the person in, or start their account. `false` when it is only implied by
    /// the provider's documentation (Facebook): the address does neither, so no one can claim an
    /// address before its owner signs up. The person signs in by email link, then connects the
    /// provider from settings (security walkthrough S3).
    pub email_claimed: bool,
    /// Display name.
    pub name: Option<String>,
    /// Username / handle (GitHub login).
    pub username: Option<String>,
    /// Avatar URL.
    pub avatar_url: Option<String>,
    /// Provider-specific extra claims the platform may use (thin, request-scoped; never stored).
    #[serde(skip)]
    pub claims: serde_json::Value,
}

/// A sign-in provider.
#[async_trait]
pub trait IdentityProvider: Send + Sync {
    /// Stable id, used in URLs (`/v1/auth/oauth/{id}/start`).
    fn id(&self) -> &str;

    /// The button label ("Continue with GitHub").
    fn label(&self) -> &str;

    /// The authorization URL to send the browser to.
    fn authorize_url(&self, state: &str, pkce_challenge: &str, redirect_uri: &str) -> String;

    /// Exchanges the callback code for the person's identity.
    ///
    /// # Errors
    /// [`OneError::Upstream`] when the provider fails; [`OneError::Invalid`] for a bad code.
    async fn exchange(
        &self,
        code: &str,
        pkce_verifier: &str,
        redirect_uri: &str,
    ) -> Result<ExternalIdentity, OneError>;
}

/// The shared registry of configured providers.
///
/// Every configured provider is offered, in registration order, unless the operator lists the
/// ones to offer ([`offer_only`](Self::offer_only), `ONE_LOGIN_PROVIDERS`): then a provider the
/// list leaves out stays dormant (it does not register: no button, no sign-in), and the buttons
/// follow the list's order.
#[derive(Clone, Default)]
pub struct IdentityProviders {
    inner: Arc<RwLock<Vec<Arc<dyn IdentityProvider>>>>,
    offered: Arc<RwLock<Option<Vec<String>>>>,
}

impl std::fmt::Debug for IdentityProviders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityProviders")
            .field("ids", &self.ids())
            .field("offered", &self.offered())
            .finish()
    }
}

/// Parses an offer list (`ONE_LOGIN_PROVIDERS`): provider ids separated by commas, in the order
/// their buttons appear (`ever-id,rauthy`). Spaces around an id and empty entries are ignored, and a
/// repeated id counts once. `None` when the value lists nothing (unset or blank): every configured
/// provider is offered, as before the switch existed.
#[must_use]
pub fn parse_offer(value: &str) -> Option<Vec<String>> {
    let mut ids: Vec<String> = Vec::new();
    for id in value.split(',').map(str::trim).filter(|id| !id.is_empty()) {
        if !ids.iter().any(|seen| seen == id) {
            ids.push(id.to_owned());
        }
    }
    (!ids.is_empty()).then_some(ids)
}

impl IdentityProviders {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Offers only `ids`, in that order (the composition root, from `ONE_LOGIN_PROVIDERS`, before
    /// any provider registers). A provider already registered that the list leaves out is dropped.
    pub fn offer_only(&self, ids: Vec<String>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|p| ids.iter().any(|id| id == p.id()));
        *self.offered.write().unwrap_or_else(PoisonError::into_inner) = Some(ids);
    }

    /// The operator's offer list, if any.
    #[must_use]
    pub fn offered(&self) -> Option<Vec<String>> {
        self.offered
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether a provider with this id may register: no offer list, or the list names it.
    #[must_use]
    pub fn offers(&self, id: &str) -> bool {
        self.offered
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_none_or(|ids| ids.iter().any(|offered| offered == id))
    }

    /// The listed ids no provider registered: a provider without credentials, a misspelt id, or
    /// a plugin this build leaves out. Empty without an offer list.
    #[must_use]
    pub fn unregistered_offers(&self) -> Vec<String> {
        let registered = self.ids();
        self.offered()
            .unwrap_or_default()
            .into_iter()
            .filter(|id| !registered.contains(id))
            .collect()
    }

    /// Adds a provider (replacing one with the same id). A provider the offer list leaves out is
    /// not added: check [`offers`](Self::offers) first to say so.
    pub fn register(&self, provider: Arc<dyn IdentityProvider>) {
        if !self.offers(provider.id()) {
            return;
        }
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|p| p.id() != provider.id());
        list.push(provider);
    }

    /// A provider by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn IdentityProvider>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|p| p.id() == id)
            .cloned()
    }

    /// `(id, label)` of every registered provider: in the offer list's order when there is one,
    /// in registration order otherwise.
    #[must_use]
    pub fn list(&self) -> Vec<(String, String)> {
        let mut list: Vec<(String, String)> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|p| (p.id().to_owned(), p.label().to_owned()))
            .collect();
        if let Some(order) = self.offered() {
            // Stable: every registered id is listed (unlisted ones never register).
            list.sort_by_key(|(id, _)| order.iter().position(|o| o == id).unwrap_or(usize::MAX));
        }
        list
    }

    fn ids(&self) -> Vec<String> {
        self.list().into_iter().map(|(id, _)| id).collect()
    }
}

/// The service id provider plugins declare in `provides()`.
pub const SERVICE: &str = "identity-provider";

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::OneError;

    use super::{ExternalIdentity, IdentityProvider, IdentityProviders, parse_offer};

    struct Stub(&'static str);

    #[async_trait]
    impl IdentityProvider for Stub {
        fn id(&self) -> &str {
            self.0
        }

        fn label(&self) -> &str {
            self.0
        }

        fn authorize_url(&self, _state: &str, _challenge: &str, _redirect_uri: &str) -> String {
            String::new()
        }

        async fn exchange(
            &self,
            _code: &str,
            _verifier: &str,
            _redirect_uri: &str,
        ) -> Result<ExternalIdentity, OneError> {
            Err(OneError::invalid("a stub"))
        }
    }

    fn ids(registry: &IdentityProviders) -> Vec<String> {
        registry.list().into_iter().map(|(id, _)| id).collect()
    }

    #[test]
    fn an_offer_list_parses_in_order() {
        assert_eq!(
            parse_offer("ever-id,rauthy"),
            Some(vec!["ever-id".to_owned(), "rauthy".to_owned()])
        );
        assert_eq!(
            parse_offer(" rauthy , ,ever-id,rauthy,"),
            Some(vec!["rauthy".to_owned(), "ever-id".to_owned()]),
            "spaces and empty entries ignored, a repeat counts once"
        );
        assert_eq!(parse_offer("ever-id"), Some(vec!["ever-id".to_owned()]));
        assert_eq!(parse_offer(""), None, "blank = every configured provider");
        assert_eq!(parse_offer(" , "), None);
    }

    #[test]
    fn without_an_offer_list_every_provider_is_offered_in_registration_order() {
        let registry = IdentityProviders::new();
        for id in ["github", "ever-id", "rauthy"] {
            assert!(registry.offers(id));
            registry.register(Arc::new(Stub(id)));
        }
        assert_eq!(ids(&registry), ["github", "ever-id", "rauthy"]);
        assert!(registry.offered().is_none());
        assert_eq!(registry.unregistered_offers(), Vec::<String>::new());
    }

    #[test]
    fn an_offer_list_keeps_the_others_dormant_and_orders_the_buttons() {
        let registry = IdentityProviders::new();
        registry.offer_only(vec!["ever-id".into(), "rauthy".into()]);
        for id in ["rauthy", "github", "ever-id"] {
            registry.register(Arc::new(Stub(id)));
        }
        assert_eq!(ids(&registry), ["ever-id", "rauthy"], "the list's order");
        assert!(!registry.offers("github"));
        assert!(registry.get("github").is_none(), "not offered = no sign-in");
        assert!(registry.get("rauthy").is_some());
    }

    #[test]
    fn one_provider_only() {
        for (only, other) in [("ever-id", "rauthy"), ("rauthy", "ever-id")] {
            let registry = IdentityProviders::new();
            registry.offer_only(vec![only.into()]);
            registry.register(Arc::new(Stub("rauthy")));
            registry.register(Arc::new(Stub("ever-id")));
            assert_eq!(ids(&registry), [only]);
            assert!(registry.get(other).is_none());
        }
    }

    #[test]
    fn listed_ids_without_a_provider_are_reported() {
        let registry = IdentityProviders::new();
        registry.offer_only(vec!["ever-id".into(), "rauthy".into(), "ever_id".into()]);
        registry.register(Arc::new(Stub("rauthy")));
        assert_eq!(registry.unregistered_offers(), ["ever-id", "ever_id"]);
    }

    #[test]
    fn a_late_offer_list_drops_what_it_leaves_out() {
        let registry = IdentityProviders::new();
        registry.register(Arc::new(Stub("github")));
        registry.register(Arc::new(Stub("rauthy")));
        registry.offer_only(vec!["rauthy".into()]);
        assert_eq!(ids(&registry), ["rauthy"]);
    }
}
