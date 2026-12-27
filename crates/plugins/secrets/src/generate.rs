//! Generated values (spec 030 / H09 decision 14): made once, from the operating system's CSPRNG
//! (`ring::rand::SystemRandom`), when the variable is created, and stored as a secret. Nothing
//! regenerates a value implicitly; `variables.rotate` makes a new one.
//!
//! This module is pure: it describes generators and makes values. Storing them, their siblings
//! (`<NAME>_PUBLIC`, `<NAME>_PASSWORD`) and rotation are `crate::ops`'s.

use base64::Engine as _;
use ever_one_core::OneError;
use ever_one_secrets_api::{MAX_VALUE_BYTES, SecretValue};
use ring::rand::{SecureRandom as _, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// What a generator makes (the variable's `generator` column; never a value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Generator {
    /// A password: `length` 8–128 (32) from `alnum` (default), `ascii_printable` or `hex`.
    Password {
        #[serde(default = "thirty_two")]
        length: usize,
        #[serde(default)]
        charset: Charset,
    },
    /// `bytes` (32) random bytes as lower-case hex.
    Hex {
        #[serde(default = "thirty_two")]
        bytes: usize,
    },
    /// `bytes` (32) random bytes as base64 (`url_safe`: the URL-safe alphabet, no padding).
    Base64 {
        #[serde(default = "thirty_two")]
        bytes: usize,
        #[serde(default)]
        url_safe: bool,
    },
    /// A random (version 4) UUID.
    Uuid,
    /// A ULID.
    Ulid,
    /// A key pair: the private key (PKCS#8 PEM) is the variable, the public key a sibling
    /// `<NAME>_PUBLIC` plain variable.
    Keypair {
        #[serde(default)]
        algorithm: KeyAlgorithm,
    },
    /// An `htpasswd` line (`user:$2b$…`, bcrypt) for HTTP basic authentication; the password
    /// people sign in with is a sibling secret, `<NAME>_PASSWORD`.
    Htpasswd { user: String },
    /// A user name: `prefix`, then `length` (12) random lower-case letters and digits starting
    /// with a letter; with `lowercase: false` (the default) that first letter is a capital
    /// (`lowercase: true` is for services that refuse capitals).
    Username {
        #[serde(default)]
        prefix: String,
        #[serde(default = "twelve")]
        length: usize,
        #[serde(default)]
        lowercase: bool,
    },
    /// A token signed (HS256) with another secret or generated variable of the same place:
    /// `secret` is that variable's name, `claims` the token's body (`iat` is added when absent).
    /// What some services expect next to their signing secret.
    Jwt {
        secret: String,
        #[serde(default)]
        claims: Map<String, Value>,
        #[serde(default)]
        alg: JwtAlgorithm,
    },
}

const fn thirty_two() -> usize {
    32
}

const fn twelve() -> usize {
    12
}

/// A password's alphabet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Charset {
    /// `A–Z a–z 0–9`.
    #[default]
    Alnum,
    /// Printable ASCII without the space.
    AsciiPrintable,
    /// `0–9 a–f`.
    Hex,
}

/// A key pair's algorithm.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum KeyAlgorithm {
    /// Ed25519 (the default).
    #[default]
    #[serde(rename = "ed25519")]
    Ed25519,
    /// ECDSA P-256.
    #[serde(rename = "p256")]
    P256,
    /// RSA, 2048 bits.
    #[serde(rename = "rsa-2048")]
    Rsa2048,
    /// RSA, 4096 bits.
    #[serde(rename = "rsa-4096")]
    Rsa4096,
}

/// A token's signature algorithm.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum JwtAlgorithm {
    /// HMAC with SHA-256.
    #[default]
    #[serde(rename = "HS256")]
    Hs256,
}

/// What a generated variable's sibling holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SiblingKind {
    /// A key pair's public key: a plain variable, `<NAME>_PUBLIC`.
    Public,
    /// An htpasswd line's password: a secret, `<NAME>_PASSWORD`.
    Password,
}

impl SiblingKind {
    /// The sibling's name for a variable called `name`.
    pub(crate) fn name(self, name: &str) -> String {
        match self {
            Self::Public => format!("{name}_PUBLIC"),
            Self::Password => format!("{name}_PASSWORD"),
        }
    }
}

