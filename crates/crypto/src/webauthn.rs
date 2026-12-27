//! Passkeys (`WebAuthn` Level 2; spec 044 decision 26a): checks what a browser's
//! `navigator.credentials.create()` and `navigator.credentials.get()` send back.
//!
//! - The client data must be of the right type, carry the challenge the server issued, and come
//!   from the installation's own origin, never from a cross-origin frame.
//! - The authenticator data must name the relying party (SHA-256 of its id) and say the user was
//!   present; whether the authenticator also verified them (PIN, biometrics) is reported.
//! - Public keys arrive as COSE keys (`coset`): ES256 (P-256), `EdDSA` (Ed25519) or RS256. Signatures
//!   are checked with `ring` over `authenticatorData || SHA-256(clientDataJSON)`.
//! - Attestation is not checked. It would only say which make of authenticator holds the key, which
//!   a second factor does not need, so the server asks for `none` and ignores any statement sent.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use coset::cbor::value::Value;
use coset::{
    AsCborValue as _, CborSerializable as _, CoseKey, KeyType, Label, RegisteredLabelWithPrivate,
    iana,
};
use ring::digest::{SHA256, digest};
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use thiserror::Error;

/// The COSE algorithms a passkey may use, in the server's order of preference.
pub const ALGORITHMS: [i64; 3] = [-7, -8, -257];

const USER_PRESENT: u8 = 0x01;
const USER_VERIFIED: u8 = 0x04;
const ATTESTED: u8 = 0x40;
const EXTENSIONS: u8 = 0x80;
/// The longest credential id `WebAuthn` allows.
const MAX_CREDENTIAL_ID: usize = 1023;

/// Why a passkey's answer was refused.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum WebauthnError {
    /// The input is not in the shape `WebAuthn` gives it.
    #[error("malformed {0}")]
    Malformed(&'static str),
    /// The client data does not match the ceremony the server began.
    #[error("client data: {0}")]
    ClientData(&'static str),
    /// The authenticator data does not match.
    #[error("authenticator data: {0}")]
    AuthenticatorData(&'static str),
    /// The key's type or algorithm is not one this server takes.
    #[error("unsupported key: {0}")]
    UnsupportedKey(&'static str),
    /// The signature does not verify.
    #[error("the signature does not verify")]
    Signature,
}

/// The relying party: the installation's host as its id, and its origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelyingParty {
    /// The RP ID, a host name (`one.example.com`, or `localhost`).
    pub id: String,
    /// The origin the browser reports: scheme, host and a non-default port.
    pub origin: String,
}

impl RelyingParty {
    /// From the installation's public URL (`https://one.example.com/…`). `None` when the URL has
    /// no host name: `WebAuthn` takes no IP address as an RP ID.
    #[must_use]
    pub fn from_public_url(url: &str) -> Option<Self> {
        let (scheme, rest) = url.split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        let authority = rest.split(['/', '?', '#']).next()?.to_ascii_lowercase();
        if authority.is_empty() || authority.contains('@') || authority.starts_with('[') {
            return None;
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority.as_str(), None),
        };
        if host.is_empty() || host.parse::<std::net::IpAddr>().is_ok() {
            return None;
        }
        let origin = match (scheme.as_str(), port) {
            ("https", Some("443")) | ("http", Some("80")) | (_, None) => {
                format!("{scheme}://{host}")
            }
            (_, Some(port)) => format!("{scheme}://{host}:{port}"),
        };
        Some(Self {
            id: host.to_owned(),
            origin,
        })
    }
}

/// A key the account registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// The credential id the authenticator chose.
    pub credential_id: Vec<u8>,
    /// The public key as a COSE key, what [`verify_assertion`] takes.
    pub public_key: Vec<u8>,
    /// The signature counter at registration (0 for authenticators that keep none).
    pub sign_count: u32,
    /// Whether the authenticator verified the user (PIN, biometrics).
    pub user_verified: bool,
}

/// One use of a registered key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Assertion {
    /// The signature counter now (0 for authenticators that keep none).
    pub sign_count: u32,
    /// Whether the authenticator verified the user.
    pub user_verified: bool,
}

