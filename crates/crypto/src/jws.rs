//! Checking a compact JWS (a JWT) another party signed, against its published keys (a JWKS):
//! `RS256` and `ES256` only. `none`, the HMAC algorithms and every other `alg` are refused, so a
//! token can never choose to be checked with a shared secret or not at all.
//!
//! Spec 044 / H23 decision 16 (keyless CI federation): a CI provider's OIDC token is exchanged for
//! a short-lived key once its signature, issuer, audience and times check out. This module does the
//! signature; the caller checks the claims.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde_json::Value;

use crate::es256::Es256PublicKey;

/// The longest token read (CI tokens are a few KiB).
const MAX_LEN: usize = 16 * 1024;

/// A compact JWS split into its parts, its signature not yet checked.
#[derive(Debug, Clone)]
pub struct CompactJws {
    /// The protected header.
    pub header: Value,
    /// The payload, as JSON (a JWT's claims).
    pub claims: Value,
    signing_input: String,
    signature: Vec<u8>,
}

impl CompactJws {
    /// Parses `header.payload.signature` whose header and payload are JSON objects; `None` for
    /// anything else, or anything longer than 16 KiB.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.len() > MAX_LEN {
            return None;
        }
        let mut parts = raw.split('.');
        let (Some(header), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let json = |part: &str| {
            URL_SAFE_NO_PAD
                .decode(part)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .filter(Value::is_object)
        };
        Some(Self {
            header: json(header)?,
            claims: json(payload)?,
            signing_input: format!("{header}.{payload}"),
            signature: URL_SAFE_NO_PAD.decode(signature).ok()?,
        })
    }

    /// The header's `alg`.
    #[must_use]
    pub fn alg(&self) -> Option<&str> {
        self.header.get("alg").and_then(Value::as_str)
    }

    /// The header's `kid`.
    #[must_use]
    pub fn kid(&self) -> Option<&str> {
        self.header.get("kid").and_then(Value::as_str)
    }

    /// Whether one of `keys` (JWKs) verifies the signature. With a `kid` in the header only the
    /// key of that id is tried; a key that names another `alg`, or is not for signing, never is.
    #[must_use]
    pub fn verified_by(&self, keys: &[Value]) -> bool {
        let Some(alg) = self.alg() else {
            return false;
        };
        if !matches!(alg, "RS256" | "ES256") {
            return false;
        }
        keys.iter()
            .filter(|k| match self.kid() {
                Some(kid) => k.get("kid").and_then(Value::as_str) == Some(kid),
                None => true,
            })
            .filter(|k| {
                k.get("use")
                    .and_then(Value::as_str)
                    .is_none_or(|u| u == "sig")
            })
            .filter(|k| {
                k.get("alg")
                    .and_then(Value::as_str)
                    .is_none_or(|a| a == alg)
            })
            .any(|k| verify(alg, k, self.signing_input.as_bytes(), &self.signature))
    }
}

fn field(key: &Value, name: &str) -> Option<Vec<u8>> {
    key.get(name)
        .and_then(Value::as_str)
        .and_then(|v| URL_SAFE_NO_PAD.decode(v).ok())
}

/// One key, one algorithm.
fn verify(alg: &str, key: &Value, message: &[u8], signature: &[u8]) -> bool {
    match (alg, key.get("kty").and_then(Value::as_str)) {
        ("RS256", Some("RSA")) => {
            let (Some(n), Some(e)) = (field(key, "n"), field(key, "e")) else {
                return false;
            };
            RsaPublicKeyComponents { n: &n, e: &e }
                .verify(&RSA_PKCS1_2048_8192_SHA256, message, signature)
                .is_ok()
        }
        ("ES256", Some("EC")) => {
            Es256PublicKey::from_jwk(key).is_some_and(|key| key.verifies(message, signature))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
    use serde_json::{Value, json};

    use super::CompactJws;

    fn es256(header: &Value, claims: &Value) -> (String, Value) {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let point = pair.public_key().as_ref();
        let jwk = json!({
            "kty": "EC", "crv": "P-256", "kid": "k1", "use": "sig",
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
        });
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let signature = pair.sign(&rng, input.as_bytes()).unwrap();
        (
            format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref())),
            jwk,
        )
    }

    #[test]
    fn an_es256_token_verifies_with_its_key_only() {
        let claims = json!({ "iss": "https://ci.example", "repository": "acme/shop" });
        let (token, jwk) = es256(&json!({ "alg": "ES256", "kid": "k1" }), &claims);
        let jws = CompactJws::parse(&token).unwrap();
        assert_eq!(jws.claims, claims);
        assert!(jws.verified_by(std::slice::from_ref(&jwk)));
        let (_, other) = es256(&json!({ "alg": "ES256", "kid": "k1" }), &claims);
        assert!(!jws.verified_by(&[other]), "another key");
        let mut renamed = jwk.clone();
        renamed["kid"] = json!("k2");
        assert!(!jws.verified_by(&[renamed]), "the kid names another key");
        // A changed payload under the same signature.
        let mut parts: Vec<&str> = token.split('.').collect();
        let forged = URL_SAFE_NO_PAD.encode(json!({ "repository": "evil/shop" }).to_string());
        parts[1] = &forged;
        let forged = CompactJws::parse(&parts.join(".")).unwrap();
        assert!(!forged.verified_by(&[jwk]));
    }

    #[test]
    fn none_hmac_and_garbage_are_refused() {
        let claims = json!({ "iss": "https://ci.example" });
        let (_, jwk) = es256(&json!({ "alg": "ES256" }), &claims);
        for alg in ["none", "HS256", "RS512"] {
            let token = format!(
                "{}.{}.{}",
                URL_SAFE_NO_PAD.encode(json!({ "alg": alg }).to_string()),
                URL_SAFE_NO_PAD.encode(claims.to_string()),
                URL_SAFE_NO_PAD.encode(b"sig")
            );
            let jws = CompactJws::parse(&token).unwrap();
            assert!(!jws.verified_by(std::slice::from_ref(&jwk)), "{alg}");
        }
        assert!(CompactJws::parse("a.b").is_none());
        assert!(CompactJws::parse("a.b.c.d").is_none());
        assert!(CompactJws::parse("e30.e30.!!").is_none());
        assert!(CompactJws::parse(&"a".repeat(20_000)).is_none());
    }

    #[test]
    fn an_rs256_token_verifies_with_the_rsa_key() {
        use aws_lc_rs::encoding::AsDer as _;
        let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        let der = pair.as_der().unwrap();
        let der: &[u8] = der.as_ref();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(der)
        );
        let parsed = ring::signature::RsaKeyPair::from_pkcs8(der).unwrap();
        let public = ring::rsa::PublicKeyComponents::<Vec<u8>>::from(parsed.public());
        let jwk = json!({
            "kty": "RSA", "alg": "RS256",
            "n": URL_SAFE_NO_PAD.encode(&public.n),
            "e": URL_SAFE_NO_PAD.encode(&public.e),
        });
        let token = crate::rs256_jwt(&pem, &json!({ "sub": "repo:acme/shop" })).unwrap();
        let jws = CompactJws::parse(&token).unwrap();
        assert!(jws.verified_by(std::slice::from_ref(&jwk)));
        let mut es = jwk;
        es["alg"] = json!("ES256");
        assert!(!jws.verified_by(&[es]), "a key for another algorithm");
    }
}
