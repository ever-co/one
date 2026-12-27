//! Prometheus remote write 1.0: a `WriteRequest` in protobuf, compressed with snappy's block
//! format, sent by `POST` with the protocol's headers. The protobuf is small enough to write by
//! hand: `WriteRequest { repeated TimeSeries timeseries = 1 }`, `TimeSeries { repeated Label
//! labels = 1; repeated Sample samples = 2 }`, `Label { string name = 1; string value = 2 }`,
//! `Sample { double value = 1; int64 timestamp = 2 }` (milliseconds).

use std::collections::BTreeMap;
use std::fmt;

/// One series of a write: its labels (`__name__` among them; sorted, as the protocol asks) and its
/// samples (milliseconds, value), oldest first.
#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    /// The labels, `__name__` included.
    pub labels: BTreeMap<String, String>,
    /// The samples.
    pub samples: Vec<(i64, f64)>,
}

/// How a request proves who sends it.
#[derive(Clone, Default)]
pub enum Auth {
    /// No credential.
    #[default]
    None,
    /// HTTP basic.
    Basic {
        /// The user.
        username: String,
        /// The password.
        password: String,
    },
    /// A bearer token.
    Bearer(String),
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Basic { username, .. } => f
                .debug_struct("Basic")
                .field("username", username)
                .field("password", &"[REDACTED]")
                .finish(),
            Self::Bearer(_) => f.write_str("Bearer([REDACTED])"),
        }
    }
}

impl Auth {
    /// `request` with the credential.
    pub fn apply(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self {
            Self::None => request,
            Self::Basic { username, password } => request.basic_auth(username, Some(password)),
            Self::Bearer(token) => request.bearer_auth(token),
        }
    }
}

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        #[allow(clippy::cast_possible_truncation, reason = "the low seven bits")]
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    #[allow(clippy::cast_possible_truncation, reason = "below 0x80")]
    out.push(v as u8);
}

fn delimited(out: &mut Vec<u8>, field: u8, bytes: &[u8]) {
    out.push((field << 3) | 2);
    varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// The protobuf `WriteRequest` of `series`.
#[must_use]
pub fn encode(series: &[Series]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut ts = Vec::new();
    let mut part = Vec::new();
    for s in series {
        ts.clear();
        for (name, value) in &s.labels {
            part.clear();
            delimited(&mut part, 1, name.as_bytes());
            delimited(&mut part, 2, value.as_bytes());
            delimited(&mut ts, 1, &part);
        }
        for (at_ms, value) in &s.samples {
            part.clear();
            part.push((1 << 3) | 1);
            part.extend_from_slice(&value.to_le_bytes());
            part.push(2 << 3);
            #[allow(
                clippy::cast_sign_loss,
                reason = "protobuf's int64 is the two's complement varint"
            )]
            varint(&mut part, *at_ms as u64);
            delimited(&mut ts, 2, &part);
        }
        delimited(&mut out, 1, &ts);
    }
    out
}

/// The request body: [`encode`] compressed with snappy's block format.
///
/// # Errors
/// When snappy refuses the input (larger than it can frame).
pub fn body(series: &[Series]) -> Result<Vec<u8>, String> {
    snap::raw::Encoder::new()
        .compress_vec(&encode(series))
        .map_err(|e| e.to_string())
}

/// Why a write did not land.
#[derive(Debug)]
pub struct Refused {
    /// The receiver's status, when it answered.
    pub status: Option<u16>,
    /// What went wrong (the receiver's answer, cut short).
    pub message: String,
}

impl Refused {
    /// Whether retrying may help: no answer, `429` or a `5xx` (as the protocol says).
    #[must_use]
    pub fn transient(&self) -> bool {
        self.status.is_none_or(|s| s == 429 || s >= 500)
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(f, "{status}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

/// Sends `series` to `url` (a remote-write endpoint, `…/api/v1/write`).
///
/// # Errors
/// [`Refused`] when the receiver cannot be reached or answers other than `2xx`.
pub async fn send(
    client: &reqwest::Client,
    url: &str,
    auth: &Auth,
    series: &[Series],
) -> Result<(), Refused> {
    let body = body(series).map_err(|message| Refused {
        status: None,
        message,
    })?;
    let request = client
        .post(url)
        .header("content-encoding", "snappy")
        .header("content-type", "application/x-protobuf")
        .header("x-prometheus-remote-write-version", "0.1.0")
        .body(body);
    let answer = auth.apply(request).send().await.map_err(|e| Refused {
        status: None,
        message: e.without_url().to_string(),
    })?;
    let status = answer.status();
    if status.is_success() {
        return Ok(());
    }
    let text = answer.text().await.unwrap_or_default();
    Err(Refused {
        status: Some(status.as_u16()),
        message: text.chars().take(300).collect(),
    })
}

/// A reader of [`encode`]'s output, for tests here and in other crates' receivers.
pub mod decode {
    use std::collections::BTreeMap;

    use super::Series;

    fn varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = *bytes.get(*at)?;
            *at += 1;
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Some(v);
            }
        }
        None
    }

