//! The link between a gateway and its control plane (plan section 3, decisions L1 to L4): the text that a
//! request of the gateway signs, the field that carries the signature and the body's hash, and the window
//! of time in which it counts. The key and the clock are the shell's, and so is the list of nonces that the control plane keeps;
//! nothing here does anything by itself.

use std::ops::RangeInclusive;

use sha2::{Digest as _, Sha256};

use crate::text::{b64, unb64};

/// Where the control plane answers its gateways: `policy`, `parts/<digest>`, `report`, `changes`.
pub const LINK_PATH: &str = "/v1/app-gateway/link/";
/// The header field of a request that holds its signature.
pub const LINK_FIELD: &str = "ever-link";
/// The first line of every signed text, the form of what follows. Form 2 carries the body's hash in the
/// field too, so that the control plane checks the signature before it reads a byte of the body.
pub const LINK_FORM: &str = "ever-app-gateway-link/2";
/// How long a signed request counts after its time (L2).
pub const LINK_VALID_S: u64 = 60;
/// How far the gateway's clock may be ahead of the control plane's (L2).
pub const LINK_AHEAD_S: u64 = 10;
/// How long the control plane holds a question for a newer policy before it answers that there is none. The
/// gateway waits longer than this for an answer, so a quiet minute is an answer, not a failure.
pub const LINK_HOLD_S: u64 = 45;
/// What a gateway waits beyond [`LINK_HOLD_S`] for a held answer: the way there and back (L5).
pub const LINK_HOLD_MARGIN_S: u64 = 15;
/// How long a gateway waits for the answer to a held question: the hold and the margin. Whatever carries
/// the link on (a node's agent) waits longer than this, so the gateway's own wait ends first (L5).
pub const LINK_WAIT_S: u64 = LINK_HOLD_S.saturating_add(LINK_HOLD_MARGIN_S);
/// How long the control plane keeps a nonce that it took: past both ends of the window, so a nonce cannot
/// come back while its request still counts (L2).
pub const LINK_NONCES_KEPT_S: u64 = LINK_VALID_S.saturating_add(LINK_AHEAD_S);
/// The random bytes of a nonce (L2).
pub const NONCE_BYTES: usize = 16;
/// The forms of the policy document (S2 section 5, `protocol`) that this core reads, as the report names
/// them.
pub const PROTOCOLS: RangeInclusive<u32> = 1..=1;

/// One request of the gateway to its control plane, as it is signed (L1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkRequest<'a> {
    /// The gateway (`gtw_…`).
    pub gateway: &'a str,
    /// The id of its control key: the key's thumbprint.
    pub key: &'a str,
    /// The control plane's origin, as the gateway was installed with it (`https://one.example.com`).
    pub audience: &'a str,
    /// The method.
    pub method: &'a str,
    /// The path and the query, exactly as they are sent.
    pub target: &'a str,
    /// Seconds since 1970.
    pub time: u64,
    /// The nonce, as [`LinkField::nonce`] carries it.
    pub nonce: &'a str,
    /// The hash of the body ([`link_body`]), as [`LinkField::body`] carries it: the gateway hashes what it
    /// sends, the control plane takes the field's and compares it with the body once the signature holds.
    pub body: &'a str,
}

impl LinkRequest<'_> {
    /// The text that is signed: [`LINK_FORM`], then one line for each value, the last one the hash of the
    /// body. `None` when a value is empty or holds a line break, because then two requests could give one
    /// text.
    #[must_use]
    pub fn text(&self) -> Option<String> {
        let values = [
            self.gateway,
            self.key,
            self.audience,
            self.method,
            self.target,
            self.nonce,
            self.body,
        ];
        if values
            .iter()
            .any(|value| value.is_empty() || value.contains(['\n', '\r']))
        {
            return None;
        }
        Some(format!(
            "{LINK_FORM}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
            self.gateway,
            self.key,
            self.audience,
            self.method,
            self.target,
            self.time,
            self.nonce,
            self.body,
        ))
    }
}

