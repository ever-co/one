//! `ever-one-crypto` — the few cryptographic primitives the platform needs, on `ring`.
//!
//! - [`Sealer`]: AES-256-GCM sealing of secrets at rest (VCS tokens and `secrets-ever` values).
//!   Keys are versioned (`kid`) so a key can be rotated: new data seals with the first key, old
//!   data still opens with any listed key. Additional data binds a ciphertext to its row, so a
//!   sealed value copied onto another row does not open.
//! - [`hmac_sha256_verify`]: constant-time webhook signature checks (GitHub `X-Hub-Signature-256`,
//!   Standard Webhooks).
//! - [`rs256_jwt`]: a short-lived RS256 JWT (the GitHub App's own credential), from a PKCS#1 or
//!   PKCS#8 PEM key.
//! - [`RsaSigner`]: an RSA key parsed once that signs RS256 JWTs with its key id (the built-in
//!   registry's token server).
//! - [`sigv4`]: AWS Signature Version 4 for S3-compatible stores (header auth and presigned URLs).
//! - [`jws`]: checking another party's RS256 or ES256 JWT against its published keys.
//! - [`ecdsa`]: P-256 keys that sign images (made, signed with, checked against their PEM).
//! - [`es256`]: P-256 keys that sign tokens, in JOSE's form (made, signed with, as a JWK).
//! - [`totp`]: RFC 6238 time-based codes (staff sign-in and account second factors).
//! - [`webauthn`]: passkeys, a registration and an assertion checked against the relying party.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod ecdsa;
pub mod es256;
pub mod jws;
pub mod rsa;
pub mod sigv4;
pub mod totp;
pub mod webauthn;

pub use rsa::RsaSigner;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::RsaKeyPair;
use thiserror::Error;

/// A crypto failure. Deliberately vague about *why* opening failed.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CryptoError {
    /// Bad key material or configuration.
    #[error("crypto configuration: {0}")]
    Config(String),
    /// The value could not be opened (wrong key, tampered, wrong row).
    #[error("sealed value could not be opened")]
    Open,
    /// The value is not in the sealed format.
    #[error("not a sealed value")]
    Format,
    /// Signing failed.
    #[error("signing failed")]
    Sign,
}

struct Key {
    id: String,
    cipher: LessSafeKey,
    /// SHA-256 of the key's bytes: enough to tell two rings share a key, whatever its id, without
    /// the bytes ever leaving this crate.
    fingerprint: [u8; 32],
}

/// Seals and opens secrets at rest.
pub struct Sealer {
    keys: Vec<Key>,
    rng: SystemRandom,
}

impl std::fmt::Debug for Sealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sealer")
            .field(
                "key_ids",
                &self.keys.iter().map(|k| k.id.as_str()).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

fn key(id: &str, bytes: &[u8]) -> Result<Key, CryptoError> {
    if bytes.len() != 32 {
        return Err(CryptoError::Config(format!(
            "key `{id}` must be 32 bytes (base64 of 32 random bytes), got {}",
            bytes.len()
        )));
    }
    let unbound = UnboundKey::new(&AES_256_GCM, bytes)
        .map_err(|_| CryptoError::Config(format!("key `{id}` was rejected")))?;
    let mut fingerprint = [0_u8; 32];
    fingerprint.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref());
    Ok(Key {
        id: id.to_owned(),
        cipher: LessSafeKey::new(unbound),
        fingerprint,
    })
}

