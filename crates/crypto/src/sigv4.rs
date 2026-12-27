//! AWS Signature Version 4 for S3-compatible object stores (spec 019 decision 17): header-signed
//! requests with a canonical query, and presigned URLs (query auth). Shared by the provisioner's
//! archive client and the S3 double that checks it, so both sides compute one canonical request.
//! Tested against AWS's published examples.

use std::fmt::Write as _;

/// The SHA-256 of an empty body.
pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// The payload hash of a presigned request (the body is not signed).
pub const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

/// The algorithm name.
pub const ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// Lowercase hex SHA-256.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes))
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&key, data).as_ref().to_vec()
}

/// RFC 3986 encoding as SigV4 wants it: unreserved characters stay, `/` stays in paths.
#[must_use]
pub fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b));
            }
            b'/' if keep_slash => out.push('/'),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Decodes `%XX` escapes (and `+` as a space in query values, as servers do).
#[must_use]
pub fn uri_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a raw query string into decoded `(name, value)` pairs, in order.
#[must_use]
pub fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (uri_decode(k), uri_decode(v))
        })
        .collect()
}

/// The canonical query string: every name and value encoded, sorted by name then value.
#[must_use]
pub fn canonical_query(query: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| (uri_encode(k, false), uri_encode(v, false)))
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// The credentials and scope.
#[derive(Clone, Copy)]
pub struct Credentials<'a> {
    /// Access key id.
    pub access_key: &'a str,
    /// Secret access key.
    pub secret_key: &'a str,
    /// Region (`us-east-1`; `auto` for R2; Hetzner: the location, e.g. `fsn1`).
    pub region: &'a str,
}

impl std::fmt::Debug for Credentials<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key", &self.access_key)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

/// What is signed.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// `GET`, `PUT`, `POST`, `DELETE`, `HEAD`.
    pub method: &'a str,
    /// The **encoded** path (`/bucket/key` or `/key`).
    pub path: &'a str,
    /// The decoded query pairs (without `X-Amz-Signature` when checking a presigned URL).
    pub query: &'a [(String, String)],
    /// Header names and values, `host` included; any order. Names are lowercased, values trimmed.
    pub headers: &'a [(String, String)],
    /// Hex SHA-256 of the body, or [`UNSIGNED_PAYLOAD`].
    pub payload_sha256: &'a str,
}

/// `YYYYMMDD` of an `amz_date`.
fn day(amz_date: &str) -> &str {
    amz_date.get(..8).unwrap_or(amz_date)
}

/// The service object storage signs for.
const S3: &str = "s3";

