//! Interactive only. No program state or program result ever contains a
//! link. The node records only a hash and expiry. It alone signs the person
//! in, consumes the offer and presents recovery codes at its own origin.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ever_one_core::OneError;
use ever_one_crypto::{random_key, sigv4::sha256_hex};
use ever_one_programs::Starter;
use sqlx::PgPool;
use std::fmt;
use zeroize::Zeroizing;

use super::{ClaimState, Installer, Request, program::Wait, store};

/// One interactive response. Never serialize it as part of a status or event.
pub struct ClaimLink(Zeroizing<String>);
impl fmt::Debug for ClaimLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaimLink").finish_non_exhaustive()
    }
}
impl ClaimLink {
    /// Reveal only to the authenticated installer. Do not log, persist or use
    /// as a redirect through another service.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

fn unavailable(why: Wait) -> OneError {
    OneError::conflict(why.text().0)
}

fn hash(fragment: &str) -> Result<[u8; 32], OneError> {
    let hex = sha256_hex(fragment.as_bytes());
    let mut bytes = [0; 32];
    for (out, pair) in bytes.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        *out = std::str::from_utf8(pair)
            .ok()
            .and_then(|s| u8::from_str_radix(s, 16).ok())
            .ok_or_else(|| OneError::internal("claim fingerprint unavailable"))?;
    }
    Ok(bytes)
}

impl Installer {
    /// Issue the initial administrator link once, after a fresh private host
    /// check and proof of the signed policy. No interactive action is retried
    /// on a timeout. The gateway may already have armed the offer.
    /// # Errors
    /// The caller lost access, the installation is incomplete or changed,
    /// another offer exists or the administrator was already claimed.
    pub async fn issue_claim(
        &self,
        pool: &PgPool,
        starter: &Starter,
        request: &Request,
    ) -> Result<ClaimLink, OneError> {
        self.authorize(request).await?;
        let binding = store::binding(pool, request)
            .await?
            .ok_or_else(store::conflict)?;
        if binding.installed {
            return Err(unavailable(Wait::Recovery));
        }
        if binding.control.is_none() || !binding.confirmed {
            return Err(unavailable(Wait::Policy));
        }
        let host = self.host().ok_or_else(|| unavailable(Wait::Host))?;
        let before = self
            .inspect(host.as_ref(), &binding)
            .await
            .map_err(unavailable)?;
        if before.claim != ClaimState::Unclaimed {
            return Err(unavailable(Wait::Claim));
        }
        let random = Zeroizing::new(
            random_key().map_err(|_| OneError::internal("claim randomness unavailable"))?,
        );
        let token = Zeroizing::new(URL_SAFE_NO_PAD.encode(random.as_bytes()));
        let hash = hash(&token)?;
        let expires_at = starter.now().unix_timestamp().saturating_add(3600);
        self.proofs
            .arm_first(&binding.wish, &binding.owner, hash, expires_at)
            .await
            .map_err(|_| unavailable(Wait::ClaimProof))?;
        let after = self
            .inspect(host.as_ref(), &binding)
            .await
            .map_err(unavailable)?;
        if after.generation != before.generation
            || after.claim != (ClaimState::Offered { hash, expires_at })
            || starter.now().unix_timestamp() >= expires_at
        {
            return Err(unavailable(Wait::ClaimProof));
        }
        self.authorize(request).await?;
        Ok(ClaimLink(Zeroizing::new(format!(
            "https://{}/.ever/claim#{}",
            binding.wish.home_host,
            token.as_str()
        ))))
    }
}