/// Checks a registration (`navigator.credentials.create()`): its client data against the
/// challenge and the relying party, and its authenticator data, which must carry a new credential
/// with a key this server takes.
///
/// # Errors
///
/// [`WebauthnError`] naming what does not match.
pub fn verify_registration(
    rp: &RelyingParty,
    challenge: &[u8],
    client_data_json: &[u8],
    attestation_object: &[u8],
) -> Result<Registration, WebauthnError> {
    check_client_data(rp, "webauthn.create", challenge, client_data_json)?;
    let object: Value = coset::cbor::de::from_reader(attestation_object)
        .map_err(|_| WebauthnError::Malformed("attestation object"))?;
    let Value::Map(entries) = object else {
        return Err(WebauthnError::Malformed("attestation object"));
    };
    let auth_data = entries
        .iter()
        .find_map(|(k, v)| match (k, v) {
            (Value::Text(k), Value::Bytes(b)) if k == "authData" => Some(b.as_slice()),
            _ => None,
        })
        .ok_or(WebauthnError::Malformed("attestation object"))?;
    let parsed = parse_auth_data(rp, auth_data, true)?;
    let Some((credential_id, key)) = parsed.credential else {
        return Err(WebauthnError::AuthenticatorData("no credential"));
    };
    verifier(&key)?;
    Ok(Registration {
        credential_id,
        public_key: key
            .to_vec()
            .map_err(|_| WebauthnError::Malformed("public key"))?,
        sign_count: parsed.sign_count,
        user_verified: parsed.flags & USER_VERIFIED != 0,
    })
}

/// Checks an assertion (`navigator.credentials.get()`) made with a registered key: its client
/// data against the challenge and the relying party, its authenticator data, and its signature.
/// The caller compares the counter with the one it kept.
///
/// # Errors
///
/// [`WebauthnError`] naming what does not match.
pub fn verify_assertion(
    rp: &RelyingParty,
    challenge: &[u8],
    public_key: &[u8],
    client_data_json: &[u8],
    authenticator_data: &[u8],
    signature: &[u8],
) -> Result<Assertion, WebauthnError> {
    check_client_data(rp, "webauthn.get", challenge, client_data_json)?;
    let parsed = parse_auth_data(rp, authenticator_data, false)?;
    let key =
        CoseKey::from_slice(public_key).map_err(|_| WebauthnError::Malformed("public key"))?;
    let mut signed = authenticator_data.to_vec();
    signed.extend_from_slice(digest(&SHA256, client_data_json).as_ref());
    let checked = match verifier(&key)? {
        Verifier::Es256(point) => UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, point)
            .verify(&signed, signature),
        Verifier::Ed25519(x) => {
            UnparsedPublicKey::new(&signature::ED25519, x).verify(&signed, signature)
        }
        Verifier::Rs256 { n, e } => RsaPublicKeyComponents { n, e }.verify(
            &signature::RSA_PKCS1_2048_8192_SHA256,
            &signed,
            signature,
        ),
    };
    checked.map_err(|_| WebauthnError::Signature)?;
    Ok(Assertion {
        sign_count: parsed.sign_count,
        user_verified: parsed.flags & USER_VERIFIED != 0,
    })
}

/// Base64url without padding, as `WebAuthn`'s JSON forms carry bytes.
#[must_use]
pub fn b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Reads base64url, with or without padding.
///
/// # Errors
///
/// [`WebauthnError::Malformed`] naming `what`.
pub fn from_b64url(text: &str, what: &'static str) -> Result<Vec<u8>, WebauthnError> {
    URL_SAFE_NO_PAD
        .decode(text.trim_end_matches('='))
        .map_err(|_| WebauthnError::Malformed(what))
}

fn check_client_data(
    rp: &RelyingParty,
    kind: &str,
    challenge: &[u8],
    json: &[u8],
) -> Result<(), WebauthnError> {
    let data: serde_json::Value =
        serde_json::from_slice(json).map_err(|_| WebauthnError::Malformed("client data"))?;
    let text = |field: &str| data.get(field).and_then(serde_json::Value::as_str);
    if text("type") != Some(kind) {
        return Err(WebauthnError::ClientData("another ceremony"));
    }
    let sent = from_b64url(
        text("challenge").ok_or(WebauthnError::Malformed("client data"))?,
        "client data",
    )?;
    if sent != challenge {
        return Err(WebauthnError::ClientData("another challenge"));
    }
    if text("origin") != Some(rp.origin.as_str()) {
        return Err(WebauthnError::ClientData("another origin"));
    }
    if data.get("crossOrigin").and_then(serde_json::Value::as_bool) == Some(true) {
        return Err(WebauthnError::ClientData("a cross-origin frame"));
    }
    Ok(())
}

