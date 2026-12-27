//! An RSA key that signs RS256 JWTs and names itself in their header (spec 032 / H11 decision 27:
//! the built-in registry's token server). The key is parsed once; its id is the RFC 7638
//! thumbprint of its public key, the id a registry of the distribution token protocol computes for
//! the key it trusts (Distribution 3; zot does not look at it).

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::{Value, json};

use crate::{CryptoError, pem_to_der};

/// An RSA private key (PKCS#1 `RSA PRIVATE KEY` or PKCS#8 `PRIVATE KEY` PEM) that signs RS256
/// JWTs with its key id (`kid`) in the header. Its `Debug` shows the key id only.
pub struct RsaSigner {
    key: RsaKeyPair,
    kid: String,
}

impl RsaSigner {
    /// The key in `pem` (`\n` escapes, as in an environment variable, are read as line breaks).
    ///
    /// # Errors
    /// [`CryptoError::Config`] when the PEM is not an RSA private key `ring` accepts.
    pub fn from_pem(pem: &str) -> Result<Self, CryptoError> {
        let (label, der) = pem_to_der(pem)?;
        let key = if label.contains("RSA") {
            RsaKeyPair::from_der(&der)
        } else {
            RsaKeyPair::from_pkcs8(&der)
        }
        .map_err(|e| CryptoError::Config(format!("RSA key rejected: {e}")))?;
        let public = ring::rsa::PublicKeyComponents::<Vec<u8>>::from(key.public());
        let kid = thumbprint(&public.n, &public.e);
        Ok(Self { key, kid })
    }

    /// The key id: the RFC 7638 thumbprint of the public key (the SHA-256 of its canonical JWK,
    /// base64url without padding).
    #[must_use]
    pub fn kid(&self) -> &str {
        &self.kid
    }

    /// The public key as `SubjectPublicKeyInfo` DER (what a certificate for it carries).
    #[must_use]
    pub fn public_key_der(&self) -> Vec<u8> {
        spki(self.key.public().as_ref())
    }

    /// The public key as a JWK (`kty`, `n`, `e`, `alg`, `use`, `kid`).
    #[must_use]
    pub fn public_jwk(&self) -> Value {
        let public = ring::rsa::PublicKeyComponents::<Vec<u8>>::from(self.key.public());
        json!({
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": self.kid,
            "n": URL_SAFE_NO_PAD.encode(&public.n),
            "e": URL_SAFE_NO_PAD.encode(&public.e),
        })
    }

    /// A signed RS256 JWT with `claims`; the header is `{"alg":"RS256","typ":"JWT","kid":…}`.
    ///
    /// # Errors
    /// [`CryptoError::Sign`] if signing fails.
    pub fn jwt(&self, claims: &Value) -> Result<String, CryptoError> {
        let header = json!({ "alg": "RS256", "typ": "JWT", "kid": self.kid });
        sign(&self.key, &header.to_string(), claims)
    }
}

impl fmt::Debug for RsaSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RsaSigner")
            .field("kid", &self.kid)
            .finish_non_exhaustive()
    }
}

/// `header.claims.signature`, signed RS256 with `key`.
pub(crate) fn sign(key: &RsaKeyPair, header: &str, claims: &Value) -> Result<String, CryptoError> {
    let header = URL_SAFE_NO_PAD.encode(header);
    let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
    let signing_input = format!("{header}.{payload}");
    let mut signature = vec![0_u8; key.public().modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signing_input.as_bytes(),
        &mut signature,
    )
    .map_err(|_| CryptoError::Sign)?;
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature)
    ))
}

/// `SubjectPublicKeyInfo` DER around a PKCS#1 `RSAPublicKey` DER.
fn spki(rsa_public_key: &[u8]) -> Vec<u8> {
    // AlgorithmIdentifier { rsaEncryption (1.2.840.113549.1.1.1), NULL }.
    const ALGORITHM: [u8; 15] = [
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];
    let mut bits = Vec::with_capacity(rsa_public_key.len() + 1);
    bits.push(0); // no unused bits
    bits.extend_from_slice(rsa_public_key);
    let mut body = ALGORITHM.to_vec();
    body.extend(der(0x03, &bits));
    der(0x30, &body)
}

