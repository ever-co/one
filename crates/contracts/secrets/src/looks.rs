//! What looks like a secret (spec 030 / H09 decisions 24, 26): names an `.env` import makes
//! secret by default, and plain values the console flags with "make secret". The same rules as
//! the `apps` validator (credential prefixes, URLs with a password), plus high-entropy strings.
//! A hint, never a gate: a person may keep a plain value plain.

/// Words that mark a name as a secret's (`STRIPE_SECRET_KEY`, `DB_PASSWORD`, `SENTRY_DSN`).
const SECRET_WORDS: &[&str] = &[
    "SECRET",
    "SECRETS",
    "PASSWORD",
    "PASSWD",
    "TOKEN",
    "TOKENS",
    "CREDENTIALS",
    "KEY",
    "KEYS",
    "DSN",
];

/// Text that only appears inside a credential.
const SECRET_MARKS: &[&str] = &[
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "whsec_",
    "-----BEGIN",
    "ghp_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "AKIA",
];

/// Whether a variable's name says it holds a secret: `*_KEY`, `*_SECRET`, `*_TOKEN`,
/// `*PASSWORD*`, `*_DSN`, `DATABASE_URL` and the `apps` validator's words (case-insensitive).
#[must_use]
pub fn secret_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper == "DATABASE_URL"
        || upper.contains("PASSWORD")
        || upper.contains("PRIVATE_KEY")
        || upper.contains("API_KEY")
        || upper.contains("APIKEY")
        || upper.split('_').any(|word| SECRET_WORDS.contains(&word))
}

/// Whether `prefix` (with its `_`, as `whsec_`) begins only credentials: a common service's key or
/// one of the platform's own (`osrv_`, `odh_`, an API key's `one_`), as the redaction knows them.
/// The flow validator takes `<prefix>_<ULID>` for an id unless its prefix is one of these.
#[must_use]
pub fn credential_prefix(prefix: &str) -> bool {
    SECRET_MARKS.contains(&prefix) || crate::redact::key_prefix(prefix)
}

/// Why a plain value looks like a secret, if it does: a known credential prefix, a URL with a
/// password, or a long high-entropy string. Never quotes the value.
#[must_use]
pub fn secret_value(value: &str) -> Option<&'static str> {
    if SECRET_MARKS.iter().any(|mark| value.contains(mark)) {
        return Some("a credential prefix");
    }
    if url_with_password(value) {
        return Some("a URL with a password in it");
    }
    if high_entropy(value) {
        return Some("a long random-looking string");
    }
    None
}

/// Any `scheme://user:password@host` (an empty user too).
fn url_with_password(value: &str) -> bool {
    let mut rest = value;
    while let Some(at) = rest.find("://") {
        let after = &rest[at + 3..];
        let end = after
            .find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace())
            .unwrap_or(after.len());
        if let Some((userinfo, _)) = after[..end].rsplit_once('@')
            && let Some((_, password)) = userinfo.split_once(':')
            && !password.is_empty()
            && !password.starts_with('$')
        {
            return true;
        }
        rest = &after[end..];
    }
    false
}

/// A single token of at least 20 characters from a key-like alphabet, mixing letters and digits,
/// with at least 3.5 bits of entropy per character (an English word or a path has less; a random
/// base64 or hex key has more).
fn high_entropy(value: &str) -> bool {
    let v = value.trim();
    if v.len() < 20
        || v.contains(char::is_whitespace)
        || v.contains("://")
        || !v
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
    {
        return false;
    }
    let has_digit = v.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = v.bytes().any(|b| b.is_ascii_alphabetic());
    if !(has_digit && has_alpha) {
        return false;
    }
    let mut counts = [0usize; 256];
    for b in v.bytes() {
        counts[usize::from(b)] += 1;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "lengths of short strings, far below 2^52"
    )]
    let len = v.len() as f64;
    let entropy: f64 = counts
        .iter()
        .filter(|c| **c > 0)
        .map(|c| {
            #[allow(clippy::cast_precision_loss, reason = "as above")]
            let p = *c as f64 / len;
            -p * p.log2()
        })
        .sum();
    entropy >= 3.5
}

#[cfg(test)]
mod tests {
    use super::{credential_prefix, secret_name, secret_value};

    #[test]
    fn secret_names() {
        for name in [
            "STRIPE_SECRET_KEY",
            "NPM_TOKEN",
            "DB_PASSWORD",
            "SENTRY_DSN",
            "DATABASE_URL",
            "api_key",
            "MY_PASSWORD_HASH",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in [
            "NODE_ENV",
            "PORT",
            "NEXT_PUBLIC_API_URL",
            "KEYBOARD",
            "MONKEY",
        ] {
            assert!(!secret_name(name), "{name}");
        }
    }

    /// The prefixes the flow validator never takes for an id's.
    #[test]
    fn credential_prefixes() {
        for prefix in [
            "whsec_", "ghp_", "sk_live_", "osrv_", "odh_", "wfs_", "osin_", "one_", "oned_",
        ] {
            assert!(credential_prefix(prefix), "{prefix}");
        }
        // Ids' prefixes, and a credential's without its `_`.
        for prefix in ["tgt_", "res_", "srv_", "wf_", "whsec", "osrv", ""] {
            assert!(!credential_prefix(prefix), "{prefix}");
        }
    }

    #[test]
    fn secret_values() {
        assert!(secret_value("sk_live_abc").is_some());
        assert!(secret_value("postgres://app:hunter2@db:5432/app").is_some());
        assert!(secret_value("q8Zr1xV0pLk3mN7tYb2Wc9Hs").is_some());
        // Known-good controls: ordinary configuration is not flagged.
        for plain in [
            "production",
            "https://api.example.com/v1",
            "postgres://db:5432/app",
            "/etc/nginx/conf.d/app.conf",
            "aaaaaaaaaaaaaaaaaaaaaaaa1",
            "${{ db.url }}",
        ] {
            assert!(secret_value(plain).is_none(), "{plain}");
        }
    }
}