    /// The fields of one message: (field, wire type, payload) where a varint's payload is empty
    /// and its value is in the second slot.
    fn fields(bytes: &[u8]) -> Option<Vec<(u64, u64, &[u8])>> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            let key = varint(bytes, &mut at)?;
            match key & 7 {
                0 => {
                    let v = varint(bytes, &mut at)?;
                    out.push((key >> 3, v, &bytes[at..at]));
                }
                1 => {
                    let end = at.checked_add(8)?;
                    out.push((key >> 3, 1, bytes.get(at..end)?));
                    at = end;
                }
                2 => {
                    let len = usize::try_from(varint(bytes, &mut at)?).ok()?;
                    let end = at.checked_add(len)?;
                    out.push((key >> 3, 2, bytes.get(at..end)?));
                    at = end;
                }
                _ => return None,
            }
        }
        Some(out)
    }

    /// The series of a snappy-compressed `WriteRequest`, or `None` when it is not one.
    #[must_use]
    pub fn body(compressed: &[u8]) -> Option<Vec<Series>> {
        let raw = snap::raw::Decoder::new().decompress_vec(compressed).ok()?;
        let mut out = Vec::new();
        for (field, _, ts) in fields(&raw)? {
            if field != 1 {
                continue;
            }
            let mut series = Series {
                labels: BTreeMap::new(),
                samples: Vec::new(),
            };
            for (field, _, part) in fields(ts)? {
                let inner = fields(part)?;
                if field == 1 {
                    let text = |n: u64| {
                        inner
                            .iter()
                            .find(|(f, _, _)| *f == n)
                            .map(|(_, _, b)| String::from_utf8_lossy(b).into_owned())
                            .unwrap_or_default()
                    };
                    series.labels.insert(text(1), text(2));
                } else if field == 2 {
                    let mut value = 0.0;
                    let mut at = 0;
                    for (f, v, b) in inner {
                        if f == 1 {
                            value = f64::from_le_bytes(b.try_into().ok()?);
                        } else if f == 2 {
                            #[allow(clippy::cast_possible_wrap, reason = "int64's varint")]
                            {
                                at = v as i64;
                            }
                        }
                    }
                    series.samples.push((at, value));
                }
            }
            out.push(series);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Auth, Refused, Series, body, decode, encode};

    fn series() -> Vec<Series> {
        vec![
            Series {
                labels: BTreeMap::from([
                    ("__name__".to_owned(), "proc_cpu_percent".to_owned()),
                    ("resource".to_owned(), "res_1".to_owned()),
                ]),
                samples: vec![(1_700_000_000_000, 42.5), (1_700_000_060_000, -1.25)],
            },
            Series {
                labels: BTreeMap::from([("__name__".to_owned(), "node_load1".to_owned())]),
                samples: vec![(1_700_000_000_000, 0.0)],
            },
        ]
    }

    #[test]
    fn a_write_request_reads_back() {
        let compressed = body(&series()).unwrap();
        assert_eq!(decode::body(&compressed).unwrap(), series());
    }

    #[test]
    fn a_label_is_a_nested_message() {
        let one = vec![Series {
            labels: BTreeMap::from([("a".to_owned(), "b".to_owned())]),
            samples: Vec::new(),
        }];
        // timeseries(1) { labels(1) { name(1) "a", value(2) "b" } }
        assert_eq!(
            encode(&one),
            [0x0a, 0x08, 0x0a, 0x06, 0x0a, 0x01, b'a', 0x12, 0x01, b'b']
        );
    }

    #[test]
    fn only_no_answer_429_and_5xx_are_retried() {
        let r = |status| Refused {
            status,
            message: String::new(),
        };
        assert!(r(None).transient());
        assert!(r(Some(429)).transient());
        assert!(r(Some(503)).transient());
        assert!(!r(Some(400)).transient());
        assert!(!r(Some(401)).transient());
    }

    #[test]
    fn a_credential_is_never_printed() {
        let basic = Auth::Basic {
            username: "ops".into(),
            password: "pa55word-x".into(),
        };
        let bearer = Auth::Bearer("tok-3n".into());
        let printed = format!("{basic:?} {bearer:?}");
        assert!(!printed.contains("pa55word-x") && !printed.contains("tok-3n"));
        assert!(printed.contains("ops"));
    }
}