impl Credentials<'_> {
    fn scope(&self, amz_date: &str) -> String {
        self.scope_for(S3, amz_date)
    }

    fn scope_for(&self, service: &str, amz_date: &str) -> String {
        format!("{}/{}/{service}/aws4_request", day(amz_date), self.region)
    }

    /// The signed-header list and the signature of `request` at `amz_date` (`YYYYMMDDTHHMMSSZ`).
    #[must_use]
    pub fn sign(&self, request: &Request<'_>, amz_date: &str) -> (String, String) {
        self.sign_for(S3, request, amz_date)
    }

    /// [`Credentials::sign`] for another service of the same signature scheme
    /// (`secretsmanager`, `ssm`).
    #[must_use]
    pub fn sign_for(
        &self,
        service: &str,
        request: &Request<'_>,
        amz_date: &str,
    ) -> (String, String) {
        let mut headers: Vec<(String, String)> = request
            .headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
            .collect();
        headers.sort();
        let canonical_headers = headers.iter().fold(String::new(), |mut acc, (k, v)| {
            let _ = writeln!(acc, "{k}:{v}");
            acc
        });
        let signed: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
        let signed = signed.join(";");
        let canonical = format!(
            "{}\n{}\n{}\n{canonical_headers}\n{signed}\n{}",
            request.method,
            request.path,
            canonical_query(request.query),
            request.payload_sha256
        );
        let to_sign = format!(
            "{ALGORITHM}\n{amz_date}\n{}\n{}",
            self.scope_for(service, amz_date),
            sha256_hex(canonical.as_bytes())
        );
        let k_date = hmac(
            format!("AWS4{}", self.secret_key).as_bytes(),
            day(amz_date).as_bytes(),
        );
        let k_region = hmac(&k_date, self.region.as_bytes());
        let k_service = hmac(&k_region, service.as_bytes());
        let k_signing = hmac(&k_service, b"aws4_request");
        (signed, hex::encode(hmac(&k_signing, to_sign.as_bytes())))
    }

    /// The `Authorization` header value for a header-signed request to `service`.
    #[must_use]
    pub fn authorization_for(
        &self,
        service: &str,
        request: &Request<'_>,
        amz_date: &str,
    ) -> String {
        let (signed, signature) = self.sign_for(service, request, amz_date);
        format!(
            "{ALGORITHM} Credential={}/{},SignedHeaders={signed},Signature={signature}",
            self.access_key,
            self.scope_for(service, amz_date)
        )
    }

    /// The `Authorization` header value for a header-signed request.
    #[must_use]
    pub fn authorization(&self, request: &Request<'_>, amz_date: &str) -> String {
        let (signed, signature) = self.sign(request, amz_date);
        format!(
            "{ALGORITHM} Credential={}/{},SignedHeaders={signed},Signature={signature}",
            self.access_key,
            self.scope(amz_date)
        )
    }

    /// The query string of a presigned URL for `method` on `path` (encoded) at `host`, valid
    /// `expires_s` seconds from `amz_date`; `extra` are the operation's own parameters
    /// (`partNumber`, `uploadId`, …). Only `host` is signed.
    #[must_use]
    pub fn presign(
        &self,
        method: &str,
        host: &str,
        path: &str,
        extra: &[(String, String)],
        amz_date: &str,
        expires_s: u64,
    ) -> String {
        let mut query: Vec<(String, String)> = extra.to_vec();
        query.extend([
            ("X-Amz-Algorithm".to_owned(), ALGORITHM.to_owned()),
            (
                "X-Amz-Credential".to_owned(),
                format!("{}/{}", self.access_key, self.scope(amz_date)),
            ),
            ("X-Amz-Date".to_owned(), amz_date.to_owned()),
            ("X-Amz-Expires".to_owned(), expires_s.to_string()),
            ("X-Amz-SignedHeaders".to_owned(), "host".to_owned()),
        ]);
        let headers = [("host".to_owned(), host.to_owned())];
        let (_, signature) = self.sign(
            &Request {
                method,
                path,
                query: &query,
                headers: &headers,
                payload_sha256: UNSIGNED_PAYLOAD,
            },
            amz_date,
        );
        query.push(("X-Amz-Signature".to_owned(), signature));
        query
            .iter()
            .map(|(k, v)| format!("{}={}", uri_encode(k, false), uri_encode(v, false)))
            .collect::<Vec<_>>()
            .join("&")
    }
}

/// Constant-time equality of two signatures (their lengths are public).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Why a presigned request is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresignError {
    /// A required `X-Amz-*` parameter is missing or malformed.
    Malformed(&'static str),
    /// The access key is not the expected one.
    UnknownKey,
    /// `X-Amz-Date` + `X-Amz-Expires` is in the past (or the date is in the future).
    Expired,
    /// The signature does not match.
    Signature,
}