/// The hash of a body as a request signs it and its field carries it: `sha256:` and the SHA-256 of the
/// bytes in base64url. An empty body has one too.
#[must_use]
pub fn link_body(body: &[u8]) -> String {
    format!("sha256:{}", b64(&Sha256::digest(body)))
}

/// Whether `text` has the form of [`link_body`]: `sha256:` and 32 bytes in base64url.
fn is_body_hash(text: &str) -> bool {
    text.strip_prefix("sha256:")
        .and_then(unb64)
        .is_some_and(|bytes| bytes.len() == 32)
}

/// The value of [`LINK_FIELD`]: who signed, when, with which nonce, the hash of the body, and the signature.
/// The audience, the method and the target are the request's own, so they do not stand here a second time;
/// the body's hash does, so that the signature is checked before the body is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkField {
    /// The gateway.
    pub gateway: String,
    /// The id of its control key.
    pub key: String,
    /// Seconds since 1970.
    pub time: u64,
    /// [`NONCE_BYTES`] random bytes in base64url.
    pub nonce: String,
    /// The hash of the body, [`link_body`].
    pub body: String,
    /// ES256, the 64 bytes of the fixed form.
    pub signature: Vec<u8>,
}

impl LinkField {
    /// The field as it is sent: `gateway=…, key=…, time=…, nonce=…, body=sha256:…, signature=…`.
    #[must_use]
    pub fn value(&self) -> String {
        format!(
            "gateway={}, key={}, time={}, nonce={}, body={}, signature={}",
            self.gateway,
            self.key,
            self.time,
            self.nonce,
            self.body,
            b64(&self.signature)
        )
    }

    /// Reads a field that [`LinkField::value`] wrote: the six names once each and in this order, a time of
    /// digits, a nonce of [`NONCE_BYTES`], a body's hash of [`link_body`]'s form and a signature of 64
    /// bytes. Anything else is `None`.
    #[must_use]
    pub fn read(value: &str) -> Option<Self> {
        let mut parts = value.split(", ");
        let gateway = named(parts.next(), "gateway")?;
        let key = named(parts.next(), "key")?;
        let time = named(parts.next(), "time")?;
        let nonce = named(parts.next(), "nonce")?;
        let body = named(parts.next(), "body")?;
        let signature = named(parts.next(), "signature")?;
        if parts.next().is_some() || !time.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let time = time.parse().ok()?;
        if unb64(nonce).is_none_or(|bytes| bytes.len() != NONCE_BYTES) || !is_body_hash(body) {
            return None;
        }
        let signature = unb64(signature).filter(|bytes| bytes.len() == 64)?;
        Some(Self {
            gateway: gateway.to_owned(),
            key: key.to_owned(),
            time,
            nonce: nonce.to_owned(),
            body: body.to_owned(),
            signature,
        })
    }
}

/// The value of `name=value`, when the part has this name and a value.
fn named<'a>(part: Option<&'a str>, name: &str) -> Option<&'a str> {
    let (found, value) = part?.split_once('=')?;
    (found == name && !value.is_empty()).then_some(value)
}

/// A nonce of these random bytes, as [`LinkField::nonce`] carries it.
#[must_use]
pub fn link_nonce(bytes: &[u8; NONCE_BYTES]) -> String {
    b64(bytes)
}

