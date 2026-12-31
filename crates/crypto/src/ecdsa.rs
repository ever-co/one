//! ECDSA P-256 keys for signing images (spec 032 / H11 decision 31): a key made here, its private
//! half kept as PKCS#8 (the caller seals it), its public half published as a PEM
//! `SubjectPublicKeyInfo`, the format image-signature tools read. Signatures are ASN.1 DER over the
//! SHA-256 of the message, as those tools write them.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_ASN1, ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair as _,
    UnparsedPublicKey,
};

use crate::CryptoError;

/// The DER prefix of a P-256 `SubjectPublicKeyInfo` (id-ecPublicKey, prime256v1, a 66-byte bit
/// string); the uncompressed point (65 bytes) follows it.
const SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];
const POINT_LEN: usize = 65;
const PEM_BEGIN: &str = "-----BEGIN PUBLIC KEY-----";
const PEM_END: &str = "-----END PUBLIC KEY-----";

/// A new P-256 key: its PKCS#8 document (secret: seal it) and its public key as PEM.
///
/// # Errors
/// [`CryptoError::Config`] if the system's random source fails.
pub fn generate_p256() -> Result<(Vec<u8>, String), CryptoError> {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|_| CryptoError::Config("could not make a P-256 key".into()))?;
    let pkcs8 = pkcs8.as_ref().to_vec();
    let public = public_pem_of(&pkcs8)?;
    Ok((pkcs8, public))
}

/// The public key of a PKCS#8 P-256 key, as PEM.
///
/// # Errors
/// [`CryptoError::Config`] for a document that is not a P-256 key.
pub fn public_pem_of(pkcs8: &[u8]) -> Result<String, CryptoError> {
    let pair = pair(pkcs8)?;
    let mut der = SPKI_PREFIX.to_vec();
    der.extend_from_slice(pair.public_key().as_ref());
    Ok(pem(&der))
}

/// Signs `message` (hashed with SHA-256) with a PKCS#8 P-256 key: an ASN.1 DER signature.
///
/// # Errors
/// [`CryptoError::Config`] for a document that is not a P-256 key, or a failed random source.
pub fn sign_p256(pkcs8: &[u8], message: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let rng = SystemRandom::new();
    let signature = pair(pkcs8)?
        .sign(&rng, message)
        .map_err(|_| CryptoError::Config("could not sign".into()))?;
    Ok(signature.as_ref().to_vec())
}

/// Whether `signature` (ASN.1 DER) over `message` verifies with the PEM P-256 public key. A key
/// that is not P-256, or a PEM that does not parse, never verifies.
#[must_use]
pub fn verify_p256(public_pem: &str, message: &[u8], signature: &[u8]) -> bool {
    point_of(public_pem).is_some_and(|point| {
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point)
            .verify(message, signature)
            .is_ok()
    })
}

/// A key id: the first 16 hex digits of the SHA-256 of the public key's DER, or `None` for a PEM
/// that is not a P-256 public key.
#[must_use]
pub fn kid_of(public_pem: &str) -> Option<String> {
    let der = der_of(public_pem)?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &der);
    Some(hex::encode(&digest.as_ref()[..8]))
}

/// Represent a publisher PEM as a public P-256 JWK with its usual key id.
/// No signature conversion is performed.
#[must_use]
pub fn public_jwk(public_pem: &str) -> Option<serde_json::Value> {
    let point = point_of(public_pem)?;
    let public = crate::es256::Es256PublicKey::from_point(&point)?;
    Some(public.jwk(&kid_of(public_pem)?))
}

/// Read back only the public JWK profile emitted by [`public_jwk`].
/// Recompute the key id and refuse extra fields or a different algorithm.
/// A caller must still check the full trusted digest and package signature.
#[must_use]
pub fn public_pem_from_jwk(jwk: &serde_json::Value) -> Option<String> {
    let public = crate::es256::Es256PublicKey::from_jwk(jwk)?;
    let mut der = SPKI_PREFIX.to_vec();
    der.extend_from_slice(&public.point());
    let text = pem(&der);
    (public.jwk(&kid_of(&text)?) == *jwk).then_some(text)
}

fn pair(pkcs8: &[u8]) -> Result<EcdsaKeyPair, CryptoError> {
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8, &SystemRandom::new())
        .map_err(|_| CryptoError::Config("not a P-256 PKCS#8 key".into()))
}

fn pem(der: &[u8]) -> String {
    let body = STANDARD.encode(der);
    let mut out = String::from(PEM_BEGIN);
    out.push('\n');
    for line in body.as_bytes().chunks(64) {
        out.push_str(&String::from_utf8_lossy(line));
        out.push('\n');
    }
    out.push_str(PEM_END);
    out.push('\n');
    out
}

fn der_of(public_pem: &str) -> Option<Vec<u8>> {
    let body = public_pem
        .trim()
        .strip_prefix(PEM_BEGIN)?
        .strip_suffix(PEM_END)?;
    let body: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let der = STANDARD.decode(body).ok()?;
    (der.len() == SPKI_PREFIX.len() + POINT_LEN && der.starts_with(&SPKI_PREFIX)).then_some(der)
}

fn point_of(public_pem: &str) -> Option<Vec<u8>> {
    der_of(public_pem).map(|der| der[SPKI_PREFIX.len()..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publisher_pem_round_trip_preserves_key_id_and_signature() {
        let (key, public) = generate_p256().unwrap();
        let signature = sign_p256(&key, b"fixture").unwrap();
        let jwk = public_jwk(&public).unwrap();
        assert_eq!(jwk["kid"], kid_of(&public).unwrap());
        assert!(jwk.get("d").is_none());
        let again = public_pem_from_jwk(&jwk).unwrap();
        assert_eq!(again, public);
        assert!(verify_p256(&again, b"fixture", &signature));
        for field in ["kid", "alg", "d", "use", "crv", "x"] {
            let mut changed = jwk.clone();
            changed[field] = serde_json::json!("different");
            assert!(public_pem_from_jwk(&changed).is_none());
        }
    }

    #[test]
    fn a_signature_verifies_with_the_published_key_only() {
        let (pkcs8, public) = generate_p256().unwrap();
        assert!(public.starts_with(PEM_BEGIN));
        assert_eq!(public_pem_of(&pkcs8).unwrap(), public);
        let signature = sign_p256(&pkcs8, b"payload").unwrap();
        assert!(verify_p256(&public, b"payload", &signature));
        assert!(!verify_p256(&public, b"payload!", &signature));
        let (_, other) = generate_p256().unwrap();
        assert!(!verify_p256(&other, b"payload", &signature));
        assert!(!verify_p256("not a key", b"payload", &signature));
        let kid = kid_of(&public).unwrap();
        assert_eq!(kid.len(), 16);
        assert_ne!(Some(kid), kid_of(&other));
        assert!(sign_p256(b"garbage", b"payload").is_err());
    }
}
