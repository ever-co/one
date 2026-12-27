//! Image signing and verification (decisions 31 and 33). A build signs what it pushed through the
//! [`ImageSigners`] slot before it is recorded; whether an image is signed by something the
//! workspace trusts is offered to H10's `artefacts` step and to H30 through the [`ImageVerifiers`]
//! slot. The `registry` plugin provides both (it holds the workspace's signing keys).

use std::fmt;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_image_registry_api::Reference;
use serde::{Deserialize, Serialize};

/// What counts as signed for one check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyPolicy {
    /// Refuse an image nothing trusted signed (`require_signed`; on for `production`).
    pub require_signed: bool,
}

/// The answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Verification {
    /// Signed by a trusted key.
    Verified {
        /// The key's id.
        kid: String,
    },
    /// Not signed by anything trusted, and the policy does not require it.
    Unsigned,
    /// Refused: why, naming the ways to pass (decision 33).
    Refused {
        /// In words.
        reason: String,
    },
}

/// Checks images against a workspace's trusted signers.
#[async_trait]
pub trait ImageVerifier: Send + Sync {
    /// Verifies `image` (pinned by digest) for `workspace` under `policy`.
    ///
    /// # Errors
    /// `Invalid` for an image not pinned by digest; registry and storage failures.
    async fn verify(
        &self,
        workspace: WorkspaceId,
        image: &Reference,
        policy: &VerifyPolicy,
    ) -> Result<Verification, OneError>;
}

/// The verifier slot (the `registry` plugin installs it).
#[derive(Clone, Default)]
pub struct ImageVerifiers {
    inner: ever_one_core::BoundSlot<dyn ImageVerifier>,
}

ever_one_core::single_provider_slot!(ImageVerifiers, inner, dyn ImageVerifier);

impl fmt::Debug for ImageVerifiers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageVerifiers").finish_non_exhaustive()
    }
}

impl ImageVerifiers {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the verifier.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, verifier: Arc<dyn ImageVerifier>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(verifier)
    }

    /// Whether one is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Verifies through the installed verifier. Without one, a policy that requires signatures
    /// refuses (nothing can vouch for the image) and one that does not answers `Unsigned`.
    ///
    /// # Errors
    /// The verifier's.
    pub async fn verify(
        &self,
        workspace: WorkspaceId,
        image: &Reference,
        policy: &VerifyPolicy,
    ) -> Result<Verification, OneError> {
        let verifier = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match verifier {
            Some(v) => v.verify(workspace, image, policy).await,
            None if policy.require_signed => Ok(Verification::Refused {
                reason: "this environment requires signed images, and this installation has no image verifier".into(),
            }),
            None => Ok(Verification::Unsigned),
        }
    }
}

/// A signature written for an image and read back (decision 31).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
    /// The key that signed it.
    pub kid: String,
    /// Where the signature is: `<registry>/<repository>@<digest of the signature artifact>`.
    pub signature: String,
}

/// Signs images with a workspace's key.
#[async_trait]
pub trait ImageSigner: Send + Sync {
    /// Signs `image` (pinned by digest, in a registry of `workspace`) with the workspace's key,
    /// stores the signature beside it, reads it back and verifies it; `build` is recorded as the
    /// image's origin. An image already signed by the current key is not signed again.
    ///
    /// # Errors
    /// `Invalid` for an image not pinned by digest; `NotConfigured` for a registry the workspace
    /// has none for, or one that cannot store signatures; registry and storage failures; a
    /// signature that does not read back.
    async fn sign(
        &self,
        workspace: WorkspaceId,
        image: &Reference,
        build: &str,
    ) -> Result<Signed, OneError>;
}

/// The signer slot (the `registry` plugin installs it).
#[derive(Clone, Default)]
pub struct ImageSigners {
    inner: ever_one_core::BoundSlot<dyn ImageSigner>,
}

ever_one_core::single_provider_slot!(ImageSigners, inner, dyn ImageSigner);

impl fmt::Debug for ImageSigners {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageSigners").finish_non_exhaustive()
    }
}

impl ImageSigners {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the signer.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, signer: Arc<dyn ImageSigner>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(signer)
    }

    /// Signs through the installed signer.
    ///
    /// # Errors
    /// `NotConfigured` without one (a build is recorded only once signed); the signer's.
    pub async fn sign(
        &self,
        workspace: WorkspaceId,
        image: &Reference,
        build: &str,
    ) -> Result<Signed, OneError> {
        let signer = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match signer {
            Some(s) => s.sign(workspace, image, build).await,
            None => Err(OneError::NotConfigured(
                "signing: this installation has no image signer".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;

    use super::{ImageVerifiers, Verification, VerifyPolicy};

    #[tokio::test]
    async fn without_a_verifier_a_requirement_refuses_and_none_passes_unsigned() {
        let slot = ImageVerifiers::new();
        let image = "registry.example.com/acme/web@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".parse().unwrap();
        let ws = WorkspaceId::new();
        let required = slot
            .verify(
                ws,
                &image,
                &VerifyPolicy {
                    require_signed: true,
                },
            )
            .await
            .unwrap();
        assert!(matches!(required, Verification::Refused { .. }));
        let optional = slot
            .verify(
                ws,
                &image,
                &VerifyPolicy {
                    require_signed: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(optional, Verification::Unsigned);
    }
}
