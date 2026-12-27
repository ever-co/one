//! `webpush`: one of a person's browsers (spec 038 / H17). A device is a
//! personal channel: its push service endpoint and the floor of what it is sent (`min_severity`)
//! are its configuration, the subscription's keys (`p256dh`, `auth`) its secret fields. The
//! `notifications` plugin adds the installation's VAPID key to the configuration of each send
//! (`vapid_public`, `vapid_subject`, the secret `vapid_private`).
//!
//! A message is a JSON body (`title`, `body`, `url`, `tag`, `severity`, `id`) of at most 3 KiB,
//! encrypted as RFC 8291 `aes128gcm` in one record with a fresh sender key and salt, and posted
//! with RFC 8030's `TTL` (24 h) and `Urgency` (critical high, warning normal, info and success
//! low) and RFC 8292's `Authorization: vapid t=…, k=…` (an ES256 token for the endpoint's origin,
//! good for 12 h). A push service answers 201; 404 and 410 mean the browser ended its
//! subscription (`Gone`: the device is removed). The receiving side ([`browser`]) is here too,
//! for fixtures and tests.

use aes_gcm::aead::{Aead as _, KeyInit as _};
use aes_gcm::{Aes128Gcm, Nonce};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent, Severity, render,
};
use hkdf::Hkdf;
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::DecodePrivateKey as _;
use p256::{PublicKey, SecretKey};
use serde_json::{Value, json};
use sha2::Sha256;

use crate::send::{self, Body, Reach};

/// The largest message a device is sent, before encryption.
pub const MESSAGE_MAX: usize = 3 * 1024;

/// The record size: one record holds the message (RFC 8291's 4096, as browsers use).
const RECORD_SIZE: u32 = 4096;

/// How long a push service keeps a message for a device that is away: 24 hours.
const TTL_S: &str = "86400";

/// How long a VAPID token is good for (RFC 8292 allows at most 24 hours).
const TOKEN_S: i64 = 12 * 3600;

/// The longest title and body a message starts from; both are cut further to fit
/// [`MESSAGE_MAX`].
const TITLE_MAX: usize = 120;
const BODY_MAX: usize = 1000;

/// An uncompressed P-256 point's length, and an `auth` secret's.
const POINT_LEN: usize = 65;
const AUTH_LEN: usize = 16;

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct WebPush {
    pub(crate) reach: Reach,
}

/// A severity by name (`None` for anything else).
fn severity_of(name: &str) -> Option<Severity> {
    match name {
        "info" => Some(Severity::Info),
        "success" => Some(Severity::Success),
        "warning" => Some(Severity::Warning),
        "critical" => Some(Severity::Critical),
        _ => None,
    }
}

/// RFC 8030's `Urgency` for a severity's name.
fn urgency(severity: &str) -> &'static str {
    match severity_of(severity) {
        Some(Severity::Critical) => "high",
        Some(Severity::Warning) => "normal",
        _ => "low",
    }
}

/// A base64url value (padded or not) of exactly `len` bytes.
fn bytes_of(value: &str, len: usize) -> Option<Vec<u8>> {
    let bytes = B64.decode(value.trim_end_matches('=')).ok()?;
    (bytes.len() == len).then_some(bytes)
}

/// The device's key and secret: its `p256dh` point and its `auth` secret.
struct Device {
    public: PublicKey,
    auth: Vec<u8>,
}

impl Device {
    fn of(config: &ResolvedConfig) -> Result<Self, String> {
        let public = config
            .secret("p256dh")
            .and_then(|k| bytes_of(k, POINT_LEN))
            .and_then(|k| PublicKey::from_sec1_bytes(&k).ok())
            .ok_or_else(|| "the browser's key (p256dh) is not a P-256 point".to_owned())?;
        let auth = config
            .secret("auth")
            .and_then(|a| bytes_of(a, AUTH_LEN))
            .ok_or_else(|| "the browser's auth secret is not 16 bytes".to_owned())?;
        Ok(Self { public, auth })
    }
}

/// The installation's VAPID key, as the `notifications` plugin hands it to a send.
struct Vapid {
    key: SigningKey,
    public: String,
    subject: String,
}

