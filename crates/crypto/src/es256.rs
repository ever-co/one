//! ES256 as JOSE writes it (spec 088 / H67 decision 5): ECDSA on P-256 over SHA-256, the signature
//! as the 64 bytes `r || s` of RFC 7518 section 3.4, the public key as a JWK, its id as the
//! thumbprint of RFC 7638. The app gateway signs the identity it hands to an app with it.
//! [`crate::ecdsa`] is the same curve in the ASN.1 form that image signatures use; the two forms
//! never verify in each other's place.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _,
    UnparsedPublicKey,
};
use serde_json::{Value, json};

use crate::CryptoError;

/// The length of a coordinate of a P-256 point, and of each half of a signature.
const COORDINATE: usize = 32;

/// The first byte of a point written with both its coordinates.
const UNCOMPRESSED: u8 = 0x04;

/// A P-256 key that signs in JOSE's form.
pub struct Es256Signer {
    pair: EcdsaKeyPair,
    public: Es256PublicKey,
    rng: SystemRandom,
}

impl std::fmt::Debug for Es256Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Es256Signer")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

impl Es256Signer {
    /// A new key, with its PKCS#8 document (secret: seal it).
    ///
    /// # Errors
    /// [`CryptoError::Config`] if the system's random source fails.
    pub fn generate() -> Result<(Vec<u8>, Self), CryptoError> {
        let document =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .map_err(|_| CryptoError::Config("could not make a P-256 key".into()))?;
        let signer = Self::from_pkcs8(document.as_ref())?;
        Ok((document.as_ref().to_vec(), signer))
    }

    /// The key of a PKCS#8 document.
    ///
    /// # Errors
    /// [`CryptoError::Config`] for a document that is not a P-256 key.
    pub fn from_pkcs8(document: &[u8]) -> Result<Self, CryptoError> {
        let not_a_key = || CryptoError::Config("not a P-256 PKCS#8 key".into());
        let rng = SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, document, &rng)
            .map_err(|_| not_a_key())?;
        let public =
            Es256PublicKey::from_point(pair.public_key().as_ref()).ok_or_else(not_a_key)?;
        Ok(Self { pair, public, rng })
    }

    /// Signs `message` (hashed with SHA-256): the 64 bytes `r || s`.
    ///
    /// # Errors
    /// [`CryptoError::Sign`] if the system's random source fails.
    pub fn sign(&self, message: &[u8]) -> Result<[u8; 2 * COORDINATE], CryptoError> {
        self.pair
            .sign(&self.rng, message)
            .ok()
            .and_then(|signature| signature.as_ref().try_into().ok())
            .ok_or(CryptoError::Sign)
    }

    /// The public half.
    #[must_use]
    pub const fn public(&self) -> &Es256PublicKey {
        &self.public
    }
}

/// The public half of an ES256 key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Es256PublicKey {
    x: [u8; COORDINATE],
    y: [u8; COORDINATE],
}

impl Es256PublicKey {
    /// The key of a JWK: `None` unless it is an `EC` key on `P-256` with two coordinates of 32
    /// bytes. Whether they name a point of the curve shows when a signature is checked.
    #[must_use]
    pub fn from_jwk(jwk: &Value) -> Option<Self> {
        let text = |name: &str| jwk.get(name).and_then(Value::as_str);
        if text("kty") != Some("EC") || text("crv") != Some("P-256") {
            return None;
        }
        let coordinate = |name: &str| URL_SAFE_NO_PAD.decode(text(name)?).ok()?.try_into().ok();
        Some(Self {
            x: coordinate("x")?,
            y: coordinate("y")?,
        })
    }

    /// The key as an entry of a key set: for signatures, for ES256 only, under the id `kid`.
    #[must_use]
    pub fn jwk(&self, kid: &str) -> Value {
        json!({
            "kty": "EC", "crv": "P-256", "x": self.x_text(), "y": self.y_text(),
            "use": "sig", "alg": "ES256", "kid": kid,
        })
    }