/// One DER element: `tag`, the definite length, `body`.
fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match u8::try_from(body.len()) {
        Ok(n) if n < 0x80 => out.push(n),
        _ => {
            let len = body.len().to_be_bytes();
            let first = len.iter().position(|b| *b != 0).unwrap_or(len.len() - 1);
            let digits = &len[first..];
            // At most size_of::<usize>() (8) length bytes: the count always fits.
            out.push(0x80 | u8::try_from(digits.len()).unwrap_or(8));
            out.extend_from_slice(digits);
        }
    }
    out.extend_from_slice(body);
    out
}

/// The RFC 7638 thumbprint of an RSA public key: the SHA-256 of `{"e":…,"kty":"RSA","n":…}`
/// (members in that order, no spaces), base64url without padding.
fn thumbprint(n: &[u8], e: &[u8]) -> String {
    let canonical = format!(
        r#"{{"e":"{}","kty":"RSA","n":"{}"}}"#,
        URL_SAFE_NO_PAD.encode(e),
        URL_SAFE_NO_PAD.encode(n)
    );
    URL_SAFE_NO_PAD.encode(ring::digest::digest(
        &ring::digest::SHA256,
        canonical.as_bytes(),
    ))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use serde_json::json;

    use super::{RsaSigner, der, thumbprint};
    use crate::jws::CompactJws;

    fn generated() -> (String, Vec<u8>) {
        use aws_lc_rs::encoding::AsDer as _;
        use aws_lc_rs::signature::KeyPair as _;
        let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        let private = pair.as_der().unwrap();
        let public = pair.public_key().as_der().unwrap();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\\n{}\\n-----END PRIVATE KEY-----\\n",
            base64::engine::general_purpose::STANDARD.encode(private.as_ref())
        );
        (pem, public.as_ref().to_vec())
    }

    #[test]
    fn a_token_names_its_key_and_verifies_with_the_public_key() {
        let (pem, x509) = generated();
        let signer = RsaSigner::from_pem(&pem).unwrap();
        assert_eq!(
            signer.public_key_der(),
            x509,
            "the SubjectPublicKeyInfo DER"
        );
        let kid = signer.kid();
        let jwk = signer.public_jwk();
        let canonical = format!(
            r#"{{"e":"{}","kty":"RSA","n":"{}"}}"#,
            jwk["e"].as_str().unwrap(),
            jwk["n"].as_str().unwrap()
        );
        let digest = ring::digest::digest(&ring::digest::SHA256, canonical.as_bytes());
        assert_eq!(
            kid,
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest),
            "the RFC 7638 thumbprint"
        );
        assert_eq!(kid.len(), 43, "{kid}");
        assert_eq!(jwk["kid"], kid);
        let n = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(jwk["n"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            (n.len(), n[0] >= 0x80),
            (256, true),
            "n without a leading zero"
        );
        assert!(!format!("{signer:?}").contains("BEGIN"));

        let token = signer.jwt(&json!({ "sub": "alice" })).unwrap();
        let jws = CompactJws::parse(&token).unwrap();
        assert_eq!(jws.alg(), Some("RS256"));
        assert_eq!(jws.kid(), Some(kid));
        assert!(jws.verified_by(&[signer.public_jwk()]));
        let (other, _) = generated();
        let other = RsaSigner::from_pem(&other).unwrap();
        assert!(!jws.verified_by(&[other.public_jwk()]), "another key");
        assert!(
            RsaSigner::from_pem("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----")
                .is_err()
        );
    }

    #[test]
    fn der_lengths_and_the_thumbprint_of_a_known_key() {
        assert_eq!(der(0x04, &[1, 2]), [0x04, 2, 1, 2]);
        assert_eq!(der(0x04, &[0; 0x80])[..3], [0x04, 0x81, 0x80]);
        assert_eq!(der(0x04, &[0; 0x1_0f])[..4], [0x04, 0x82, 0x01, 0x0f]);
        // e = 65537, n = 1: SHA-256 of `{"e":"AQAB","kty":"RSA","n":"AQ"}`.
        let digest = ring::digest::digest(
            &ring::digest::SHA256,
            br#"{"e":"AQAB","kty":"RSA","n":"AQ"}"#,
        );
        assert_eq!(
            thumbprint(&[1], &[1, 0, 1]),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
        );
    }
}