impl Vapid {
    fn of(config: &ResolvedConfig) -> Result<Self, String> {
        let der = config
            .secret("vapid_private")
            .and_then(|k| B64.decode(k.trim_end_matches('=')).ok())
            .ok_or_else(|| "the installation's VAPID key is missing".to_owned())?;
        let secret = SecretKey::from_pkcs8_der(&der)
            .map_err(|_| "the installation's VAPID key is not a P-256 key".to_owned())?;
        let public = B64.encode(secret.public_key().to_sec1_bytes());
        let subject = config
            .text("vapid_subject")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "the installation's VAPID subject is missing".to_owned())?
            .to_owned();
        Ok(Self {
            key: SigningKey::from(secret),
            public,
            subject,
        })
    }
}

/// RFC 8292's token for `endpoint`: `aud` its origin, `exp` 12 hours after `now` (Unix seconds),
/// `sub` the installation's contact. ES256 over `header.claims`, as base64url.
fn token(key: &SigningKey, endpoint: &url::Url, subject: &str, now: i64) -> String {
    let header = B64.encode(r#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = json!({
        "aud": endpoint.origin().ascii_serialization(),
        "exp": now + TOKEN_S,
        "sub": subject,
    });
    let input = format!("{header}.{}", B64.encode(claims.to_string()));
    let signature: Signature = key.sign(input.as_bytes());
    format!("{input}.{}", B64.encode(signature.to_bytes()))
}

/// The content encryption key and nonce of RFC 8291 §3.3 and RFC 8188 §2.2.
fn keys(
    shared: &[u8],
    auth: &[u8],
    ua_public: &[u8],
    as_public: &[u8],
    salt: &[u8],
) -> Result<([u8; 16], [u8; 12]), String> {
    let mut key_info = b"WebPush: info\0".to_vec();
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let mut ikm = [0_u8; 32];
    Hkdf::<Sha256>::new(Some(auth), shared)
        .expand(&key_info, &mut ikm)
        .map_err(|e| e.to_string())?;
    let prk = Hkdf::<Sha256>::new(Some(salt), &ikm);
    let mut cek = [0_u8; 16];
    prk.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .map_err(|e| e.to_string())?;
    let mut nonce = [0_u8; 12];
    prk.expand(b"Content-Encoding: nonce\0", &mut nonce)
        .map_err(|e| e.to_string())?;
    Ok((cek, nonce))
}