struct AuthData {
    flags: u8,
    sign_count: u32,
    credential: Option<(Vec<u8>, CoseKey)>,
}

fn parse_auth_data(
    rp: &RelyingParty,
    data: &[u8],
    registering: bool,
) -> Result<AuthData, WebauthnError> {
    if data.len() < 37 {
        return Err(WebauthnError::Malformed("authenticator data"));
    }
    if data[..32] != *digest(&SHA256, rp.id.as_bytes()).as_ref() {
        return Err(WebauthnError::AuthenticatorData("another relying party"));
    }
    let flags = data[32];
    if flags & USER_PRESENT == 0 {
        return Err(WebauthnError::AuthenticatorData("the user was not present"));
    }
    let sign_count = u32::from_be_bytes([data[33], data[34], data[35], data[36]]);
    let mut rest = &data[37..];
    let credential = if flags & ATTESTED == 0 {
        None
    } else {
        // AAGUID (16 bytes), the id's length (2), the id, then the COSE key.
        if rest.len() < 18 {
            return Err(WebauthnError::Malformed("authenticator data"));
        }
        let len = usize::from(u16::from_be_bytes([rest[16], rest[17]]));
        if len == 0 || len > MAX_CREDENTIAL_ID || rest.len() < 18 + len {
            return Err(WebauthnError::Malformed("credential id"));
        }
        let id = rest[18..18 + len].to_vec();
        rest = &rest[18 + len..];
        let value: Value = coset::cbor::de::from_reader(&mut rest)
            .map_err(|_| WebauthnError::Malformed("public key"))?;
        let key =
            CoseKey::from_cbor_value(value).map_err(|_| WebauthnError::Malformed("public key"))?;
        Some((id, key))
    };
    if credential.is_some() != registering {
        return Err(WebauthnError::AuthenticatorData(if registering {
            "no credential"
        } else {
            "a credential where none belongs"
        }));
    }
    if flags & EXTENSIONS != 0 {
        let _extensions: Value = coset::cbor::de::from_reader(&mut rest)
            .map_err(|_| WebauthnError::Malformed("extensions"))?;
    }
    if !rest.is_empty() {
        return Err(WebauthnError::Malformed("authenticator data"));
    }
    Ok(AuthData {
        flags,
        sign_count,
        credential,
    })
}

enum Verifier {
    Es256(Vec<u8>),
    Ed25519(Vec<u8>),
    Rs256 { n: Vec<u8>, e: Vec<u8> },
}

