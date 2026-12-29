//! Provider contracts and cloud account sessions (spec 087).
//!
//! A session is scoped to one immutable plan. Only the installed provider gets the
//! operation's borrowed credential. The target receives no token or network client.
//! This first group of verbs ends at an inactive version, before traffic and probes.

mod ledger;
mod session;

use std::collections::BTreeMap;

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use serde::Serialize;
use sha2::{Digest, Sha256};

pub use ledger::{CustomerLedger, LedgerCall, Reading};
pub use session::{Call, EdgeControl, EdgeSession, EdgeUse, Fence, Operation, Phase, TIMEOUT};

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
}

impl UploadPlan {
    /// Recheck the retained signed release against the entire approved identity.
    /// The publisher key must come from the workspace's current trust policy.
    ///
    /// # Errors
    /// Rejects any change in attachment, publisher, document or package.
    pub fn checked_package<'a>(
        &self,
        release: &'a ever_one_app_release::Authenticated,
    ) -> Result<Package<'a>, ProviderError> {
        if self.release != release.envelope_digest()
            || self.publisher != release.publisher_digest()
            || self.document != release.document_digest()
            || self.package != release.details().digest
        {
            return Err(ProviderError::Conflict("verified release changed"));
        }
        Ok(Package {
            manifest: release.manifest(),
            blobs: release.blobs(),
        })
    }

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
        let bytes = serde_json::to_vec(&("edge-cloud.upload.v1", self))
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

    /// Validate the bundle, owned deployment and private path without a write.
    async fn preflight(&self, call: &Call<'_>, package: Package<'_>) -> Result<(), ProviderError>;

    /// Recheck the plan, upload and verify an inactive version. Fail on any
    /// difference from the approved deployment or private binding.
    async fn code_upload(
        &self,
        call: &Call<'_>,
        package: Package<'_>,
    ) -> Result<Uploaded, ProviderError>;
}
