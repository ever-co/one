//! Random bearer tokens and their hashes.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore as _;
use sha2::{Digest as _, Sha256};

/// A fresh 256-bit token, URL-safe base64 (43 characters).
#[must_use]
pub fn generate() -> String {
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// What every job identity token starts with.
pub const JOB_TOKEN_PREFIX: &str = "onej_";

/// A runner job's identity token (`onej_` + 256 random bits): what the job's program presents
/// as `EVER_AUTH_TOKEN`. The prefix keeps it apart from API keys (`one_…`), which the request
/// resolver never confuses it with.
#[must_use]
pub fn job_token() -> String {
    format!("{JOB_TOKEN_PREFIX}{}", generate())
}

/// A short random identifier (for API-key prefixes, OAuth state).
#[must_use]
pub fn short(len_bytes: usize) -> String {
    let mut bytes = vec![0_u8; len_bytes];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The SHA-256 hex digest stored in place of a token.
#[must_use]
pub fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// A PKCE S256 challenge for a verifier.
#[must_use]
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Constant-time equality for secrets that must be compared in plaintext (CSRF tokens).
#[must_use]
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0_u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::{JOB_TOKEN_PREFIX, constant_time_eq, generate, hash, job_token, pkce_challenge};

    #[test]
    fn tokens_are_long_unique_and_url_safe() {
        let a = generate();
        let b = generate();
        assert_eq!(a.len(), 43);
        assert_ne!(a, b);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    #[test]
    fn job_tokens_are_prefixed_and_never_parse_as_api_keys() {
        let token = job_token();
        assert!(token.starts_with(JOB_TOKEN_PREFIX));
        assert_eq!(token.len(), JOB_TOKEN_PREFIX.len() + 43);
        assert_ne!(job_token(), token);
        // An API key is `one_<prefix>_<secret>`: the job token never gets as far as a lookup.
        assert!(!token.starts_with("one_"));
    }

    #[test]
    fn hashes_are_stable_hex() {
        assert_eq!(hash("abc"), hash("abc"));
        assert_eq!(hash("abc").len(), 64);
        assert_ne!(hash("abc"), hash("abd"));
    }

    #[test]
    fn pkce_matches_the_rfc_7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn constant_time_eq_is_equality() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
    }
}
