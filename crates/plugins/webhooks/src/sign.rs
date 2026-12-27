//! Standard Webhooks signing (<https://www.standardwebhooks.com>): headers `webhook-id`,
//! `webhook-timestamp`, `webhook-signature: v1,<base64(HMAC-SHA256(key, "{id}.{ts}.{body}"))>`,
//! where the key is the base64 part of a `whsec_…` secret. Verifies with any stock library.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::hmac;

/// The secret prefix.
pub const PREFIX: &str = "whsec_";

/// A fresh endpoint secret (`whsec_` + 24 random bytes, base64).
#[must_use]
pub fn new_secret() -> String {
    let bytes: [u8; 24] = rand::random();
    format!("{PREFIX}{}", STANDARD.encode(bytes))
}

/// The `webhook-signature` header value.
///
/// # Errors
/// When the secret is not a `whsec_` base64 secret.
pub fn signature(secret: &str, id: &str, timestamp: i64, body: &str) -> Result<String, String> {
    let key = STANDARD
        .decode(secret.strip_prefix(PREFIX).unwrap_or(secret))
        .map_err(|e| format!("bad secret: {e}"))?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let tag = hmac::sign(&key, format!("{id}.{timestamp}.{body}").as_bytes());
    Ok(format!("v1,{}", STANDARD.encode(tag.as_ref())))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    #[test]
    fn signatures_match_the_standard_webhooks_reference() {
        // The reference vector from the Standard Webhooks specification.
        let secret = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
        let id = "msg_p5jXN8AQM9LWM0D4loKWxJek";
        let ts = 1_614_265_330;
        let body = r#"{"test": 2432232314}"#;
        assert_eq!(
            super::signature(secret, id, ts, body).unwrap(),
            "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE="
        );
        assert!(super::new_secret().starts_with("whsec_"));
    }
}
