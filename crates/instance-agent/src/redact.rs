//! Redaction (IA §2.5, §9.5, §12): field names that hold secrets are dropped, and string values are
//! scanned with a compiled subset of the gitleaks default rules plus the platform's token prefixes.

use std::sync::LazyLock;

use regex::Regex;

/// Field names whose values are never logged or shipped.
pub static SECRET_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(secret|token|password|passwd|credential|api[_-]?key|private[_-]?key|authorization|cookie)")
        .unwrap_or_else(|_| unreachable_regex())
});

/// Secret-shaped values: the platform's prefixes and the common provider formats.
static SECRET_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(etie_[A-Za-z0-9_-]{20,}|etlp_[A-Za-z0-9_-]{20,}|eti_[A-Za-z0-9_-]{20,}|elp_[A-Za-z0-9_-]{20,}",
        r"|gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{40,}",
        r"|sk-ant-[A-Za-z0-9_-]{20,}|sk-proj-[A-Za-z0-9_-]{20,}|sk-[A-Za-z0-9]{32,}",
        r"|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9-]{10,}|hvs\.[A-Za-z0-9_-]{20,}",
        r"|-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
        r"|(?i:bearer)\s+[A-Za-z0-9._~+/=-]{16,})"
    ))
    .unwrap_or_else(|_| unreachable_regex())
});

/// E-mail and phone patterns (`data.pii_expected = true`, IA §9.5).
static PII: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}|\+?[0-9][0-9 ()-]{8,}[0-9])")
        .unwrap_or_else(|_| unreachable_regex())
});

fn unreachable_regex() -> Regex {
    // The patterns above are constants checked by the tests; this keeps `unwrap` out of the code.
    Regex::new("$^").unwrap_or_else(|_| std::process::abort())
}

/// `[REDACTED]` for every secret-shaped part of `text`.
#[must_use]
pub fn redact(text: &str) -> String {
    SECRET_VALUE.replace_all(text, "[REDACTED]").into_owned()
}

/// [`redact`] plus e-mail and phone patterns.
#[must_use]
pub fn redact_pii(text: &str) -> String {
    PII.replace_all(&redact(text), "[REDACTED]").into_owned()
}

/// Whether a field of this name must never carry its value.
#[must_use]
pub fn secret_field(name: &str) -> bool {
    SECRET_FIELD.is_match(name)
}

/// Whether `text` holds anything secret-shaped (the sweep tests use it).
#[must_use]
pub fn has_secret(text: &str) -> bool {
    SECRET_VALUE.is_match(text)
}

/// Redacts a JSON value in place: secret-named fields become `[REDACTED]`, strings are scanned.
pub fn redact_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if secret_field(key) && !v.is_null() {
                    *v = serde_json::Value::String("[REDACTED]".to_owned());
                } else {
                    redact_json(v);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_json),
        serde_json::Value::String(s) => *s = redact(s),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{has_secret, redact, redact_json, redact_pii, secret_field};

    #[test]
    fn tokens_and_keys_are_redacted() {
        for secret in [
            "etie_abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG",
            "etlp_abcdefghijklmnopqrstuvwxyz0123",
            "ghs_abcdefghijklmnopqrstuvwxyz0123456789",
            "sk-ant-api03-abcdefghijklmnopqrstuvwxyz",
            "AKIAABCDEFGHIJKLMNOP",
            "Bearer abcdefghijklmnop.qrstuvwx",
            "-----BEGIN PRIVATE KEY-----\nMIIBVQ\n-----END PRIVATE KEY-----",
        ] {
            let line = format!("before {secret} after");
            assert!(has_secret(&line), "{secret}");
            let out = redact(&line);
            assert!(!out.contains(secret), "{out}");
            assert!(
                out.starts_with("before ") && out.ends_with(" after"),
                "{out}"
            );
        }
        assert!(!has_secret("feat(api): paginated projects list"));
        assert_eq!(redact_pii("mail ana@acme.test now"), "mail [REDACTED] now");
    }

    #[test]
    fn secret_named_fields_lose_their_values() {
        assert!(secret_field("api_key") && secret_field("Authorization") && !secret_field("model"));
        let mut v = serde_json::json!({"token": "x", "nested": {"text": "use ghs_abcdefghijklmnopqrstuvwxyz0123456789"}, "model": "m"});
        redact_json(&mut v);
        assert_eq!(v["token"], "[REDACTED]");
        assert_eq!(v["nested"]["text"], "use [REDACTED]");
        assert_eq!(v["model"], "m");
    }
}
