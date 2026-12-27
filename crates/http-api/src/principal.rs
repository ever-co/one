//! "Who is asking" — extractors over the principal the root's auth layer resolved.
//!
//! The auth layer (identity tier) runs before every route and inserts a
//! [`ever_one_core::Principal`] into the request extensions — `Anonymous` when no credential was
//! presented. Plugins never parse cookies or keys themselves; they take one of these extractors.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use ever_one_core::{AccountId, Principal};

use crate::error::ApiError;

/// The principal behind the request, possibly anonymous.
#[derive(Debug, Clone)]
pub struct CurrentPrincipal(pub Principal);

impl<S: Send + Sync> FromRequestParts<S> for CurrentPrincipal {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(Ok(Self(
            parts
                .extensions
                .get::<Principal>()
                .cloned()
                .unwrap_or(Principal::Anonymous),
        )))
    }
}

/// A principal that answers to an account; rejects anonymous and system requests with 401.
#[derive(Debug, Clone)]
pub struct SignedIn {
    /// The full principal (browser session, API key or assistant).
    pub principal: Principal,
    /// The account that answers for the request.
    pub account: AccountId,
}

impl<S: Send + Sync> FromRequestParts<S> for SignedIn {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let CurrentPrincipal(principal) =
            CurrentPrincipal::from_request_parts(parts, state).await?;
        let account = principal.account().ok_or_else(ApiError::unauthenticated)?;
        Ok(Self { principal, account })
    }
}

#[cfg(test)]
mod tests {
    use axum::extract::FromRequestParts;
    use axum::http::Request;
    use ever_one_core::{AccountId, Principal, SessionId};

    use super::{CurrentPrincipal, SignedIn};

    fn parts(principal: Option<Principal>) -> axum::http::request::Parts {
        let mut request = Request::new(());
        if let Some(principal) = principal {
            request.extensions_mut().insert(principal);
        }
        request.into_parts().0
    }

    #[tokio::test]
    async fn no_principal_means_anonymous() {
        let CurrentPrincipal(principal) =
            CurrentPrincipal::from_request_parts(&mut parts(None), &())
                .await
                .expect("never rejects");
        assert_eq!(principal, Principal::Anonymous);
    }

    #[tokio::test]
    async fn signed_in_rejects_anonymous_and_accepts_an_account() {
        assert!(
            SignedIn::from_request_parts(&mut parts(None), &())
                .await
                .is_err()
        );
        let account = AccountId::new();
        let signed_in = SignedIn::from_request_parts(
            &mut parts(Some(Principal::Account {
                account,
                session: SessionId::new(),
            })),
            &(),
        )
        .await
        .expect("an account is signed in");
        assert_eq!(signed_in.account, account);
    }
}