/// Whether a request signed at `time` still counts at `now`, both in seconds: from [`LINK_VALID_S`] before
/// `now` to [`LINK_AHEAD_S`] after it (L2).
#[must_use]
pub const fn link_fresh(time: u64, now: u64) -> bool {
    time <= now.saturating_add(LINK_AHEAD_S) && now <= time.saturating_add(LINK_VALID_S)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "AAECAwQFBgcICQoLDA0ODw";
    /// [`link_body`] of no bytes.
    const EMPTY: &str = "sha256:47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU";

    fn request(target: &str) -> LinkRequest<'_> {
        LinkRequest {
            gateway: "gtw_1",
            key: "kid_1",
            audience: "https://one.example.com",
            method: "GET",
            target,
            time: 1_797_667_200,
            nonce: NONCE,
            body: EMPTY,
        }
    }

    #[test]
    fn the_text_holds_every_value_and_the_query() {
        let text = request("/v1/app-gateway/link/policy?after=412").text();
        let expected = "ever-app-gateway-link/2\ngtw_1\nkid_1\nhttps://one.example.com\nGET\n\
                        /v1/app-gateway/link/policy?after=412\n1797667200\nAAECAwQFBgcICQoLDA0ODw\n\
                        sha256:47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU";
        assert_eq!(text.as_deref(), Some(expected));
        assert_eq!(link_body(b""), EMPTY);
    }

    #[test]
    fn a_text_is_good_for_one_request_only() {
        let base = request("/v1/app-gateway/link/policy?after=412");
        let others = [
            LinkRequest {
                target: "/v1/app-gateway/link/policy?after=411",
                ..base
            },
            LinkRequest {
                target: "/v1/app-gateway/link/policy",
                ..base
            },
            LinkRequest {
                gateway: "gtw_2",
                ..base
            },
            LinkRequest {
                key: "kid_2",
                ..base
            },
            LinkRequest {
                audience: "https://one.example.org",
                ..base
            },
            LinkRequest {
                method: "POST",
                ..base
            },
            LinkRequest {
                time: base.time + 1,
                ..base
            },
            LinkRequest {
                nonce: "AAECAwQFBgcICQoLDA0OEA",
                ..base
            },
            LinkRequest {
                body: &link_body(b"{}"),
                ..base
            },
        ];
        let text = base.text();
        assert!(text.is_some());
        for other in others {
            assert!(other.text().is_some());
            assert_ne!(other.text(), text, "{other:?}");
        }
    }

    #[test]
    fn a_value_with_a_line_break_or_none_signs_nothing() {
        let base = request("/v1/app-gateway/link/report");
        for bad in ["", "gtw_1\nkid_2", "gtw_1\r"] {
            let gateway = LinkRequest {
                gateway: bad,
                ..base
            };
            let target = LinkRequest {
                target: bad,
                ..base
            };
            let audience = LinkRequest {
                audience: bad,
                ..base
            };
            let body = LinkRequest { body: bad, ..base };
            for request in [gateway, target, audience, body] {
                assert_eq!(request.text(), None, "{request:?}");
            }
        }
    }

    #[test]
    fn the_field_reads_back_and_nothing_else_reads() {
        let field = LinkField {
            gateway: "gtw_1".to_owned(),
            key: "kid_1".to_owned(),
            time: 1_797_667_200,
            nonce: NONCE.to_owned(),
            body: link_body(b"{}"),
            signature: vec![7; 64],
        };
        let value = field.value();
        assert_eq!(LinkField::read(&value), Some(field));
        let bad = [
            String::new(),
            value.replace("gateway=", "gw="),
            value.replace(", key=kid_1", ""),
            format!("{value}, more=1"),
            value.replace("time=1797667200", "time=+1797667200"),
            value.replace("time=1797667200", "time="),
            value.replace(NONCE, "AAEC"),
            value.replace(", signature=", ", signature=AA"),
            value.replace(", body=sha256:", ", body=sha512:"),
            value.replace(", body=sha256:", ", body=sha256:AA"),
            value.replace(&format!(", body={}", link_body(b"{}")), ""),
            value.replace("key=kid_1, time=1797667200", "time=1797667200, key=kid_1"),
        ];
        for bad in bad {
            assert_eq!(LinkField::read(&bad), None, "{bad}");
        }
    }

    #[test]
    fn a_time_counts_sixty_seconds_back_and_ten_ahead() {
        let now = 1_797_667_200;
        for (time, counts) in [
            (now, true),
            (now - 60, true),
            (now - 61, false),
            (now + 10, true),
            (now + 11, false),
        ] {
            assert_eq!(link_fresh(time, now), counts, "{time}");
        }
        assert!(link_fresh(0, 0) && !link_fresh(u64::MAX, 0));
        assert_eq!(link_nonce(&[0; NONCE_BYTES]).len(), 22);
    }
}