/// A generated value and, for some generators, its sibling's.
pub(crate) struct Generated {
    pub(crate) value: SecretValue,
    pub(crate) sibling: Option<(SiblingKind, SecretValue)>,
}

/// The most a token's claims may hold (they are stored with the variable, in the clear).
const MAX_CLAIMS_BYTES: usize = 4 * 1024;

impl Generator {
    /// Parses and checks a generator (decision 14's bounds).
    ///
    /// # Errors
    /// [`OneError::Invalid`] naming what is out of bounds.
    pub(crate) fn parse(value: &Value) -> Result<Self, OneError> {
        let g: Self = serde_json::from_value(value.clone())
            .map_err(|e| OneError::invalid(format!("invalid-generator: {e}")))?;
        let bad = |why: &str| Err(OneError::invalid(format!("invalid-generator: {why}")));
        match &g {
            Self::Password { length, .. } if !(8..=128).contains(length) => {
                bad("a password is 8 to 128 characters")
            }
            Self::Hex { bytes } | Self::Base64 { bytes, .. } if !(8..=512).contains(bytes) => {
                bad("random bytes are 8 to 512")
            }
            Self::Htpasswd { user }
                if user.is_empty()
                    || user.len() > 64
                    || user.contains(':')
                    || user.chars().any(char::is_control) =>
            {
                bad("an htpasswd user is 1 to 64 characters, without `:`")
            }
            Self::Username { prefix, length, .. }
                if !(4..=64).contains(length)
                    || prefix.len() > 32
                    || !prefix
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
            {
                bad(
                    "a user name is 4 to 64 random characters after a prefix of at most 32 \
                     letters, digits or `_`",
                )
            }
            Self::Jwt { secret, claims, .. } => {
                if !ever_one_secrets_api::valid_variable_name(secret) {
                    return bad("`secret` names a variable of the same place");
                }
                let size = serde_json::to_string(claims).map_or(usize::MAX, |s| s.len());
                if size > MAX_CLAIMS_BYTES {
                    return bad("a token's claims are at most 4 KiB");
                }
                Ok(g)
            }
            _ => Ok(g),
        }
    }

    /// The variable whose value signs this generator's token.
    pub(crate) fn signing_secret(&self) -> Option<&str> {
        match self {
            Self::Jwt { secret, .. } => Some(secret),
            _ => None,
        }
    }

    /// Makes a value. `signing` is the value of [`Generator::signing_secret`]'s variable.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a token without its signing secret, or one too large to store;
    /// the CSPRNG or a key generator failing (never expected).
    pub(crate) fn generate(
        &self,
        signing: Option<&SecretValue>,
        now: time::OffsetDateTime,
    ) -> Result<Generated, OneError> {
        let alone = |value: String| Generated {
            value: SecretValue::new(value),
            sibling: None,
        };
        let made = match self {
            Self::Password { length, charset } => alone(from_alphabet(
                match charset {
                    Charset::Alnum => ALNUM,
                    Charset::AsciiPrintable => PRINTABLE,
                    Charset::Hex => HEX,
                },
                *length,
            )?),
            Self::Hex { bytes } => alone(hex::encode(random(*bytes)?)),
            Self::Base64 { bytes, url_safe } => {
                let raw = random(*bytes)?;
                alone(if *url_safe {
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
                } else {
                    base64::engine::general_purpose::STANDARD.encode(raw)
                })
            }
            Self::Uuid => {
                let mut b = random(16)?;
                // Version 4, variant 1 (RFC 9562).
                b[6] = (b[6] & 0x0f) | 0x40;
                b[8] = (b[8] & 0x3f) | 0x80;
                let h = hex::encode(&b);
                alone(format!(
                    "{}-{}-{}-{}-{}",
                    &h[0..8],
                    &h[8..12],
                    &h[12..16],
                    &h[16..20],
                    &h[20..32]
                ))
            }
            Self::Ulid => alone(ulid::Ulid::new().to_string()),
            Self::Keypair { algorithm } => keypair(*algorithm)?,
            Self::Htpasswd { user } => {
                let password = from_alphabet(ALNUM, 24)?;
                let hash = bcrypt::hash(&password, 10)
                    .map_err(|e| OneError::Internal(format!("secrets: bcrypt: {e}")))?;
                Generated {
                    value: SecretValue::new(format!("{user}:{hash}")),
                    sibling: Some((SiblingKind::Password, SecretValue::new(password))),
                }
            }
            Self::Username {
                prefix,
                length,
                lowercase,
            } => {
                let mut tail = from_alphabet(LOWER, 1)?;
                tail.push_str(&from_alphabet(LOWER_ALNUM, length - 1)?);
                if !lowercase {
                    tail[..1].make_ascii_uppercase();
                }
                alone(format!("{prefix}{tail}"))
            }
            Self::Jwt { claims, alg, .. } => {
                let Some(key) = signing else {
                    return Err(OneError::invalid(
                        "invalid-generator: the token's signing secret has no value",
                    ));
                };
                alone(jwt(claims, *alg, key, now)?)
            }
        };
        if made.value.expose().len() > MAX_VALUE_BYTES {
            return Err(OneError::invalid(
                "invalid-generator: the value is larger than 64 KiB",
            ));
        }
        Ok(made)
    }
}

const ALNUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const LOWER_ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
const LOWER: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
const HEX: &[u8] = b"0123456789abcdef";
const PRINTABLE: &[u8] = b"!\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";

fn random(n: usize) -> Result<Vec<u8>, OneError> {
    let mut out = vec![0u8; n];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| OneError::internal("the system random source failed"))?;
    Ok(out)
}

/// `n` characters drawn uniformly from `alphabet` (rejection sampling: no modulo bias).
fn from_alphabet(alphabet: &[u8], n: usize) -> Result<String, OneError> {
    let len = alphabet.len();
    // The largest multiple of `len` a byte can hold: bytes at or above it are drawn again.
    let limit = 256 - (256 % len);
    let mut out = String::with_capacity(n);
    while out.len() < n {
        for b in random(n.saturating_mul(2).max(16))? {
            let b = usize::from(b);
            if b < limit {
                out.push(char::from(alphabet[b % len]));
                if out.len() == n {
                    break;
                }
            }
        }
    }
    Ok(out)
}

fn pem(label: &str, der: &[u8]) -> String {
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in body.as_bytes().chunks(64) {
        out.push_str(&String::from_utf8_lossy(chunk));
        out.push('\n');
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

fn keypair(algorithm: KeyAlgorithm) -> Result<Generated, OneError> {
    use ring::signature::KeyPair as _;
    let rng = SystemRandom::new();
    let fail = |what: &str| OneError::Internal(format!("secrets: generating a {what} key pair"));
    let (private, public) = match algorithm {
        KeyAlgorithm::Ed25519 => {
            let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)
                .map_err(|_| fail("ed25519"))?;
            let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
                .map_err(|_| fail("ed25519"))?;
            (
                pem("PRIVATE KEY", pkcs8.as_ref()),
                // The raw 32-byte public key, as hex.
                hex::encode(pair.public_key().as_ref()),
            )
        }
        KeyAlgorithm::P256 => {
            let alg = &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING;
            let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng)
                .map_err(|_| fail("p256"))?;
            let pair = ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng)
                .map_err(|_| fail("p256"))?;
            (
                pem("PRIVATE KEY", pkcs8.as_ref()),
                // The uncompressed point (SEC 1), as hex.
                hex::encode(pair.public_key().as_ref()),
            )
        }
        KeyAlgorithm::Rsa2048 | KeyAlgorithm::Rsa4096 => {
            use aws_lc_rs::encoding::AsDer as _;
            use aws_lc_rs::signature::KeyPair as _;
            let size = if algorithm == KeyAlgorithm::Rsa2048 {
                aws_lc_rs::rsa::KeySize::Rsa2048
            } else {
                aws_lc_rs::rsa::KeySize::Rsa4096
            };
            let pair = aws_lc_rs::rsa::KeyPair::generate(size).map_err(|_| fail("rsa"))?;
            let pkcs8: aws_lc_rs::encoding::Pkcs8V1Der<'_> =
                pair.as_der().map_err(|_| fail("rsa"))?;
            let public: aws_lc_rs::encoding::PublicKeyX509Der<'_> =
                pair.public_key().as_der().map_err(|_| fail("rsa"))?;
            (
                pem("PRIVATE KEY", pkcs8.as_ref()),
                pem("PUBLIC KEY", public.as_ref()),
            )
        }
    };
    Ok(Generated {
        value: SecretValue::new(private),
        sibling: Some((SiblingKind::Public, SecretValue::new(public))),
    })
}

