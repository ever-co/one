//! Initial customer node installation (spec 088, decision 26). One owns the
//! durable program, the workspace key and the signed policy. The authenticated
//! node owns enrollment evidence, the first claim and all recovery material.
//! Running the same approved request again repairs the same installation. It
//! cannot change the image, the target, either pin, or the administrator.

mod claim;
#[cfg(target_os = "linux")]
pub mod local;
mod program;
mod store;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_app_gateway_api::{Form, GatewayHosts, GatewayMode, GatewayWish, Place};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::es256::Es256PublicKey;
use ever_one_programs::{StartOptions, Started, Starter};
use ever_one_secrets_api::SecretsBackends;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::keys;

pub use claim::ClaimLink;
pub use program::{Install, KIND, State};
pub use store::Status;

/// Public, immutable request. The caller supplies the authenticated principal
/// from the session or delegated action, never from a browser's request body.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// The principal responsible for this operation.
    pub actor: String,
    /// The workspace that owns the node.
    pub workspace: WorkspaceId,
    /// The approved gateway id.
    pub gateway: String,
    /// The approved node target.
    pub target: String,
    /// The verified gateway home.
    pub home_host: String,
    /// The approved gateway program digest, not a tag.
    pub digest: String,
}

/// Access belongs to the calling authority. One checks it again on every
/// recovery step, including the interactive issuance of the first claim.
#[async_trait]
pub trait InstallAccess: Send + Sync {
    /// Check the authenticated actor's `app-gateway:install` right in the
    /// workspace, its ownership of the node, and the exact approved plan.
    /// # Errors
    /// Unavailable, expired, changed or insufficient authority.
    async fn authorize(&self, request: &Request) -> Result<(), OneError>;
}

/// What the gateway can attest without revealing any administrator data.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ClaimState {
    /// No authenticated claim readback is available.
    Unavailable,
    /// Before the first claim, with no active invitation.
    Unclaimed,
    /// The gateway has armed an unused one-hour link. Only the hash is known.
    Offered {
        /// SHA-256 of the opaque fragment.
        hash: [u8; 32],
        /// Deadline in Unix seconds.
        expires_at: i64,
    },
    /// The gateway completed setup. Further recovery is local to the node.
    Claimed,
}

/// Fresh evidence from the registered node. Intentionally neither a wire input
/// nor a deserializable object. Only the target adapter may supply this proof.
pub struct NodeReceipt {
    /// Effective configuration read back from the serving generation.
    pub wish: GatewayWish,
    /// The installation id seen in the pin.
    pub owner: String,
    /// The live, nonzero generation.
    pub generation: u64,
    /// Public half of the gateway's own control key.
    pub control: Es256PublicKey,
    /// Read from that gateway's administrator boundary.
    pub claim: ClaimState,
}

/// Supplied by trusted composition alongside the registered node host. A
/// gateway's own unauthenticated first request is never enrollment evidence.
#[async_trait]
pub trait NodeProofs: Send + Sync {
    /// Read fresh, authenticated evidence via the already registered agent for
    /// this exact target and workspace. Never derive it from a submitted JWK.
    /// # Errors
    /// The node cannot be authenticated, reached or inspected.
    async fn observe(
        &self,
        wish: &GatewayWish,
        owner: &str,
    ) -> Result<Option<NodeReceipt>, OneError>;

    /// Ask the node to atomically arm only an unclaimed, locked gateway, for at
    /// most one hour. Repeating the same offer must be harmless. A different
    /// unexpired offer or any previously claimed administrator must refuse.
    /// This operation is distinct from administrator reset and cannot do it.
    /// # Errors
    /// No authenticated channel or the gateway will not arm this offer.
    async fn arm_first(
        &self,
        wish: &GatewayWish,
        owner: &str,
        hash: [u8; 32],
        expires_at: i64,
    ) -> Result<(), OneError>;
}

/// Shared dependencies of the program and the interactive first-claim action.
/// Install one clone as a resource before the plugin initializes.
#[derive(Clone)]
pub struct Installer {
    hosts: GatewayHosts,
    proofs: Arc<dyn NodeProofs>,
    access: Arc<dyn InstallAccess>,
    backends: SecretsBackends,
    keys: Arc<keys::Keys>,
}