    /// The key's thumbprint (RFC 7638), in base64url: the same for the same key, whoever computes
    /// it and whatever else a JWK says.
    #[must_use]
    pub fn thumbprint(&self) -> String {
        // The members a thumbprint covers, in the order the standard sets, without blanks.
        let members = format!(
            r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#,
            self.x_text(),
            self.y_text()
        );
        let digest = ring::digest::digest(&ring::digest::SHA256, members.as_bytes());
        URL_SAFE_NO_PAD.encode(digest)
    }

    /// Whether `signature` (the 64 bytes `r || s`) over `message` is this key's. Any other length or
    /// form is not.
    #[must_use]
    pub fn verifies(&self, message: &[u8], signature: &[u8]) -> bool {
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, self.point())
            .verify(message, signature)
            .is_ok()
    }

    pub(super) fn point(&self) -> Vec<u8> {
        let mut point = vec![UNCOMPRESSED];
        point.extend_from_slice(&self.x);
        point.extend_from_slice(&self.y);
        point
    }

    pub(super) fn from_point(point: &[u8]) -> Option<Self> {
        let (x, y) = point
            .strip_prefix(&[UNCOMPRESSED])?
            .split_at_checked(COORDINATE)?;
        Some(Self {
            x: x.try_into().ok()?,
            y: y.try_into().ok()?,
        })
    }

    fn x_text(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.x)
    }

    fn y_text(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ecdsa, jws::CompactJws};

    // RFC 7515, appendix A.3: the standard's own example of ES256. Its key is public.
    const X: &str = "f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU";
    const Y: &str = "x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0";
    const D: &str = "jpsQnnGQmL-YBIffH1136cspYG6-0iY7X1fCE9-E9LI";
    const INPUT: &str = "eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";
    const SIGNATURE: &str =
        "DtEhU3ljbEg8L38VWAfUAqOyKAM6-Xx-F4GawxaepmXFCgfTjDxw5djxLa8ISlSApmWQxfKTUJqPP3-Kg6NU1Q";

    fn bytes(text: &str) -> Vec<u8> {
        URL_SAFE_NO_PAD.decode(text).unwrap()
    }

    fn standard_jwk() -> Value {
        json!({ "kty": "EC", "crv": "P-256", "x": X, "y": Y })
    }

    /// The standard's private key as a PKCS#8 document, the form a store keeps.
    fn standard_pkcs8() -> Vec<u8> {
        let mut der = vec![
            0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce,
            0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04,
            0x6d, 0x30, 0x6b, 0x02, 0x01, 0x01, 0x04, 0x20,
        ];
        der.extend(bytes(D));
        der.extend([0xa1, 0x44, 0x03, 0x42, 0x00, UNCOMPRESSED]);
        der.extend(bytes(X));
        der.extend(bytes(Y));
        der
    }

    /// A-H67-27, the signature: the standard's signature verifies with the standard's key, and
    /// nothing else does.
    #[test]
    fn the_standards_signature_verifies() {
        let key = Es256PublicKey::from_jwk(&standard_jwk()).unwrap();
        let signature = bytes(SIGNATURE);
        assert_eq!(signature.len(), 64);
        assert!(key.verifies(INPUT.as_bytes(), &signature));
        assert!(!key.verifies(b"another message", &signature));
        for at in [0, 31, 32, 63] {
            let mut changed = signature.clone();
            changed[at] ^= 1;
            assert!(!key.verifies(INPUT.as_bytes(), &changed), "byte {at}");
        }
        for length in [0, 63] {
            assert!(
                !key.verifies(INPUT.as_bytes(), &signature[..length]),
                "{length}"
            );
        }
        assert!(
            !key.verifies(INPUT.as_bytes(), &[0; 64]),
            "a signature of zeros"
        );
        let (_, other) = Es256Signer::generate().unwrap();
        assert!(!other.public().verifies(INPUT.as_bytes(), &signature));
    }

    /// The same key, read from its document, signs what its own public half and the JWS reader
    /// accept.
    #[test]
    fn the_standards_key_signs() {
        let signer = Es256Signer::from_pkcs8(&standard_pkcs8()).unwrap();
        assert_eq!(
            Some(*signer.public()),
            Es256PublicKey::from_jwk(&standard_jwk())
        );
        let signature = signer.sign(INPUT.as_bytes()).unwrap();
        assert!(signer.public().verifies(INPUT.as_bytes(), &signature));
        let token = format!("{INPUT}.{}", URL_SAFE_NO_PAD.encode(signature));
        let token = CompactJws::parse(&token).unwrap();
        assert!(token.verified_by(&[signer.public().jwk("any")]));
        let (_, other) = Es256Signer::generate().unwrap();
        assert!(!token.verified_by(&[other.public().jwk("any")]));
    }

    /// RFC 7638 names the members and their order; RFC 9449, section 6.1, gives an EC key with its
    /// thumbprint.
    #[test]
    fn a_thumbprint_is_the_standards() {
        let mut jwk = json!({
            "kty": "EC", "crv": "P-256",
            "x": "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs",
            "y": "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA",
        });
        let wanted = "0ZcOCORZNYy-DWpqq30jZyJGHTN0d2HglBV3uiguA4I";
        let key = Es256PublicKey::from_jwk(&jwk).unwrap();
        assert_eq!(key.thumbprint(), wanted);
        jwk["kid"] = json!("another name");
        jwk["use"] = json!("sig");
        let key = Es256PublicKey::from_jwk(&jwk).unwrap();
        assert_eq!(key.thumbprint(), wanted, "nothing else counts");
    }

    /// A key made here comes back from its document, and its entry in a key set reads back as the
    /// same key and holds nothing secret.
    #[test]
    fn a_key_comes_back_from_its_document() {
        let (document, signer) = Es256Signer::generate().unwrap();
        let again = Es256Signer::from_pkcs8(&document).unwrap();
        assert_eq!(signer.public(), again.public());
        let signature = again.sign(b"message").unwrap();
        assert!(signer.public().verifies(b"message", &signature));
        let jwk = signer.public().jwk("key-1");
        assert_eq!(Es256PublicKey::from_jwk(&jwk), Some(*signer.public()));
        assert_eq!(
            jwk.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["alg", "crv", "kid", "kty", "use", "x", "y"]
        );
        let private = &bytes_of_private(&document);
        assert!(!format!("{signer:?} {jwk}").contains(&URL_SAFE_NO_PAD.encode(private)));
        assert!(Es256Signer::from_pkcs8(b"not a key").is_err());
    }

    fn bytes_of_private(document: &[u8]) -> Vec<u8> {
        document[36..68].to_vec()
    }

    /// JOSE's form and the ASN.1 form of image signatures are two forms: neither passes for the
    /// other.
    #[test]
    fn the_two_forms_do_not_mix() {
        let (document, signer) = Es256Signer::generate().unwrap();
        let asn1 = ecdsa::sign_p256(&document, b"message").unwrap();
        assert!(!signer.public().verifies(b"message", &asn1));
        let fixed = signer.sign(b"message").unwrap();
        let pem = ecdsa::public_pem_of(&document).unwrap();
        assert!(ecdsa::verify_p256(&pem, b"message", &asn1));
        assert!(!ecdsa::verify_p256(&pem, b"message", &fixed));
    }

    #[test]
    fn other_keys_are_refused() {
        for (member, value) in [
            ("kty", json!("RSA")),
            ("crv", json!("P-384")),
            ("crv", Value::Null),
            ("x", json!(&X[..42])),
            ("x", json!(format!("{X}="))),
            ("y", json!("")),
            ("y", json!(7)),
        ] {
            let mut jwk = standard_jwk();
            jwk[member] = value.clone();
            assert_eq!(Es256PublicKey::from_jwk(&jwk), None, "{member}: {value}");
        }
        // Two coordinates that are no point of the curve: a key that verifies nothing.
        let mut off = standard_jwk();
        off["y"] = json!(X);
        let off = Es256PublicKey::from_jwk(&off).unwrap();
        assert!(!off.verifies(INPUT.as_bytes(), &bytes(SIGNATURE)));
    }
}