impl Sealer {
    /// Parses `kid:base64key[,kid:base64key…]` — the first key seals; all keys open.
    ///
    /// # Errors
    /// [`CryptoError::Config`] for a malformed spec or a key that is not 32 bytes.
    pub fn from_spec(spec: &str) -> Result<Self, CryptoError> {
        let mut keys = Vec::new();
        for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (id, b64) = part.split_once(':').unwrap_or(("k1", part));
            if id.is_empty() || id.contains('.') {
                return Err(CryptoError::Config(format!("bad key id `{id}`")));
            }
            // Two keys under one id would make re-sealing believe a value is current when it is
            // under the other one, and retiring "the old key" would lose it.
            if keys.iter().any(|k: &Key| k.id == id) {
                return Err(CryptoError::Config(format!(
                    "key id `{id}` is used twice; give each key its own id (`ever-one keygen k2`)"
                )));
            }
            let bytes = STANDARD
                .decode(b64.trim())
                .map_err(|e| CryptoError::Config(format!("key `{id}`: {e}")))?;
            keys.push(key(id, &bytes)?);
        }
        if keys.is_empty() {
            return Err(CryptoError::Config("no keys given".into()));
        }
        Ok(Self {
            keys,
            rng: SystemRandom::new(),
        })
    }

    /// A random, process-lifetime key — for local development only: anything sealed with it is
    /// unreadable after a restart. Its id is random too (`dev-<hex>`), so another process can
    /// tell a value sealed this way from one sealed with a key it holds.
    ///
    /// # Errors
    /// [`CryptoError::Config`] if the system RNG fails.
    pub fn ephemeral() -> Result<Self, CryptoError> {
        let rng = SystemRandom::new();
        let mut bytes = [0_u8; 32];
        rng.fill(&mut bytes)
            .map_err(|_| CryptoError::Config("system RNG failed".into()))?;
        let mut id = [0_u8; 4];
        rng.fill(&mut id)
            .map_err(|_| CryptoError::Config("system RNG failed".into()))?;
        Ok(Self {
            keys: vec![key(&format!("dev-{}", hex::encode(id)), &bytes)?],
            rng,
        })
    }

    /// Whether the ring holds a key with this id.
    #[must_use]
    pub fn holds(&self, kid: &str) -> bool {
        self.keys.iter().any(|k| k.id == kid)
    }

    /// The id this ring gives a key `other` also holds (the same bytes, under any id), if any.
    #[must_use]
    pub fn shared_key(&self, other: &Self) -> Option<&str> {
        self.keys
            .iter()
            .find(|k| other.keys.iter().any(|o| o.fingerprint == k.fingerprint))
            .map(|k| k.id.as_str())
    }

    /// Seals `plaintext`, bound to `aad` (e.g. `"vcs-github:connection:<account>"`).
    ///
    /// # Errors
    /// [`CryptoError::Config`] if the RNG fails (never in practice).
    pub fn seal(&self, plaintext: &[u8], aad: &str) -> Result<String, CryptoError> {
        let current = self
            .keys
            .first()
            .ok_or_else(|| CryptoError::Config("no keys".into()))?;
        let mut nonce = [0_u8; NONCE_LEN];
        self.rng
            .fill(&mut nonce)
            .map_err(|_| CryptoError::Config("system RNG failed".into()))?;
        let mut buffer = plaintext.to_vec();
        current
            .cipher
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad.as_bytes()),
                &mut buffer,
            )
            .map_err(|_| CryptoError::Config("seal failed".into()))?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&buffer);
        Ok(format!("v1.{}.{}", current.id, URL_SAFE_NO_PAD.encode(out)))
    }

    /// The id of the key that seals (the first in the ring).
    #[must_use]
    pub fn current_kid(&self) -> &str {
        self.keys.first().map_or("", |k| k.id.as_str())
    }

    /// The id of the key a sealed value names (`v1.<kid>.<body>`), or `None` for a value that
    /// is not sealed.
    #[must_use]
    pub fn kid_of(sealed: &str) -> Option<&str> {
        let mut parts = sealed.splitn(3, '.');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("v1"), Some(kid), Some(body)) if !kid.is_empty() && !body.is_empty() => Some(kid),
            _ => None,
        }
    }

    /// Re-seals a value under the current key: `Ok(None)` when it already is. With `plain`, a
    /// value that is not sealed at all is sealed as it stands.
    ///
    /// # Errors
    /// [`CryptoError::Open`] when no key in the ring opens it with `aad`, or [`CryptoError::Format`]
    /// for an unsealed value without `plain`.
    pub fn reseal(
        &self,
        stored: &str,
        aad: &str,
        plain: bool,
    ) -> Result<Option<String>, CryptoError> {
        match Self::kid_of(stored) {
            Some(kid) if kid == self.current_kid() => Ok(None),
            Some(_) => {
                let opened = self.open(stored, aad)?;
                self.seal(&opened, aad).map(Some)
            }
            None if plain => self.seal(stored.as_bytes(), aad).map(Some),
            None => Err(CryptoError::Format),
        }
    }

    /// Seals a UTF-8 string.
    ///
    /// # Errors
    /// As [`Sealer::seal`].
    pub fn seal_str(&self, plaintext: &str, aad: &str) -> Result<String, CryptoError> {
        self.seal(plaintext.as_bytes(), aad)
    }

    /// Opens a sealed value with the key named in it.
    ///
    /// # Errors
    /// [`CryptoError::Format`] for a non-sealed string, [`CryptoError::Open`] for a wrong key,
    /// tampering, or a different `aad`.
    pub fn open(&self, sealed: &str, aad: &str) -> Result<Vec<u8>, CryptoError> {
        let mut parts = sealed.splitn(3, '.');
        let (Some("v1"), Some(kid), Some(body)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(CryptoError::Format);
        };
        let key = self
            .keys
            .iter()
            .find(|k| k.id == kid)
            .ok_or(CryptoError::Open)?;
        let raw = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| CryptoError::Format)?;
        if raw.len() < NONCE_LEN {
            return Err(CryptoError::Format);
        }
        let (nonce, ciphertext) = raw.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| CryptoError::Format)?;
        let mut buffer = ciphertext.to_vec();
        let plain = key
            .cipher
            .open_in_place(nonce, Aad::from(aad.as_bytes()), &mut buffer)
            .map_err(|_| CryptoError::Open)?;
        Ok(plain.to_vec())
    }

    /// Opens a sealed UTF-8 string.
    ///
    /// # Errors
    /// As [`Sealer::open`], plus [`CryptoError::Open`] for non-UTF-8 plaintext.
    pub fn open_str(&self, sealed: &str, aad: &str) -> Result<String, CryptoError> {
        String::from_utf8(self.open(sealed, aad)?).map_err(|_| CryptoError::Open)
    }
}