fn verifier(key: &CoseKey) -> Result<Verifier, WebauthnError> {
    let bytes = |label: i64| {
        key.params.iter().find_map(|(l, v)| match (l, v) {
            (Label::Int(i), Value::Bytes(b)) if *i == label => Some(b.clone()),
            _ => None,
        })
    };
    let int = |label: i64| {
        key.params.iter().find_map(|(l, v)| match (l, v) {
            (Label::Int(i), Value::Integer(n)) if *i == label => Some(i128::from(*n)),
            _ => None,
        })
    };
    let Some(RegisteredLabelWithPrivate::Assigned(alg)) = &key.alg else {
        return Err(WebauthnError::UnsupportedKey("no algorithm"));
    };
    match (&key.kty, alg) {
        (KeyType::Assigned(iana::KeyType::EC2), iana::Algorithm::ES256) => {
            if int(iana::Ec2KeyParameter::Crv as i64) != Some(iana::EllipticCurve::P_256 as i128) {
                return Err(WebauthnError::UnsupportedKey("curve"));
            }
            let (Some(x), Some(y)) = (
                bytes(iana::Ec2KeyParameter::X as i64),
                bytes(iana::Ec2KeyParameter::Y as i64),
            ) else {
                return Err(WebauthnError::Malformed("public key"));
            };
            if x.len() != 32 || y.len() != 32 {
                return Err(WebauthnError::Malformed("public key"));
            }
            let mut point = Vec::with_capacity(65);
            point.push(4);
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            Ok(Verifier::Es256(point))
        }
        (
            KeyType::Assigned(iana::KeyType::OKP),
            iana::Algorithm::EdDSA | iana::Algorithm::Ed25519,
        ) => {
            if int(iana::OkpKeyParameter::Crv as i64) != Some(iana::EllipticCurve::Ed25519 as i128)
            {
                return Err(WebauthnError::UnsupportedKey("curve"));
            }
            match bytes(iana::OkpKeyParameter::X as i64) {
                Some(x) if x.len() == 32 => Ok(Verifier::Ed25519(x)),
                _ => Err(WebauthnError::Malformed("public key")),
            }
        }
        (KeyType::Assigned(iana::KeyType::RSA), iana::Algorithm::RS256) => {
            let (Some(n), Some(e)) = (
                bytes(iana::RsaKeyParameter::N as i64),
                bytes(iana::RsaKeyParameter::E as i64),
            ) else {
                return Err(WebauthnError::Malformed("public key"));
            };
            let strip = |v: Vec<u8>| v.into_iter().skip_while(|b| *b == 0).collect::<Vec<_>>();
            Ok(Verifier::Rs256 {
                n: strip(n),
                e: strip(e),
            })
        }
        _ => Err(WebauthnError::UnsupportedKey("algorithm")),
    }
}

