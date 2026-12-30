//! Provider contracts and cloud account sessions (spec 087).
//!
//! A session is scoped to one immutable plan. Only the installed provider gets the
//! operation's borrowed credential. The target receives no token or network client.
//! Traffic changes need a separate approval and a trusted private probe.

mod invocation;
mod ledger;
mod session;

use std::collections::BTreeMap;

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use serde::Serialize;
use sha2::{Digest, Sha256};

pub use invocation::{Invocation, InvocationRequest, InvocationSource};
pub use ledger::{
    AccountLedger, CustomerLedger, LedgerAccount, LedgerCall, LedgerRequest, LedgerStatement,
    Reading,
};
pub use session::{
    Call, EdgeControl, EdgeSession, EdgeUse, Fence, Operation, Phase, TIMEOUT, TrafficRecovery,
};

/// Explicit storage region chosen at setup (decision 19). Absence cannot be
/// interpreted as consent to unrestricted placement.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Region {
    /// European Union.
    Eu,
    /// United States.
    Us,
    /// No jurisdiction constraint.
    None,
}

/// The approved private rollout. Omission explicitly limits a plan to upload.
#[derive(Clone, Debug, Serialize)]
pub struct PrivateRollout {
    /// Release record to write to the account ledger after live verification.
    pub release_id: String,
    /// Expected previous release record, distinct from the retained package digest.
    pub previous_release: String,
    /// Digest of the enforcing gateway enrollment, policy and reviewed paths.
    pub gateway_pin: String,
    /// The reviewed private gateway route. No external URL can be supplied.
    pub route: String,
}

/// A deployment read back from the provider. This alone is not proof of health.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deployment {
    /// New deployment id.
    pub id: String,
    /// Newly uploaded version, identical in both steps.
    pub version: String,
}

/// One change to an already owned app. The approval service stores the hash of
/// this complete structure. The fields come from the ledger and refreshed report,
/// never from arbitrary settings in an app package.
#[derive(Clone, Debug, Serialize)]
pub struct UploadPlan {
    /// Scope of this operation, checked against the acting principal.
    pub workspace: WorkspaceId,
    /// Connected account in this workspace.
    pub connection: String,
    /// Provider id.
    pub provider: String,
    /// Account id as verified by the provider.
    pub account: String,
    /// Target installation.
    pub target: String,
    /// Region recorded by the installation, never an app override.
    pub region: Region,
    /// App instance in that installation.
    pub resource: String,
    /// Environment of the instance.
    pub environment: String,
    /// Physical name of the owned script.
    pub script: String,
    /// Physical name of the installed private router.
    pub gateway: String,
    /// Name of the gateway's private binding to this app.
    pub binding: String,
    /// Gateway release pinned in the account ledger.
    pub gateway_version: String,
    /// Current app deployment, which must continue to serve unchanged.
    pub deployment: String,
    /// Only serving version, checked against the current deployment.
    pub version: String,
    /// Retained rollback package, never an old cloud version to reactivate.
    pub rollback: String,
    /// Ledger version at approval.
    pub ledger: u64,
    /// Hash of the owned settings last read from the provider.
    pub settings: String,
    /// Hash of the verified release record, including publisher and provenance.
    pub release: String,
    /// SHA-256 digest of the independently trusted publisher's public DER.
    pub publisher: String,
    /// Hash of the checked report, including rights, limits and private path.
    pub report: String,
    /// Hash of the original S1 document bytes.
    pub document: String,
    /// Signed S6 manifest digest checked by the release verifier.
    pub package: String,
    /// Effective maximum number of assets in the report.
    pub max_assets: u32,
    /// Effective maximum bytes of one file.
    pub max_asset_bytes: u64,
    /// Effective maximum module bytes, before compression.
    pub max_code_bytes: u64,
    /// When the plan was created, Unix seconds from the ledger.
    pub created: i64,
    /// Required for an update with traffic. Old upload approvals remain upload-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollout: Option<PrivateRollout>,
}