/// The port contracts seal through (they may not depend on this crate).
impl ever_one_core::Sealing for Sealer {
    fn seal_text(&self, plaintext: &str, aad: &str) -> ever_one_core::Result<String> {
        self.seal_str(plaintext, aad)
            .map_err(ever_one_core::OneError::internal)
    }

    fn open_text(&self, sealed: &str, aad: &str) -> ever_one_core::Result<String> {
        // Only a key id this ring lacks may be another process's to open; anything else that
        // fails (a damaged or tampered value, the wrong AAD) fails everywhere.
        if let Some(kid) = Self::kid_of(sealed)
            && !self.holds(kid)
        {
            return Err(ever_one_core::OneError::NotConfigured(format!(
                "sealed with key `{kid}`, which this process does not hold"
            )));
        }
        self.open_str(sealed, aad)
            .map_err(ever_one_core::OneError::invalid)
    }
}

/// Verifies `sha256=<hex>` (or bare hex) against HMAC-SHA256(`secret`, `body`) in constant time.
#[must_use]
pub fn hmac_sha256_verify(secret: &[u8], body: &[u8], signature: &str) -> bool {
    let hex_sig = signature
        .trim()
        .strip_prefix("sha256=")
        .unwrap_or(signature.trim());
    let Ok(expected) = hex::decode(hex_sig.to_ascii_lowercase()) else {
        return false;
    };
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
    ring::hmac::verify(&key, body, &expected).is_ok()
}

/// HMAC-SHA256 as lowercase hex (`sha256=` not included).
#[must_use]
pub fn hmac_sha256_hex(secret: &[u8], body: &[u8]) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
    hex::encode(ring::hmac::sign(&key, body).as_ref())
}

