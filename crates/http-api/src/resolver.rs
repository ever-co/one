//! Turning a request's credentials into a principal.
//!
//! The root runs one [`PrincipalResolver`] before every route and stores the result in the request
//! extensions, where [`crate::CurrentPrincipal`] and [`crate::SignedIn`] find it. The identity
//! tier provides the real resolver (session cookie, API key); until it is wired, everyone is
//! [`ever_one_core::Principal::Anonymous`].

use async_trait::async_trait;
use axum::http::request::Parts;
use ever_one_core::Principal;

/// Resolves the principal behind a request.
#[async_trait]
pub trait PrincipalResolver: Send + Sync {
    /// The principal; `Anonymous` when no valid credential is present. Never fails — a broken
    /// credential is simply not a credential, and the route decides whether that is enough.
    async fn resolve(&self, parts: &Parts) -> Principal;

    /// The principal, or the answer for a credential that is recognised but refused (spec 044 /
    /// H23: a paused key is 401 `key_paused`, not an anonymous request). Defaults to
    /// [`PrincipalResolver::resolve`].
    ///
    /// # Errors
    /// The refusal, answered as it is.
    async fn resolve_or_refuse(&self, parts: &Parts) -> Result<Principal, crate::ApiError> {
        Ok(self.resolve(parts).await)
    }
}

/// Everyone is anonymous.
#[derive(Debug, Clone, Copy, Default)]
pub struct Anonymous;

#[async_trait]
impl PrincipalResolver for Anonymous {
    async fn resolve(&self, _parts: &Parts) -> Principal {
        Principal::Anonymous
    }
}