impl std::fmt::Debug for Installer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Installer").finish_non_exhaustive()
    }
}

impl Installer {
    /// No default trust source exists. Both authorization and node evidence
    /// must be supplied by the composition root.
    #[must_use]
    pub fn new(
        hosts: GatewayHosts,
        proofs: Arc<dyn NodeProofs>,
        access: Arc<dyn InstallAccess>,
        backends: SecretsBackends,
    ) -> Self {
        Self {
            hosts,
            proofs,
            access,
            backends,
            keys: Arc::default(),
        }
    }

    async fn authorize(&self, request: &Request) -> Result<(), OneError> {
        if !request.valid() {
            return Err(OneError::invalid("invalid gateway installation request"));
        }
        self.access
            .authorize(request)
            .await
            .map_err(|_| OneError::forbidden(crate::INSTALL))
    }

    /// Start or repair an approved installation using the plugin's own pool.
    /// Reservation and the program start commit together. The engine allows
    /// only one installation for this gateway.
    /// # Errors
    /// Authorization, key preparation, scope conflict or program startup failed.
    pub async fn start(
        &self,
        pool: &PgPool,
        starter: &Starter,
        request: Request,
    ) -> Result<Started, OneError> {
        self.authorize(&request).await?;
        let (owner, kid) = self.prepare(pool, request.workspace).await?;
        let mut tx = pool.begin().await.map_err(db)?;
        store::reserve(&mut tx, &request, &owner, &kid).await?;
        let options = StartOptions {
            workspace: Some(request.workspace),
            created_by: Some(request.actor.clone()),
            on_conflict: None,
        };
        let state = State::new(request);
        let run = starter
            .start::<Install>(&mut tx, Some(&state.request.gateway), &state, options)
            .await?;
        tx.commit().await.map_err(db)?;
        Ok(run)
    }

    // Read the secret backend outside the transaction. As for publication,
    // a concurrent first key wins and the other copy retries with that key.
    async fn prepare(
        &self,
        pool: &PgPool,
        workspace: WorkspaceId,
    ) -> Result<(String, String), OneError> {
        let backend = keys::backend(&self.backends)?;
        for _ in 0..2 {
            let ready = self
                .keys
                .ready(
                    &mut *pool.acquire().await.map_err(db)?,
                    backend.as_ref(),
                    workspace,
                )
                .await?;
            let signing = keys::Signing::new(backend.as_ref(), ready);
            let mut tx = pool.begin().await.map_err(db)?;
            let owner = crate::owner::of(&mut tx).await?;
            match keys::signing(&mut tx, &signing, workspace).await {
                Ok((key, _)) => {
                    tx.commit().await.map_err(db)?;
                    return Ok((owner, key.kid));
                }
                Err(error) => {
                    tx.rollback().await.map_err(db)?;
                    signing.tidy().await;
                    if !signing.stale() {
                        return Err(error);
                    }
                }
            }
        }
        Err(OneError::conflict("the workspace policy key changed"))
    }
}

fn db(_: sqlx::Error) -> OneError {
    OneError::internal("gateway installation store unavailable")
}

fn id(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    })
}

impl Request {
    fn valid(&self) -> bool {
        id(&self.actor, "")
            && id(&self.gateway, "gtw_")
            && id(&self.target, "tgt_")
            && self.digest.strip_prefix("sha256:").is_some_and(|s| {
                s.len() == 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            && self.home_host.len() <= 253
            && self.home_host.contains('.')
            && self.home_host.split('.').all(|s| {
                (1..=63).contains(&s.len())
                    && !s.starts_with('-')
                    && !s.ends_with('-')
                    && s.bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            })
            && self
                .home_host
                .rsplit('.')
                .next()
                .is_some_and(|s| s.bytes().any(|c| c.is_ascii_lowercase()))
    }

    fn wish(&self, policy: &Es256PublicKey) -> GatewayWish {
        GatewayWish {
            gateway: self.gateway.clone(),
            workspace: self.workspace,
            target: self.target.clone(),
            home_host: self.home_host.clone(),
            form: Form::Server,
            place: Place::Yours,
            mode: GatewayMode::On,
            digest: self.digest.clone(),
            policy_key: policy.jwk(&policy.thumbprint()),
        }
    }
}