/// Decodes a PEM block's body (any label) to DER.
///
/// # Errors
/// [`CryptoError::Config`] when there is no PEM body or it is not base64.
pub fn pem_to_der(pem: &str) -> Result<(String, Vec<u8>), CryptoError> {
    let pem = pem.replace("\\n", "\n");
    let mut label = String::new();
    let mut body = String::new();
    let mut inside = false;
    for line in pem.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("-----BEGIN ") {
            rest.trim_end_matches('-').clone_into(&mut label);
            inside = true;
        } else if line.starts_with("-----END ") {
            break;
        } else if inside {
            body.push_str(line);
        }
    }
    if body.is_empty() {
        return Err(CryptoError::Config("no PEM body found".into()));
    }
    let der = STANDARD
        .decode(body)
        .map_err(|e| CryptoError::Config(format!("PEM body: {e}")))?;
    Ok((label, der))
}

/// A signed RS256 JWT with `claims`, using a PKCS#1 (`RSA PRIVATE KEY`) or PKCS#8
/// (`PRIVATE KEY`) PEM.
///
/// # Errors
/// [`CryptoError::Config`] for an unusable key, [`CryptoError::Sign`] if signing fails.
pub fn rs256_jwt(pem: &str, claims: &serde_json::Value) -> Result<String, CryptoError> {
    let (label, der) = pem_to_der(pem)?;
    let key = if label.contains("RSA") {
        RsaKeyPair::from_der(&der)
    } else {
        RsaKeyPair::from_pkcs8(&der)
    }
    .map_err(|e| CryptoError::Config(format!("RSA key rejected: {e}")))?;
    rsa::sign(&key, r#"{"alg":"RS256","typ":"JWT"}"#, claims)
}

/// A fresh random secret of 64 bytes (512 bits), base64: an encrypted volume's key (spec 034 /
/// H13 decision 19).
///
/// # Errors
/// [`CryptoError::Config`] if the RNG fails.
pub fn random_key() -> Result<String, CryptoError> {
    let mut bytes = [0_u8; 64];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| CryptoError::Config("system RNG failed".into()))?;
    Ok(STANDARD.encode(bytes))
}

/// A fresh random key spec entry (`kid:base64`) for operators: `ever-one keygen`.
///
/// # Errors
/// [`CryptoError::Config`] if the RNG fails.
pub fn generate_key_spec(kid: &str) -> Result<String, CryptoError> {
    let mut bytes = [0_u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| CryptoError::Config("system RNG failed".into()))?;
    Ok(format!("{kid}:{}", STANDARD.encode(bytes)))
}

#[cfg(test)]
mod tests {
    use super::{CryptoError, Sealer, generate_key_spec, hmac_sha256_hex, hmac_sha256_verify};

    #[test]
    fn sealed_values_open_only_with_the_same_aad() {
        let keys = Sealer::from_spec(&generate_key_spec("k1").unwrap()).unwrap();
        let boxed = keys.seal_str("gho_secret", "row:1").unwrap();
        assert!(boxed.starts_with("v1.k1."));
        assert!(!boxed.contains("gho_secret"));
        assert_eq!(keys.open_str(&boxed, "row:1").unwrap(), "gho_secret");
        assert_eq!(keys.open_str(&boxed, "row:2"), Err(CryptoError::Open));
        assert_eq!(keys.open_str("plain", "row:1"), Err(CryptoError::Format));
    }

    #[test]
    fn a_shared_key_is_found_by_its_bytes_not_its_id() {
        let public = Sealer::from_spec("e2e:AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=").unwrap();
        for spec in [
            "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=",
            "prod:AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=",
            "E2E:AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=",
        ] {
            let ring = Sealer::from_spec(&format!("{},{spec}", generate_key_spec("own").unwrap()))
                .unwrap();
            assert!(ring.shared_key(&public).is_some(), "{spec}");
        }
        let own = Sealer::from_spec(&generate_key_spec("e2e").unwrap()).unwrap();
        assert_eq!(own.shared_key(&public), None, "the id alone is not the key");
    }

    #[test]
    fn rotated_keys_still_open_old_values() {
        let old = generate_key_spec("k1").unwrap();
        let new = generate_key_spec("k2").unwrap();
        let before = Sealer::from_spec(&old).unwrap();
        let sealed = before.seal_str("x", "a").unwrap();
        let after = Sealer::from_spec(&format!("{new},{old}")).unwrap();
        assert_eq!(after.open_str(&sealed, "a").unwrap(), "x");
        assert!(after.seal_str("y", "a").unwrap().starts_with("v1.k2."));
    }