/// A compact JWS: `base64url(header).base64url(claims).base64url(signature)`.
fn jwt(
    claims: &Map<String, Value>,
    alg: JwtAlgorithm,
    key: &SecretValue,
    now: time::OffsetDateTime,
) -> Result<String, OneError> {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let JwtAlgorithm::Hs256 = alg;
    let mut body = claims.clone();
    body.entry("iat")
        .or_insert_with(|| Value::from(now.unix_timestamp()));
    let header = b64.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = b64.encode(serde_json::to_vec(&body).map_err(OneError::internal)?);
    let signing_input = format!("{header}.{payload}");
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key.expose().as_bytes());
    let signature = ring::hmac::sign(&key, signing_input.as_bytes());
    Ok(format!(
        "{signing_input}.{}",
        b64.encode(signature.as_ref())
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use base64::Engine as _;
    use ever_one_secrets_api::SecretValue;
    use serde_json::{Value, json};

    use super::{Generator, SiblingKind};

    fn make(spec: &Value) -> String {
        Generator::parse(spec)
            .unwrap()
            .generate(None, time::OffsetDateTime::UNIX_EPOCH)
            .unwrap()
            .value
            .expose()
            .to_owned()
    }

    /// Decision 14: lengths, alphabets and bounds.
    #[test]
    fn values_have_the_asked_shape() {
        let password = make(&json!({ "type": "password" }));
        assert_eq!(password.len(), 32);
        assert!(password.bytes().all(|b| b.is_ascii_alphanumeric()));
        let long =
            make(&json!({ "type": "password", "length": 128, "charset": "ascii_printable" }));
        assert_eq!(long.len(), 128);
        assert!(long.bytes().all(|b| b.is_ascii_graphic()));
        let hex_password = make(&json!({ "type": "password", "length": 8, "charset": "hex" }));
        assert!(hex_password.bytes().all(|b| b.is_ascii_hexdigit()) && hex_password.len() == 8);
        assert_eq!(make(&json!({ "type": "hex" })).len(), 64);
        assert_eq!(make(&json!({ "type": "hex", "bytes": 16 })).len(), 32);
        let b64 = make(&json!({ "type": "base64" }));
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&b64)
                .unwrap()
                .len(),
            32
        );
        let url = make(&json!({ "type": "base64", "bytes": 33, "url_safe": true }));
        assert!(!url.contains(['+', '/', '=']));
        let uuid = make(&json!({ "type": "uuid" }));
        assert_eq!(uuid.len(), 36);
        assert_eq!(&uuid[14..15], "4", "version 4: {uuid}");
        assert!(matches!(&uuid[19..20], "8" | "9" | "a" | "b"), "{uuid}");
        assert_eq!(make(&json!({ "type": "ulid" })).len(), 26);

        for bad in [
            json!({ "type": "password", "length": 7 }),
            json!({ "type": "password", "length": 129 }),
            json!({ "type": "password", "charset": "emoji" }),
            json!({ "type": "hex", "bytes": 4 }),
            json!({ "type": "base64", "bytes": 513 }),
            json!({ "type": "htpasswd", "user": "a:b" }),
            json!({ "type": "htpasswd", "user": "" }),
            json!({ "type": "username", "length": 3 }),
            json!({ "type": "username", "prefix": "bad prefix" }),
            json!({ "type": "keypair", "algorithm": "dsa" }),
            json!({ "type": "jwt", "secret": "not a name" }),
            json!({ "type": "jwt", "secret": "KEY", "alg": "none" }),
            json!({ "type": "jwt", "secret": "KEY", "claims": { "big": "x".repeat(5000) } }),
            json!({ "type": "password", "extra": true }),
            json!({ "type": "dice" }),
        ] {
            assert!(Generator::parse(&bad).is_err(), "{bad}");
        }
    }

    /// Values are random: a thousand passwords are a thousand different ones, and every
    /// character of the alphabet turns up (a stuck or biased generator would not pass).
    #[test]
    fn values_do_not_repeat() {
        let mut seen = BTreeSet::new();
        let mut characters = BTreeSet::new();
        for _ in 0..1000 {
            let value = make(&json!({ "type": "password", "length": 16 }));
            characters.extend(value.bytes());
            assert!(seen.insert(value));
        }
        assert_eq!(characters.len(), 62, "all of A–Z a–z 0–9");
    }

    /// H22's `username.lowercase`: a letter first, no capitals when asked.
    #[test]
    fn user_names_start_with_a_letter() {
        for _ in 0..200 {
            let name = make(&json!({ "type": "username", "prefix": "app_" }));
            assert_eq!(name.len(), 16);
            assert!(name.starts_with("app_"));
            assert!(name.as_bytes()[4].is_ascii_uppercase(), "{name}");
            let lower = make(&json!({ "type": "username", "lowercase": true, "length": 8 }));
            assert_eq!(lower.len(), 8);
            assert!(lower.as_bytes()[0].is_ascii_lowercase(), "{lower}");
            assert!(
                lower
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
                "{lower}"
            );
        }
    }

    /// A key pair's public half goes to the sibling; the private half is PKCS#8 PEM.
    #[test]
    fn key_pairs_split_into_the_variable_and_its_public_sibling() {
        for (algorithm, public_is_pem) in [("ed25519", false), ("p256", false), ("rsa-2048", true)]
        {
            let g =
                Generator::parse(&json!({ "type": "keypair", "algorithm": algorithm })).unwrap();
            let made = g.generate(None, time::OffsetDateTime::UNIX_EPOCH).unwrap();
            assert!(
                made.value
                    .expose()
                    .starts_with("-----BEGIN PRIVATE KEY-----\n"),
                "{algorithm}"
            );
            assert!(made.value.expose().ends_with("-----END PRIVATE KEY-----\n"));
            let (kind, public) = made.sibling.unwrap();
            assert_eq!(kind, SiblingKind::Public);
            assert_eq!(
                public.expose().starts_with("-----BEGIN PUBLIC KEY-----\n"),
                public_is_pem,
                "{algorithm}"
            );
            assert!(!made.value.expose().contains(public.expose()));
        }
        assert_eq!(
            SiblingKind::Public.name("SIGNING_KEY"),
            "SIGNING_KEY_PUBLIC"
        );
    }

    /// An htpasswd line checks against its sibling password (and against no other).
    #[test]
    fn htpasswd_lines_verify_with_their_password() {
        let g = Generator::parse(&json!({ "type": "htpasswd", "user": "admin" })).unwrap();
        let made = g.generate(None, time::OffsetDateTime::UNIX_EPOCH).unwrap();
        let (kind, password) = made.sibling.unwrap();
        assert_eq!(kind, SiblingKind::Password);
        let (user, hash) = made.value.expose().split_once(':').unwrap();
        assert_eq!(user, "admin");
        assert!(bcrypt::verify(password.expose(), hash).unwrap());
        assert!(!bcrypt::verify("something else", hash).unwrap());
        assert_eq!(SiblingKind::Password.name("BASIC"), "BASIC_PASSWORD");
    }

    /// A token verifies with its signing secret (and with no other), and carries its claims.
    #[test]
    fn tokens_are_signed_with_the_named_secret() {
        let g = Generator::parse(
            &json!({ "type": "jwt", "secret": "JWT_SECRET", "claims": { "role": "anon" } }),
        )
        .unwrap();
        assert_eq!(g.signing_secret(), Some("JWT_SECRET"));
        assert!(
            g.generate(None, time::OffsetDateTime::UNIX_EPOCH).is_err(),
            "no secret, no token"
        );
        let key = SecretValue::new("0123456789abcdef0123456789abcdef");
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let token = g.generate(Some(&key), now).unwrap();
        let token = token.value.expose();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let body: Value = serde_json::from_slice(&b64.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(body, json!({ "role": "anon", "iat": 1_800_000_000 }));
        let signed = format!("{}.{}", parts[0], parts[1]);
        let verify = |secret: &str| {
            ring::hmac::verify(
                &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes()),
                signed.as_bytes(),
                &b64.decode(parts[2]).unwrap(),
            )
            .is_ok()
        };
        assert!(verify(key.expose()));
        assert!(!verify("another secret"), "the control");
    }
}
