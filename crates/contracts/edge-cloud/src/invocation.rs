//! Independent, scoped lookup of one signed service binding check.
use async_trait::async_trait;
use ever_one_account_api::Credential;
use ever_one_core::Principal;

use crate::{ProviderError, UploadPlan};

/// Correlation data issued by the trusted gateway. No caller-supplied query,
/// response body, identity headers or expected version is accepted.
pub struct Invocation {
    /// Fresh, signed, 128-bit probe id in base64url.
    pub id: String,
    /// Deployment named by the signed order.
    pub deployment: String,
    /// Staged requests require a zero-percent candidate.
    pub staged: bool,
    /// Order creation time in Unix seconds.
    pub issued_at: i64,
    /// Private host approved for this route.
    pub host: String,
    /// Reviewed health path. No query string.
    pub path: String,
    /// Status observed by the gateway.
    pub status: u16,
}

/// Read a single private operation from provider-owned records.
#[async_trait]
pub trait InvocationSource: Send + Sync {
    /// No row yet is distinct from a contradictory or ambiguous result.
    /// A positive observation requires the provider's direct public and
    /// version addresses to have both refused independent outside checks.
    async fn observed_version(
        &self,
        principal: &Principal,
        plan: &UploadPlan,
        invocation: &Invocation,
    ) -> Result<Option<String>, ProviderError>;
}

/// Only the checked installation may supply a credential. The query has no
/// candidate version field, so it cannot hide a request served by the baseline.
pub struct InvocationRequest<'a> {
    pub(crate) plan: &'a UploadPlan,
    pub(crate) invocation: &'a Invocation,
    pub(crate) credential: &'a Credential,
}

impl InvocationRequest<'_> {
    /// Connected cloud account.
    #[must_use]
    pub const fn account(&self) -> &str {
        self.plan.account.as_str()
    }
    /// Immutable approval, including the previous release and gateway.
    #[must_use]
    pub const fn plan(&self) -> &UploadPlan {
        self.plan
    }
    /// Physical script in the approved installation.
    #[must_use]
    pub const fn script(&self) -> &str {
        self.plan.script.as_str()
    }
    /// One approved order and route.
    #[must_use]
    pub const fn invocation(&self) -> &Invocation {
        self.invocation
    }
    /// Borrowed for this observation only.
    #[must_use]
    pub const fn credential(&self) -> &Credential {
        self.credential
    }
}