/// A software authenticator that answers as a browser would, for tests (spec 044 A-H23-16).
#[cfg(any(test, feature = "soft-authenticator"))]
pub mod soft {
    #![allow(
        clippy::expect_used,
        clippy::missing_panics_doc,
        reason = "test support: a key that cannot be made means a broken test machine"
    )]

    use coset::cbor::value::Value;
    use coset::{CborSerializable as _, CoseKeyBuilder, iana};
    use ring::digest::{SHA256, digest};
    use ring::rand::SystemRandom;
    use ring::signature::{
        ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair as _,
    };
    use serde_json::json;

    use super::{ATTESTED, USER_PRESENT, USER_VERIFIED, b64url};

    enum Key {
        Es256(EcdsaKeyPair),
        Ed25519(Ed25519KeyPair),
    }

    /// One passkey held in memory.
    pub struct Authenticator {
        key: Key,
        credential_id: Vec<u8>,
        counter: u32,
        rng: SystemRandom,
    }

    impl Authenticator {
        /// A P-256 (ES256) passkey that counts its signatures.
        #[must_use]
        pub fn es256() -> Self {
            let rng = SystemRandom::new();
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
                .expect("a P-256 key");
            let key =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
                    .expect("a P-256 key");
            Self::with(Key::Es256(key), rng)
        }

        /// An Ed25519 (`EdDSA`) passkey that keeps no counter, as synced passkeys do.
        #[must_use]
        pub fn ed25519() -> Self {
            let rng = SystemRandom::new();
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("an Ed25519 key");
            let key = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("an Ed25519 key");
            Self::with(Key::Ed25519(key), rng)
        }

        fn with(key: Key, rng: SystemRandom) -> Self {
            let credential_id: [u8; 16] = ring::rand::generate(&rng).expect("random").expose();
            Self {
                key,
                credential_id: credential_id.to_vec(),
                counter: 0,
                rng,
            }
        }

        /// The credential id, base64url.
        #[must_use]
        pub fn id(&self) -> String {
            b64url(&self.credential_id)
        }

        /// Sets the signature counter (to play a copied authenticator).
        pub fn set_counter(&mut self, counter: u32) {
            self.counter = counter;
        }

        fn cose_key(&self) -> Vec<u8> {
            let key = match &self.key {
                Key::Es256(k) => {
                    let point = k.public_key().as_ref();
                    CoseKeyBuilder::new_ec2_pub_key(
                        iana::EllipticCurve::P_256,
                        point[1..33].to_vec(),
                        point[33..65].to_vec(),
                    )
                    .algorithm(iana::Algorithm::ES256)
                    .build()
                }
                Key::Ed25519(k) => CoseKeyBuilder::new_okp_key()
                    .algorithm(iana::Algorithm::EdDSA)
                    .param(
                        iana::OkpKeyParameter::Crv as i64,
                        Value::from(iana::EllipticCurve::Ed25519 as u64),
                    )
                    .param(
                        iana::OkpKeyParameter::X as i64,
                        Value::Bytes(k.public_key().as_ref().to_vec()),
                    )
                    .build(),
            };
            key.to_vec().expect("a COSE key")
        }

        fn counts(&self) -> bool {
            matches!(self.key, Key::Es256(_))
        }

        /// Answers `navigator.credentials.create()` as the browser's JSON
        /// (`PublicKeyCredential.toJSON()`), with a `none` attestation.
        #[must_use]
        pub fn create(&mut self, rp_id: &str, origin: &str, challenge: &str) -> serde_json::Value {
            let client = json!({
                "type": "webauthn.create",
                "challenge": challenge,
                "origin": origin,
                "crossOrigin": false,
            })
            .to_string();
            let mut auth = digest(&SHA256, rp_id.as_bytes()).as_ref().to_vec();
            auth.push(USER_PRESENT | USER_VERIFIED | ATTESTED);
            auth.extend_from_slice(&self.counter.to_be_bytes());
            auth.extend_from_slice(&[0; 16]);
            let len = u16::try_from(self.credential_id.len()).expect("a short id");
            auth.extend_from_slice(&len.to_be_bytes());
            auth.extend_from_slice(&self.credential_id);
            auth.extend_from_slice(&self.cose_key());
            let object = Value::Map(vec![
                (Value::Text("fmt".into()), Value::Text("none".into())),
                (Value::Text("attStmt".into()), Value::Map(vec![])),
                (Value::Text("authData".into()), Value::Bytes(auth)),
            ]);
            let mut bytes = Vec::new();
            coset::cbor::ser::into_writer(&object, &mut bytes).expect("CBOR");
            json!({
                "id": self.id(),
                "rawId": self.id(),
                "type": "public-key",
                "authenticatorAttachment": "platform",
                "clientExtensionResults": {},
                "response": {
                    "clientDataJSON": b64url(client.as_bytes()),
                    "attestationObject": b64url(&bytes),
                    "transports": ["internal"],
                },
            })
        }

        /// Answers `navigator.credentials.get()` as the browser's JSON, signing with the key.
        #[must_use]
        pub fn get(&mut self, rp_id: &str, origin: &str, challenge: &str) -> serde_json::Value {
            if self.counts() {
                self.counter += 1;
            }
            let client = json!({
                "type": "webauthn.get",
                "challenge": challenge,
                "origin": origin,
                "crossOrigin": false,
            })
            .to_string();
            let mut auth = digest(&SHA256, rp_id.as_bytes()).as_ref().to_vec();
            auth.push(USER_PRESENT | USER_VERIFIED);
            auth.extend_from_slice(&self.counter.to_be_bytes());
            let mut signed = auth.clone();
            signed.extend_from_slice(digest(&SHA256, client.as_bytes()).as_ref());
            let signature = match &self.key {
                Key::Es256(k) => k
                    .sign(&self.rng, &signed)
                    .expect("a signature")
                    .as_ref()
                    .to_vec(),
                Key::Ed25519(k) => k.sign(&signed).as_ref().to_vec(),
            };
            json!({
                "id": self.id(),
                "rawId": self.id(),
                "type": "public-key",
                "clientExtensionResults": {},
                "response": {
                    "clientDataJSON": b64url(client.as_bytes()),
                    "authenticatorData": b64url(&auth),
                    "signature": b64url(&signature),
                    "userHandle": null,
                },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use coset::cbor::value::Value;
    use coset::{CborSerializable as _, CoseKeyBuilder, iana};
    use ring::digest::{SHA256, digest};
    use ring::signature::{Ed25519KeyPair, KeyPair as _};

    use super::soft::Authenticator;
    use super::{
        ATTESTED, EXTENSIONS, RelyingParty, USER_PRESENT, WebauthnError, b64url, from_b64url,
        verify_assertion, verify_registration,
    };

    fn rp() -> RelyingParty {
        RelyingParty::from_public_url("https://one.example.com/app").unwrap()
    }

    fn field(v: &serde_json::Value, name: &str) -> Vec<u8> {
        from_b64url(v["response"][name].as_str().unwrap(), "test").unwrap()
    }

    #[test]
    fn the_relying_party_is_the_public_urls_host_and_origin() {
        assert_eq!(
            rp(),
            RelyingParty {
                id: "one.example.com".into(),
                origin: "https://one.example.com".into()
            }
        );
        let local = RelyingParty::from_public_url("http://localhost:8970").unwrap();
        assert_eq!(local.id, "localhost");
        assert_eq!(local.origin, "http://localhost:8970");
        assert_eq!(
            RelyingParty::from_public_url("https://One.Example.com:443")
                .unwrap()
                .origin,
            "https://one.example.com"
        );
        assert_eq!(RelyingParty::from_public_url("http://127.0.0.1:8970"), None);
        assert_eq!(RelyingParty::from_public_url("http://[::1]:8970"), None);
        assert_eq!(RelyingParty::from_public_url("one.example.com"), None);
    }

    #[test]
    fn a_software_passkey_registers_and_signs_with_either_key() {
        let rp = rp();
        for mut passkey in [Authenticator::es256(), Authenticator::ed25519()] {
            let challenge = b"registration challenge, 32 bytes";
            let made = passkey.create(&rp.id, &rp.origin, &b64url(challenge));
            let registered = verify_registration(
                &rp,
                challenge,
                &field(&made, "clientDataJSON"),
                &field(&made, "attestationObject"),
            )
            .unwrap();
            assert_eq!(b64url(&registered.credential_id), passkey.id());
            assert!(registered.user_verified);
            assert_eq!(registered.sign_count, 0);

            let challenge = b"assertion challenge";
            let used = passkey.get(&rp.id, &rp.origin, &b64url(challenge));
            let check = |challenge: &[u8], rp: &RelyingParty, signature: &[u8]| {
                verify_assertion(
                    rp,
                    challenge,
                    &registered.public_key,
                    &field(&used, "clientDataJSON"),
                    &field(&used, "authenticatorData"),
                    signature,
                )
            };
            let signature = field(&used, "signature");
            let asserted = check(challenge, &rp, &signature).unwrap();
            assert!(asserted.user_verified);
            assert_eq!(
                check(b"another", &rp, &signature),
                Err(WebauthnError::ClientData("another challenge"))
            );
            let elsewhere = RelyingParty {
                id: rp.id.clone(),
                origin: "https://evil.example.net".into(),
            };
            assert_eq!(
                check(challenge, &elsewhere, &signature),
                Err(WebauthnError::ClientData("another origin"))
            );
            let other_id = RelyingParty {
                id: "example.com".into(),
                origin: rp.origin.clone(),
            };
            assert_eq!(
                check(challenge, &other_id, &signature),
                Err(WebauthnError::AuthenticatorData("another relying party"))
            );
            let mut forged = signature.clone();
            let last = forged.len() - 1;
            forged[last] ^= 1;
            assert_eq!(
                check(challenge, &rp, &forged),
                Err(WebauthnError::Signature)
            );
            // A registration's answer is not an assertion's, nor the other way round.
            assert_eq!(
                verify_registration(
                    &rp,
                    challenge,
                    &field(&used, "clientDataJSON"),
                    &field(&made, "attestationObject"),
                ),
                Err(WebauthnError::ClientData("another ceremony"))
            );
        }
    }

    /// Hand-built bytes, laid out as `WebAuthn` §6.1 and §6.5 give them, with a fixed Ed25519 key
    /// (RFC 8032 §7.1 test 1): the parser reads what the specification writes, not what the
    /// software authenticator happens to write.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one registration and one assertion, byte by byte"
    )]
    fn hand_built_authenticator_data_reads_as_the_specification_lays_it_out() {
        let rp = rp();
        let seed = hex::decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
            .unwrap();
        let key = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        assert_eq!(
            hex::encode(key.public_key().as_ref()),
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        );
        let cose = CoseKeyBuilder::new_okp_key()
            .algorithm(iana::Algorithm::EdDSA)
            .param(-1, Value::from(6_u64))
            .param(-2, Value::Bytes(key.public_key().as_ref().to_vec()))
            .build()
            .to_vec()
            .unwrap();
        let rp_hash = digest(&SHA256, b"one.example.com");
        let client = br#"{"type":"webauthn.create","challenge":"AAEC","origin":"https://one.example.com","crossOrigin":false,"other_keys_can_be_added_here":"do not compare clientDataJSON against a template"}"#;

        // Registration: flags UP|AT|ED, counter 7, a zero AAGUID, a 4-byte id, the key, and an
        // extensions map ({"credProtect": 2}) that must be read past, not taken for the key.
        let mut auth = rp_hash.as_ref().to_vec();
        auth.push(USER_PRESENT | ATTESTED | EXTENSIONS);
        auth.extend_from_slice(&[0, 0, 0, 7]);
        auth.extend_from_slice(&[0; 16]);
        auth.extend_from_slice(&[0, 4, 0xca, 0xfe, 0xba, 0xbe]);
        auth.extend_from_slice(&cose);
        auth.extend_from_slice(&[0xa1, 0x6b]);
        auth.extend_from_slice(b"credProtect");
        auth.push(0x02);
        let object = |auth: &[u8]| {
            let mut bytes = Vec::new();
            coset::cbor::ser::into_writer(
                &Value::Map(vec![
                    (Value::Text("fmt".into()), Value::Text("packed".into())),
                    (
                        Value::Text("attStmt".into()),
                        Value::Map(vec![(Value::Text("alg".into()), Value::from(-8_i64))]),
                    ),
                    (Value::Text("authData".into()), Value::Bytes(auth.to_vec())),
                ]),
                &mut bytes,
            )
            .unwrap();
            bytes
        };
        let registered = verify_registration(&rp, &[0, 1, 2], client, &object(&auth)).unwrap();
        assert_eq!(registered.credential_id, [0xca, 0xfe, 0xba, 0xbe]);
        assert_eq!(registered.sign_count, 7);
        assert!(!registered.user_verified);

        // One byte too many, and the user not present, are refused.
        let mut long = auth.clone();
        long.push(0);
        assert_eq!(
            verify_registration(&rp, &[0, 1, 2], client, &object(&long)),
            Err(WebauthnError::Malformed("authenticator data"))
        );
        let mut absent = auth.clone();
        absent[32] &= !USER_PRESENT;
        assert_eq!(
            verify_registration(&rp, &[0, 1, 2], client, &object(&absent)),
            Err(WebauthnError::AuthenticatorData("the user was not present"))
        );
        // A key of another algorithm (ES384) is not taken.
        let es384 =
            CoseKeyBuilder::new_ec2_pub_key(iana::EllipticCurve::P_384, vec![1; 48], vec![2; 48])
                .algorithm(iana::Algorithm::ES384)
                .build()
                .to_vec()
                .unwrap();
        let mut other = auth[..37 + 16 + 6].to_vec();
        other[32] = USER_PRESENT | ATTESTED;
        other.extend_from_slice(&es384);
        assert_eq!(
            verify_registration(&rp, &[0, 1, 2], client, &object(&other)),
            Err(WebauthnError::UnsupportedKey("algorithm"))
        );

        // Assertion: UP, counter 8, signed over authenticatorData || SHA-256(clientDataJSON).
        let client =
            br#"{"type":"webauthn.get","challenge":"AwQF","origin":"https://one.example.com"}"#;
        let mut auth = rp_hash.as_ref().to_vec();
        auth.push(USER_PRESENT);
        auth.extend_from_slice(&[0, 0, 0, 8]);
        let mut signed = auth.clone();
        signed.extend_from_slice(digest(&SHA256, client).as_ref());
        let signature = key.sign(&signed);
        let asserted = verify_assertion(
            &rp,
            &[3, 4, 5],
            &registered.public_key,
            client,
            &auth,
            signature.as_ref(),
        )
        .unwrap();
        assert_eq!(asserted.sign_count, 8);
        let framed = br#"{"type":"webauthn.get","challenge":"AwQF","origin":"https://one.example.com","crossOrigin":true}"#;
        assert_eq!(
            verify_assertion(
                &rp,
                &[3, 4, 5],
                &registered.public_key,
                framed,
                &auth,
                signature.as_ref()
            ),
            Err(WebauthnError::ClientData("a cross-origin frame"))
        );
    }
}