impl UploadPlan {
    /// The approval hash and idempotency key for this operation.
    ///
    /// # Errors
    /// Refuses a plan with no complete baseline or malformed digest.
    pub fn hash(&self) -> Result<String, ProviderError> {
        let baseline = [
            &self.account,
            &self.connection,
            &self.environment,
            &self.resource,
            &self.target,
            &self.provider,
            &self.script,
            &self.gateway,
            &self.binding,
            &self.gateway_version,
            &self.deployment,
            &self.version,
        ];
        if baseline.iter().any(|id| id.is_empty() || id.len() > 255)
            || self.script == self.gateway
            || self.ledger == 0
            || [
                &self.document,
                &self.package,
                &self.report,
                &self.rollback,
                &self.settings,
                &self.release,
                &self.publisher,
            ]
            .iter()
            .any(|d| {
                !d.strip_prefix("sha256:").is_some_and(|s| {
                    s.len() == 64
                        && s.bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                })
            })
        {
            return Err(ProviderError::Refused("invalid upload baseline"));
        }
        let domain = if let Some(r) = &self.rollout {
            if r.gateway_pin.strip_prefix("sha256:").is_none_or(|d| {
                d.len() != 64
                    || !d
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            }) || r.release_id == r.previous_release
                || [&r.route, &r.release_id, &r.previous_release]
                    .iter()
                    .any(|id| {
                        id.is_empty()
                            || id.len() > 255
                            || !id.bytes().all(|c| {
                                c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.')
                            })
                    })
            {
                return Err(ProviderError::Refused("invalid private rollout"));
            }
            "edge-cloud.private-rollout.v2"
        } else {
            "edge-cloud.upload.v1"
        };
        let bytes = serde_json::to_vec(&(domain, self))
            .map_err(|_| ProviderError::Refused("cannot encode upload plan"))?;
        Ok(format!("sha256:{}", hex::encode(Sha256::digest(bytes))))
    }
}

/// The encoded S6 parts, borrowed for this operation. Providers re-open the
/// manifest by the digest in the authorized plan. No package is executable here.
#[derive(Clone, Copy)]
pub struct Package<'a> {
    /// Raw S6 manifest.
    pub manifest: &'a [u8],
    /// Blobs keyed by their content digest.
    pub blobs: &'a BTreeMap<String, Vec<u8>>,
}

/// Receipt for a version without traffic. It cannot authorize activation.
#[derive(Debug, PartialEq, Eq)]
pub struct Uploaded {
    /// Provider version id observed after upload.
    pub version: String,
}

/// A provider refusal. No variant carries a response body or transport error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ProviderError {
    /// Reconnect the account.
    #[error("unauthorized")]
    Unauthorized,
    /// Check the right required by this operation.
    #[error("missing_right: {0}")]
    MissingRight(&'static str),
    /// The account is blocked through this Unix timestamp.
    #[error("rate_limited until {0}")]
    RateLimited(i64),
    /// Provider subscription must change.
    #[error("plan_needed")]
    PlanNeeded,
    /// A reported or enforced provider limit.
    #[error("quota: {0}")]
    Quota(&'static str),
    /// Stale authorization, lost lease or change made elsewhere.
    #[error("conflict: {0}")]
    Conflict(&'static str),
    /// A prerequisite is absent.
    #[error("not_found")]
    NotFound,
    /// A request cannot be made as specified.
    #[error("refused: {0}")]
    Refused(&'static str),
    /// A temporary error, including a lost response. Reconcile before retry.
    #[error("unavailable")]
    Unavailable,
    /// This operation is outside the provider's capabilities.
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
}

/// The first group of provider verbs (spec 087 §3.4). Traffic changes are a
/// separate operation. An implementation may never publish as part of upload.
#[async_trait]
pub trait EdgeCloudProvider: Send + Sync {
    /// Stable account provider id.
    fn id(&self) -> &'static str;

    /// Read or fence the installation's account ledger once.
    /// No response or an ambiguous write must leave the lease unconfirmed.
    async fn query_ledger(
        &self,
        _request: &LedgerRequest<'_>,
    ) -> Result<Option<Reading>, ProviderError> {
        Err(ProviderError::Unsupported("account ledger"))
    }

    /// Look up the platform's invocation of the signed binding check. Never
    /// derive this version from a requested override or an App response.
    async fn invocation_version(
        &self,
        _request: &InvocationRequest<'_>,
    ) -> Result<Option<String>, ProviderError> {
        Err(ProviderError::Unsupported("runtime version evidence"))
    }

    /// Validate the bundle, owned deployment and private path without a write.
    async fn preflight(&self, call: &Call<'_>, package: Package<'_>) -> Result<(), ProviderError>;

    /// Read the current deployment of this plan. A recovery read must prove
    /// the provider's recorded operation key and exact traffic percentages.
    async fn observe_traffic(
        &self,
        _call: &Call<'_>,
        _operation: Operation,
        _version: &str,
    ) -> Result<Deployment, ProviderError> {
        Err(ProviderError::Unsupported("traffic read-back"))
    }

    /// Hold a new version at zero percent alongside the reviewed baseline.
    async fn stage(&self, _call: &Call<'_>, _version: &str) -> Result<Deployment, ProviderError> {
        Err(ProviderError::Unsupported("staging"))
    }

    /// Switch only a tested stage to full traffic, with independent read-back.
    async fn activate(
        &self,
        _call: &Call<'_>,
        _stage: &Deployment,
    ) -> Result<Deployment, ProviderError> {
        Err(ProviderError::Unsupported("activation"))
    }

    /// Recheck the plan, upload and verify an inactive version. Fail on any
    /// difference from the approved deployment or private binding.
    async fn code_upload(
        &self,
        call: &Call<'_>,
        package: Package<'_>,
    ) -> Result<Uploaded, ProviderError>;
}