    #[test]
    fn resealing_moves_a_value_to_the_current_key() {
        let old = generate_key_spec("k1").unwrap();
        let new = generate_key_spec("k2").unwrap();
        let sealed = Sealer::from_spec(&old).unwrap().seal_str("x", "a").unwrap();
        assert_eq!(Sealer::kid_of(&sealed), Some("k1"));
        let ring = Sealer::from_spec(&format!("{new},{old}")).unwrap();
        assert_eq!(ring.current_kid(), "k2");
        let moved = ring.reseal(&sealed, "a", false).unwrap().unwrap();
        assert_eq!(Sealer::kid_of(&moved), Some("k2"));
        assert_eq!(
            Sealer::from_spec(&new)
                .unwrap()
                .open_str(&moved, "a")
                .unwrap(),
            "x",
            "the old key is no longer needed"
        );
        assert_eq!(
            ring.reseal(&moved, "a", false).unwrap(),
            None,
            "already current"
        );
        assert!(
            ring.reseal(&sealed, "other", false).is_err(),
            "the AAD must match"
        );
        assert!(ring.reseal("plain-token", "a", false).is_err());
        let sealed_plain = ring.reseal("plain-token", "a", true).unwrap().unwrap();
        assert_eq!(ring.open_str(&sealed_plain, "a").unwrap(), "plain-token");
        assert_eq!(Sealer::kid_of("plain-token"), None);
    }

    #[test]
    fn a_key_id_is_used_once() {
        let a = generate_key_spec("k1").unwrap();
        let b = generate_key_spec("k1").unwrap();
        assert!(matches!(
            Sealer::from_spec(&format!("{a},{b}")),
            Err(CryptoError::Config(_))
        ));
    }

    #[test]
    fn short_keys_are_refused() {
        assert!(matches!(
            Sealer::from_spec("k1:c2hvcnQ="),
            Err(CryptoError::Config(_))
        ));
    }

    #[test]
    fn webhook_signatures_verify_in_both_spellings() {
        let sig = hmac_sha256_hex(b"secret", b"{}");
        assert!(hmac_sha256_verify(
            b"secret",
            b"{}",
            &format!("sha256={sig}")
        ));
        assert!(hmac_sha256_verify(b"secret", b"{}", &sig.to_uppercase()));
        assert!(!hmac_sha256_verify(b"other", b"{}", &sig));
        assert!(!hmac_sha256_verify(b"secret", b"{}", "sha256=zz"));
    }

    #[test]
    fn only_a_key_id_the_ring_lacks_is_another_process_s_to_open() {
        use ever_one_core::{OneError, Sealing as _};
        let ring = Sealer::from_spec(&generate_key_spec("k1").unwrap()).unwrap();
        let elsewhere = Sealer::from_spec(&generate_key_spec("k9").unwrap()).unwrap();
        let sealed = ring.seal_text("x", "a").unwrap();
        assert_eq!(ring.open_text(&sealed, "a").unwrap(), "x");
        assert!(matches!(
            ring.open_text(&elsewhere.seal_text("x", "a").unwrap(), "a"),
            Err(OneError::NotConfigured(_))
        ));
        // A key it holds that does not open it: damaged, tampered or the wrong AAD, everywhere.
        let last = if sealed.ends_with('A') { "B" } else { "A" };
        let tampered = format!("{}{last}", &sealed[..sealed.len() - 1]);
        for (value, aad) in [
            (sealed.as_str(), "b"),
            (tampered.as_str(), "a"),
            ("plain", "a"),
        ] {
            assert!(
                matches!(ring.open_text(value, aad), Err(OneError::Invalid(_))),
                "{value}"
            );
        }
        // Two development processes never share an id for two different keys.
        let (one, two) = (Sealer::ephemeral().unwrap(), Sealer::ephemeral().unwrap());
        assert_ne!(one.current_kid(), two.current_kid());
        assert!(one.current_kid().starts_with("dev-"));
    }
}