/// Checks a presigned request (the server side, as an S3 store does): `query` is the decoded query
/// of the request, `now` the server's `amz_date`, `now_unix` its Unix time, `date_unix` a parser of
/// `X-Amz-Date` to Unix time.
///
/// # Errors
/// [`PresignError`] naming what failed.
#[allow(
    clippy::too_many_arguments,
    reason = "the request's parts, as a server sees them"
)]
pub fn verify_presigned(
    creds: &Credentials<'_>,
    method: &str,
    host: &str,
    path: &str,
    query: &[(String, String)],
    now_unix: i64,
    date_unix: impl Fn(&str) -> Option<i64>,
) -> Result<(), PresignError> {
    let get = |name: &str| {
        query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    if get("X-Amz-Algorithm") != Some(ALGORITHM) {
        return Err(PresignError::Malformed("X-Amz-Algorithm"));
    }
    let credential = get("X-Amz-Credential").ok_or(PresignError::Malformed("X-Amz-Credential"))?;
    let amz_date = get("X-Amz-Date").ok_or(PresignError::Malformed("X-Amz-Date"))?;
    let expires: i64 = get("X-Amz-Expires")
        .and_then(|e| e.parse().ok())
        .ok_or(PresignError::Malformed("X-Amz-Expires"))?;
    let signature = get("X-Amz-Signature").ok_or(PresignError::Malformed("X-Amz-Signature"))?;
    if get("X-Amz-SignedHeaders") != Some("host") {
        return Err(PresignError::Malformed("X-Amz-SignedHeaders"));
    }
    let key = credential.split('/').next().unwrap_or_default();
    if key != creds.access_key {
        return Err(PresignError::UnknownKey);
    }
    let at = date_unix(amz_date).ok_or(PresignError::Malformed("X-Amz-Date"))?;
    if now_unix < at - 900
        || now_unix > at.saturating_add(expires)
        || !(1..=604_800).contains(&expires)
    {
        return Err(PresignError::Expired);
    }
    let unsigned: Vec<(String, String)> = query
        .iter()
        .filter(|(k, _)| k != "X-Amz-Signature")
        .cloned()
        .collect();
    let headers = [("host".to_owned(), host.to_owned())];
    let (_, expected) = creds.sign(
        &Request {
            method,
            path,
            query: &unsigned,
            headers: &headers,
            payload_sha256: UNSIGNED_PAYLOAD,
        },
        amz_date,
    );
    if !ct_eq(expected.as_bytes(), signature.as_bytes()) {
        return Err(PresignError::Signature);
    }
    Ok(())
}

/// Checks a header-signed request: the `Authorization` value must be the one these credentials
/// compute over the headers it names.
///
/// # Errors
/// [`PresignError`] naming what failed.
pub fn verify_header_signed(
    creds: &Credentials<'_>,
    request: &Request<'_>,
    authorization: &str,
    amz_date: &str,
) -> Result<(), PresignError> {
    let rest = authorization
        .strip_prefix(ALGORITHM)
        .ok_or(PresignError::Malformed("Authorization"))?
        .trim();
    let mut credential = None;
    let mut signed = None;
    let mut signature = None;
    for part in rest.split(',') {
        let (k, v) = part.trim().split_once('=').unwrap_or(("", ""));
        match k {
            "Credential" => credential = Some(v),
            "SignedHeaders" => signed = Some(v),
            "Signature" => signature = Some(v),
            _ => {}
        }
    }
    let credential = credential.ok_or(PresignError::Malformed("Credential"))?;
    let signed = signed.ok_or(PresignError::Malformed("SignedHeaders"))?;
    let signature = signature.ok_or(PresignError::Malformed("Signature"))?;
    if credential.split('/').next() != Some(creds.access_key) {
        return Err(PresignError::UnknownKey);
    }
    let names: Vec<&str> = signed.split(';').collect();
    for required in ["host", "x-amz-content-sha256", "x-amz-date"] {
        if !names.contains(&required) {
            return Err(PresignError::Malformed("SignedHeaders"));
        }
    }
    let headers: Vec<(String, String)> = request
        .headers
        .iter()
        .filter(|(k, _)| names.contains(&k.to_ascii_lowercase().as_str()))
        .cloned()
        .collect();
    let (_, expected) = creds.sign(
        &Request {
            headers: &headers,
            ..*request
        },
        amz_date,
    );
    if !ct_eq(expected.as_bytes(), signature.as_bytes()) {
        return Err(PresignError::Signature);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Credentials, EMPTY_SHA256, PresignError, Request, canonical_query, parse_query, sha256_hex,
        uri_decode, uri_encode, verify_header_signed, verify_presigned,
    };

    const CREDS: Credentials<'static> = Credentials {
        access_key: "AKIAIOSFODNN7EXAMPLE",
        secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        region: "us-east-1",
    };

    fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// AWS's documented example for another service (`iam`, "ListUsers"): the scope and the
    /// signing key carry the service's name.
    #[test]
    fn matches_the_aws_example_for_another_service() {
        let creds = Credentials {
            access_key: "AKIDEXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
        };
        let headers = h(&[
            (
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8",
            ),
            ("host", "iam.amazonaws.com"),
            ("x-amz-date", "20150830T123600Z"),
        ]);
        let request = Request {
            method: "GET",
            path: "/",
            query: &h(&[("Action", "ListUsers"), ("Version", "2010-05-08")]),
            headers: &headers,
            payload_sha256: EMPTY_SHA256,
        };
        let (signed, signature) = creds.sign_for("iam", &request, "20150830T123600Z");
        assert_eq!(signed, "content-type;host;x-amz-date");
        assert_eq!(
            signature,
            "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
        assert_eq!(
            creds.authorization_for("iam", &request, "20150830T123600Z"),
            format!(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request,{}{signature}",
                "SignedHeaders=content-type;host;x-amz-date,Signature="
            )
        );
        // Signed for object storage, the same request has another signature (control).
        assert_ne!(creds.sign(&request, "20150830T123600Z").1, signature);
    }

    /// AWS's "GET Object" example (header-based auth).
    #[test]
    fn matches_the_aws_get_object_example() {
        let headers = h(&[
            ("host", "examplebucket.s3.amazonaws.com"),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", EMPTY_SHA256),
            ("x-amz-date", "20130524T000000Z"),
        ]);
        let auth = CREDS.authorization(
            &Request {
                method: "GET",
                path: "/test.txt",
                query: &[],
                headers: &headers,
                payload_sha256: EMPTY_SHA256,
            },
            "20130524T000000Z",
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,\
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date,\
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        assert_eq!(sha256_hex(b""), EMPTY_SHA256);
    }

    /// AWS's "GET Bucket (List Objects)" example: a canonical query with two parameters.
    #[test]
    fn matches_the_aws_list_objects_example() {
        let headers = h(&[
            ("host", "examplebucket.s3.amazonaws.com"),
            ("x-amz-content-sha256", EMPTY_SHA256),
            ("x-amz-date", "20130524T000000Z"),
        ]);
        let query = h(&[("max-keys", "2"), ("prefix", "J")]);
        let (_, signature) = CREDS.sign(
            &Request {
                method: "GET",
                path: "/",
                query: &query,
                headers: &headers,
                payload_sha256: EMPTY_SHA256,
            },
            "20130524T000000Z",
        );
        assert_eq!(
            signature,
            "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
        );
    }

    /// AWS's presigned URL example (query auth, 86400 s).
    #[test]
    fn matches_the_aws_presigned_url_example() {
        let query = CREDS.presign(
            "GET",
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            &[],
            "20130524T000000Z",
            86_400,
        );
        assert!(
            query.ends_with(
                "X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
            ),
            "{query}"
        );
        let parsed = parse_query(&query);
        let at = |_: &str| Some(1_369_353_600);
        assert_eq!(
            verify_presigned(
                &CREDS,
                "GET",
                "examplebucket.s3.amazonaws.com",
                "/test.txt",
                &parsed,
                1_369_353_600 + 10,
                at
            ),
            Ok(())
        );
        // Known-bad controls: another path, another method, expired, tampered, another key.
        assert_eq!(
            verify_presigned(
                &CREDS,
                "GET",
                "examplebucket.s3.amazonaws.com",
                "/other.txt",
                &parsed,
                1_369_353_610,
                at
            ),
            Err(PresignError::Signature)
        );
        assert_eq!(
            verify_presigned(
                &CREDS,
                "PUT",
                "examplebucket.s3.amazonaws.com",
                "/test.txt",
                &parsed,
                1_369_353_610,
                at
            ),
            Err(PresignError::Signature)
        );
        assert_eq!(
            verify_presigned(
                &CREDS,
                "GET",
                "examplebucket.s3.amazonaws.com",
                "/test.txt",
                &parsed,
                1_369_353_600 + 86_401,
                at
            ),
            Err(PresignError::Expired)
        );
        let mut tampered = parsed.clone();
        if let Some(e) = tampered.iter_mut().find(|(k, _)| k == "X-Amz-Expires") {
            e.1 = "604800".into();
        }
        assert_eq!(
            verify_presigned(
                &CREDS,
                "GET",
                "examplebucket.s3.amazonaws.com",
                "/test.txt",
                &tampered,
                1_369_353_610,
                at
            ),
            Err(PresignError::Signature)
        );
        let other = Credentials {
            access_key: "OTHER",
            ..CREDS
        };
        assert_eq!(
            verify_presigned(
                &other,
                "GET",
                "examplebucket.s3.amazonaws.com",
                "/test.txt",
                &parsed,
                1_369_353_610,
                at
            ),
            Err(PresignError::UnknownKey)
        );
    }

    #[test]
    fn header_signed_requests_verify() {
        let headers = h(&[
            ("host", "127.0.0.1:9553"),
            ("x-amz-content-sha256", EMPTY_SHA256),
            ("x-amz-date", "20261025T120000Z"),
        ]);
        let query = h(&[("uploads", "")]);
        let request = Request {
            method: "POST",
            path: "/bucket/a%20b",
            query: &query,
            headers: &headers,
            payload_sha256: EMPTY_SHA256,
        };
        let auth = CREDS.authorization(&request, "20261025T120000Z");
        assert_eq!(
            verify_header_signed(&CREDS, &request, &auth, "20261025T120000Z"),
            Ok(())
        );
        let other = Request {
            path: "/bucket/other",
            ..request
        };
        assert_eq!(
            verify_header_signed(&CREDS, &other, &auth, "20261025T120000Z"),
            Err(PresignError::Signature)
        );
    }

    #[test]
    fn encoding_round_trips() {
        assert_eq!(uri_encode("a b/c+d~e", true), "a%20b/c%2Bd~e");
        assert_eq!(uri_encode("a/b", false), "a%2Fb");
        assert_eq!(uri_decode("a%20b%2Fc"), "a b/c");
        assert_eq!(
            canonical_query(&h(&[("uploadId", "x y"), ("partNumber", "2")])),
            "partNumber=2&uploadId=x%20y"
        );
        assert_eq!(
            parse_query("uploads&partNumber=3"),
            h(&[("uploads", ""), ("partNumber", "3")])
        );
    }
}
