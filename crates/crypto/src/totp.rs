//! RFC 6238 time-based one-time passwords (HMAC-SHA1, 6 digits, 30-second steps) and the RFC 4648
//! base32 that authenticator apps read secrets in.

/// The step length in seconds.
pub const STEP: i64 = 30;

/// Base32 (RFC 4648 alphabet) without padding, as `otpauth://` URLs carry it.
#[must_use]
pub fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let mut buffer: u64 = 0;
    let mut bits = 0u32;
    for &b in bytes {
        buffer = (buffer << 8) | u64::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(
                ALPHABET[usize::try_from((buffer >> bits) & 31).unwrap_or(0)],
            ));
        }
    }
    if bits > 0 {
        out.push(char::from(
            ALPHABET[usize::try_from((buffer << (5 - bits)) & 31).unwrap_or(0)],
        ));
    }
    out
}

/// Decodes RFC 4648 base32 (no padding, case-insensitive); `None` for any other character.
#[must_use]
pub fn base32_decode(text: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    let mut buffer: u64 = 0;
    let mut bits = 0u32;
    for c in text.trim_end_matches('=').bytes() {
        let value = ALPHABET.iter().position(|a| *a == c.to_ascii_uppercase())?;
        buffer = (buffer << 5) | u64::try_from(value).ok()?;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((buffer >> bits) & 0xff).ok()?);
        }
    }
    Some(out)
}

/// The code for `secret` at time step `step`, with `digits` digits.
#[must_use]
pub fn code_at(secret: &[u8], step: i64, digits: u32) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    let mac = ring::hmac::sign(&key, &step.to_be_bytes());
    let mac = mac.as_ref();
    let offset = usize::from(mac.last().copied().unwrap_or(0) & 0x0f);
    let slice = mac.get(offset..offset + 4).unwrap_or(&[0, 0, 0, 0]);
    let binary = (u32::from(slice[0] & 0x7f) << 24)
        | (u32::from(slice[1]) << 16)
        | (u32::from(slice[2]) << 8)
        | u32::from(slice[3]);
    let modulo = 10u32.pow(digits);
    format!("{:0width$}", binary % modulo, width = digits as usize)
}

/// The step `code` matches at `now` (the current step or one either side), if any.
#[must_use]
pub fn verify(secret: &[u8], code: &str, now_unix: i64) -> Option<i64> {
    let code = code.trim();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let current = now_unix.div_euclid(STEP);
    [current - 1, current, current + 1]
        .into_iter()
        .find(|step| constant_time_eq(code_at(secret, *step, 6).as_bytes(), code.as_bytes()))
}

/// Compares without an early exit (both sides are six ASCII digits).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::{base32, code_at, verify};

    /// RFC 6238 appendix B (SHA-1 seed "12345678901234567890").
    #[test]
    fn matches_rfc_6238() {
        let secret = b"12345678901234567890";
        assert_eq!(code_at(secret, 59 / 30, 8), "94287082");
        assert_eq!(code_at(secret, 1_111_111_109 / 30, 8), "07081804");
        assert_eq!(code_at(secret, 1_234_567_890 / 30, 8), "89005924");
        assert_eq!(code_at(secret, 2_000_000_000 / 30, 8), "69279037");
        assert_eq!(code_at(secret, 59 / 30, 6), "287082");
    }

    #[test]
    fn a_neighbouring_step_is_accepted_and_garbage_is_not() {
        let secret = b"12345678901234567890";
        let code = code_at(secret, 1_234_567_890 / 30, 6);
        assert!(verify(secret, &code, 1_234_567_890).is_some());
        assert!(verify(secret, &code, 1_234_567_890 + 30).is_some());
        assert!(verify(secret, &code, 1_234_567_890 + 90).is_none());
        assert!(verify(secret, "12345", 1_234_567_890).is_none());
        assert!(verify(secret, "abcdef", 1_234_567_890).is_none());
    }

    #[test]
    fn base32_matches_rfc_4648() {
        assert_eq!(base32(b"foobar"), "MZXW6YTBOI");
        assert_eq!(super::base32_decode("MZXW6YTBOI").unwrap(), b"foobar");
        assert_eq!(super::base32_decode("mzxw6ytboi").unwrap(), b"foobar");
        assert!(super::base32_decode("1!").is_none());
        assert_eq!(base32(b"f"), "MY");
        assert_eq!(base32(b""), "");
    }
}