/// `plain` encrypted for `device` with the sender key `sender` and `salt` (RFC 8291): the header
/// (salt, record size, the sender's public key) and one record ending in the delimiter 2.
fn encrypt(
    plain: &[u8],
    device: &Device,
    sender: &SecretKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, String> {
    let ua_public = device.public.to_sec1_bytes();
    let as_public = sender.public_key().to_sec1_bytes();
    let shared = p256::ecdh::diffie_hellman(sender.to_nonzero_scalar(), device.public.as_affine());
    let (cek, nonce) = keys(
        shared.raw_secret_bytes(),
        &device.auth,
        &ua_public,
        &as_public,
        salt,
    )?;
    let mut record = plain.to_vec();
    record.push(2);
    let sealed = Aes128Gcm::new_from_slice(&cek)
        .map_err(|e| e.to_string())?
        .encrypt(&Nonce::from(nonce), record.as_slice())
        .map_err(|e| e.to_string())?;
    let id_len = u8::try_from(as_public.len()).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(21 + as_public.len() + sealed.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    out.push(id_len);
    out.extend_from_slice(&as_public);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// A fresh sender key and salt for one message.
fn fresh() -> (SecretKey, [u8; 16]) {
    loop {
        // A random 32 bytes is a valid scalar but for a chance of about 2^-32.
        if let Ok(key) = SecretKey::from_slice(&rand::random::<[u8; 32]>()) {
            return (key, rand::random());
        }
    }
}

/// A message body of at most [`MESSAGE_MAX`] bytes: the title and body cut until it fits.
fn message(title: &str, body: &str, url: &str, tag: &str, severity: Severity, id: &str) -> Value {
    let (mut title_max, mut body_max) = (TITLE_MAX, BODY_MAX);
    loop {
        let out = json!({
            "title": render::truncate(title, title_max),
            "body": render::truncate(body, body_max),
            "url": url,
            "tag": render::truncate(tag, 64),
            "severity": severity.as_str(),
            "id": id,
        });
        if out.to_string().len() <= MESSAGE_MAX || (title_max <= 1 && body_max == 0) {
            return out;
        }
        if body_max > 0 {
            body_max /= 2;
        } else {
            title_max /= 2;
        }
    }
}

#[async_trait]
impl NotifyChannel for WebPush {
    fn kind(&self) -> &'static str {
        "webpush"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "endpoint": { "type": "string", "format": "uri", "maxLength": 2048, "description": "The browser's push service endpoint." },
                "p256dh": { "type": "string", "maxLength": 128, "description": "The browser's P-256 key (a secret)." },
                "auth": { "type": "string", "maxLength": 32, "description": "The browser's auth secret (a secret)." },
                "min_severity": { "type": "string", "enum": ["info", "success", "warning", "critical"], "description": "The least severe notice the device is sent (critical by default)." },
                "label": { "type": "string", "maxLength": 100, "description": "What the person calls the device." }
            },
            "required": ["endpoint", "p256dh", "auth"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["p256dh", "auth"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        let endpoint = config
            .text("endpoint")
            .ok_or_else(|| "the endpoint is missing".to_owned())?;
        self.reach.check(endpoint)?;
        Device::of(config)?;
        if let Some(floor) = config.text("min_severity") {
            severity_of(floor).ok_or_else(|| format!("`{floor}` is not a severity"))?;
        }
        if config
            .text("label")
            .is_some_and(|l| l.chars().count() > 100)
        {
            return Err("the label is longer than 100 characters".into());
        }
        Ok(())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        let url = notice.links.first().map_or_else(
            || format!("{}/notifications", cx.console_url),
            |l| l.url.clone(),
        );
        let tag = if notice.dedupe_key.is_empty() {
            notice.id.as_str()
        } else {
            notice.dedupe_key.as_str()
        };
        Payload {
            body: message(
                &notice.title,
                &send::lines(notice, cx),
                &url,
                tag,
                notice.severity,
                &notice.id,
            ),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let id = notices.first().map_or("", |n| n.id.as_str());
        Payload {
            body: message(
                &send::digest_title(notices.len(), cx),
                &send::digest_lines(notices),
                &format!("{}/notifications", cx.console_url),
                "digest",
                send::worst(notices),
                id,
            ),
            text: send::digest_text(notices, cx),
        }
    }

    async fn send(
        &self,
        payload: &Payload,
        config: &ResolvedConfig,
        _idempotency_key: &str,
    ) -> Result<Sent, NotifyError> {
        let permanent = NotifyError::Permanent;
        let endpoint = config
            .text("endpoint")
            .ok_or_else(|| permanent("the endpoint is missing".into()))?;
        let endpoint = self.reach.check(endpoint).map_err(permanent)?;
        let device = Device::of(config).map_err(permanent)?;
        let vapid = Vapid::of(config).map_err(permanent)?;
        let plain = payload.body.to_string().into_bytes();
        if plain.len() > MESSAGE_MAX {
            return Err(permanent(format!(
                "the message is {} bytes, over the {MESSAGE_MAX}-byte limit",
                plain.len()
            )));
        }
        let (sender, salt) = fresh();
        let body = encrypt(&plain, &device, &sender, &salt).map_err(permanent)?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let authorization = format!(
            "vapid t={}, k={}",
            token(&vapid.key, &endpoint, &vapid.subject, now),
            vapid.public
        );
        let severity = payload.body["severity"].as_str().unwrap_or_default();
        let headers = [
            ("ttl", TTL_S.to_owned()),
            ("content-encoding", "aes128gcm".to_owned()),
            ("urgency", urgency(severity).to_owned()),
            ("authorization", authorization),
        ];
        send::request(&self.reach, endpoint, Body::Bytes(body), &headers)
            .await?
            .classify(None)
    }
}

/// The receiving side, a browser's: a key pair and an auth secret to subscribe with, and the
/// decryption of what a push service hands it. For fixtures and tests (A-H17-12).
pub mod browser {
    use aes_gcm::aead::{Aead as _, KeyInit as _};
    use aes_gcm::{Aes128Gcm, Nonce};
    use base64::Engine as _;
    use p256::{PublicKey, SecretKey};

    use super::{AUTH_LEN, B64, POINT_LEN, keys};

    /// A browser's subscription keys, base64url: its private key (kept), its public key
    /// (`p256dh`) and its auth secret (`auth`).
    #[derive(Debug, Clone)]
    pub struct Keys {
        /// The private key (32 bytes), which never leaves the browser.
        pub private: String,
        /// The public key (an uncompressed point).
        pub p256dh: String,
        /// The auth secret (16 bytes).
        pub auth: String,
    }

    /// New subscription keys.
    #[must_use]
    pub fn new_keys() -> Keys {
        let (secret, _) = super::fresh();
        Keys {
            private: B64.encode(secret.to_bytes()),
            p256dh: B64.encode(secret.public_key().to_sec1_bytes()),
            auth: B64.encode(rand::random::<[u8; AUTH_LEN]>()),
        }
    }

    /// The message in `body` (an `aes128gcm` push message of one record) for the browser holding
    /// `private` and `auth` (base64url).
    ///
    /// # Errors
    /// What does not decode or decrypt.
    pub fn decrypt(body: &[u8], private: &str, auth: &str) -> Result<Vec<u8>, String> {
        let private = B64.decode(private).map_err(|e| e.to_string())?;
        let auth = B64.decode(auth).map_err(|e| e.to_string())?;
        let secret = SecretKey::from_slice(&private).map_err(|e| e.to_string())?;
        if body.len() < 21 + POINT_LEN {
            return Err("the message is shorter than its header".into());
        }
        let (salt, rest) = body.split_at(16);
        let (_record_size, rest) = rest.split_at(4);
        let (id_len, rest) = rest.split_at(1);
        if usize::from(id_len[0]) != POINT_LEN {
            return Err("the sender's key is not an uncompressed point".into());
        }
        let (as_public, sealed) = rest.split_at(POINT_LEN);
        let sender = PublicKey::from_sec1_bytes(as_public).map_err(|e| e.to_string())?;
        let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), sender.as_affine());
        let ua_public = secret.public_key().to_sec1_bytes();
        let (cek, nonce) = keys(
            shared.raw_secret_bytes(),
            &auth,
            &ua_public,
            as_public,
            salt,
        )?;
        let mut record = Aes128Gcm::new_from_slice(&cek)
            .map_err(|e| e.to_string())?
            .decrypt(&Nonce::from(nonce), sealed)
            .map_err(|_| "the message does not decrypt".to_owned())?;
        match record.pop() {
            Some(2) => Ok(record),
            _ => Err("the record does not end in the last record's delimiter".into()),
        }
    }
}

/// The push service's side: what it checks of a send. For fixtures and tests (A-H17-12).
pub mod service {
    use base64::Engine as _;
    use p256::ecdsa::signature::Verifier as _;
    use p256::ecdsa::{Signature, VerifyingKey};
    use serde_json::Value;

    use super::B64;

    /// The claims of a VAPID `Authorization` header (`vapid t=<token>, k=<key>`) once the token
    /// verifies with the key, and the key (base64url).
    ///
    /// # Errors
    /// What is malformed, or a signature that does not verify.
    pub fn vapid_claims(header: &str) -> Result<(Value, String), String> {
        let rest = header
            .strip_prefix("vapid ")
            .ok_or_else(|| "not a vapid authorization".to_owned())?;
        let (mut token, mut key) = (None, None);
        for part in rest.split(',').map(str::trim) {
            if let Some(t) = part.strip_prefix("t=") {
                token = Some(t);
            } else if let Some(k) = part.strip_prefix("k=") {
                key = Some(k);
            }
        }
        let (Some(token), Some(key)) = (token, key) else {
            return Err("the token or the key is missing".into());
        };
        let parts: Vec<&str> = token.split('.').collect();
        let [header, claims, signature] = parts.as_slice() else {
            return Err("the token is not three parts".into());
        };
        let verifying = B64
            .decode(key)
            .ok()
            .and_then(|k| VerifyingKey::from_sec1_bytes(&k).ok())
            .ok_or_else(|| "the key is not a P-256 point".to_owned())?;
        let signature = B64
            .decode(signature)
            .ok()
            .and_then(|s| Signature::from_slice(&s).ok())
            .ok_or_else(|| "the signature is malformed".to_owned())?;
        verifying
            .verify(format!("{header}.{claims}").as_bytes(), &signature)
            .map_err(|_| "the signature does not verify".to_owned())?;
        let claims = B64
            .decode(claims)
            .ok()
            .and_then(|c| serde_json::from_slice(&c).ok())
            .ok_or_else(|| "the claims are not JSON".to_owned())?;
        Ok((claims, key.to_owned()))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test")]

    use base64::Engine as _;
    use ever_one_notify_api::{NotifyChannel as _, RenderCx, ResolvedConfig, conformance};
    use p256::SecretKey;
    use p256::ecdsa::signature::Verifier as _;
    use p256::ecdsa::{Signature, VerifyingKey};
    use p256::pkcs8::EncodePrivateKey as _;
    use serde_json::{Value, json};

    use super::{B64, Device, MESSAGE_MAX, WebPush, browser, encrypt, token};
    use crate::send::Reach;

    // RFC 8291, Appendix A.
    const PLAIN: &str = "When I grow up, I want to be a watermelon";
    const AS_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
    pub(crate) const UA_PRIVATE: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
    pub(crate) const UA_PUBLIC: &str =
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    pub(crate) const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";
    const SALT: &str = "DGv6ra1nlYgDCS1FRnbzlw";
    const BODY: &str = concat!(
        "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml",
        "mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT",
        "pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
    );

    fn device_config(p256dh: &str, auth: &str) -> ResolvedConfig {
        ResolvedConfig {
            config: json!({ "endpoint": "https://push.example.test/send/abc" }),
            secrets: [("p256dh", p256dh), ("auth", auth)]
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        }
    }

    /// A-H17-12: the RFC's sender key and salt give the RFC's message, byte for byte.
    #[test]
    fn a_message_encrypts_to_rfc_8291s_example() {
        let device = Device::of(&device_config(UA_PUBLIC, AUTH)).unwrap();
        let sender = SecretKey::from_slice(&B64.decode(AS_PRIVATE).unwrap()).unwrap();
        let salt: [u8; 16] = B64.decode(SALT).unwrap().try_into().unwrap();
        let body = encrypt(PLAIN.as_bytes(), &device, &sender, &salt).unwrap();
        assert_eq!(B64.encode(&body), BODY);
        // And the browser reads it back.
        let plain = browser::decrypt(&body, UA_PRIVATE, AUTH).unwrap();
        assert_eq!(plain, PLAIN.as_bytes());
    }

    /// A fresh sender key and salt each time: two messages differ, and both decrypt.
    #[test]
    fn each_message_has_its_own_key_and_salt() {
        let keys = browser::new_keys();
        let device = Device::of(&device_config(&keys.p256dh, &keys.auth)).unwrap();
        let (a_key, a_salt) = super::fresh();
        let (b_key, b_salt) = super::fresh();
        let a = encrypt(b"hello", &device, &a_key, &a_salt).unwrap();
        let b = encrypt(b"hello", &device, &b_key, &b_salt).unwrap();
        assert_ne!(a, b);
        for body in [a, b] {
            assert_eq!(
                browser::decrypt(&body, &keys.private, &keys.auth).unwrap(),
                b"hello"
            );
        }
        // Another browser's keys do not open it.
        let other = browser::new_keys();
        let body = encrypt(b"hello", &device, &a_key, &a_salt).unwrap();
        assert!(browser::decrypt(&body, &other.private, &keys.auth).is_err());
    }

    /// RFC 8292: the token names the endpoint's origin, expires within 24 hours, and verifies with
    /// the public key the header carries.
    #[test]
    fn a_vapid_token_is_signed_for_the_endpoints_origin() {
        let secret = SecretKey::from_slice(&[7_u8; 32]).unwrap();
        let key = p256::ecdsa::SigningKey::from(secret.clone());
        let endpoint = url::Url::parse("https://push.example.test:8443/send/abc?x=1").unwrap();
        let jwt = token(&key, &endpoint, "mailto:ops@example.test", 1_000_000);
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value = serde_json::from_slice(&B64.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header, json!({ "typ": "JWT", "alg": "ES256" }));
        let claims: Value = serde_json::from_slice(&B64.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(
            claims,
            json!({ "aud": "https://push.example.test:8443", "exp": 1_043_200, "sub": "mailto:ops@example.test" })
        );
        let signature = Signature::from_slice(&B64.decode(parts[2]).unwrap()).unwrap();
        let verifying =
            VerifyingKey::from_sec1_bytes(&secret.public_key().to_sec1_bytes()).unwrap();
        verifying
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
            .unwrap();
        // The push service's check: the same claims, and the key the header names.
        let public = B64.encode(secret.public_key().to_sec1_bytes());
        let header = format!("vapid t={jwt}, k={public}");
        assert_eq!(
            super::service::vapid_claims(&header).unwrap(),
            (claims, public.clone())
        );
        let other = B64.encode(
            SecretKey::from_slice(&[8_u8; 32])
                .unwrap()
                .public_key()
                .to_sec1_bytes(),
        );
        assert!(super::service::vapid_claims(&format!("vapid t={jwt}, k={other}")).is_err());
    }

    fn cx() -> RenderCx {
        RenderCx {
            instance_name: "Ever One".into(),
            console_url: "https://one.example.test".into(),
        }
    }

    fn channel() -> WebPush {
        WebPush {
            reach: Reach {
                loopback: true,
                open: true,
                ..Reach::default()
            },
        }
    }

    /// A message keeps to 3 KiB however long the notice, and opens what the notice links to.
    #[test]
    fn a_message_fits_in_three_kib() {
        let mut notice = conformance::samples().remove(3);
        notice.title = "Ä".repeat(5000);
        notice.summary = "\u{1}".repeat(20_000);
        let payload = channel().render(&notice, &cx());
        assert!(payload.body.to_string().len() <= MESSAGE_MAX);
        assert_eq!(payload.body["url"], notice.links[0].url.as_str());
        assert_eq!(payload.body["severity"], notice.severity.as_str());
        assert_eq!(payload.body["id"], notice.id.as_str());
        let digest = channel().render_digest(&conformance::samples(), &cx());
        assert!(digest.body.to_string().len() <= MESSAGE_MAX);
        assert_eq!(digest.body["url"], "https://one.example.test/notifications");
    }

    /// A device's keys must be a P-256 point and 16 bytes; its floor a severity.
    #[test]
    fn a_device_needs_a_point_and_an_auth_secret() {
        let channel = channel();
        let keys = browser::new_keys();
        assert_eq!(
            channel.validate(&device_config(&keys.p256dh, &keys.auth)),
            Ok(())
        );
        assert!(
            channel
                .validate(&device_config(&keys.auth, &keys.auth))
                .is_err()
        );
        assert!(
            channel
                .validate(&device_config(&keys.p256dh, &keys.p256dh))
                .is_err()
        );
        let mut floored = device_config(&keys.p256dh, &keys.auth);
        floored.config["min_severity"] = "loud".into();
        assert!(channel.validate(&floored).is_err());
        let mut plain = device_config(&keys.p256dh, &keys.auth);
        plain.config["endpoint"] = "ftp://push.example.test/x".into();
        assert!(channel.validate(&plain).is_err());
    }

    /// The installation's key, as `notifications` adds it to a send: PKCS#8, base64url.
    pub(crate) fn with_vapid(mut config: ResolvedConfig) -> ResolvedConfig {
        let secret = SecretKey::from_slice(&[9_u8; 32]).unwrap();
        let der = secret.to_pkcs8_der().unwrap();
        config
            .secrets
            .insert("vapid_private".into(), B64.encode(der.as_bytes()));
        config.config["vapid_subject"] = "mailto:ops@example.test".into();
        config
    }

    #[tokio::test]
    async fn a_send_without_the_installations_key_is_refused() {
        let keys = browser::new_keys();
        let config = device_config(&keys.p256dh, &keys.auth);
        let payload = channel().render(&conformance::samples().remove(3), &cx());
        let got = channel().send(&payload, &config, "dlv_1").await;
        assert!(
            matches!(got, Err(ever_one_notify_api::NotifyError::Permanent(ref why)) if why.contains("VAPID")),
            "{got:?}"
        );
        assert!(super::Vapid::of(&with_vapid(config)).is_ok());
    }
}
