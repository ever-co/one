//! AWS Signature Version 4 for S3 requests (header auth, signed payload hash): enough of the
//! algorithm for GET, PUT and DELETE on objects, tested against AWS's published example.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::macros::format_description;

/// The SHA-256 of an empty body.
pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Lowercase hex SHA-256.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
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

/// What is signed.
pub struct Request<'a> {
    /// `GET`, `PUT`, `DELETE`.
    pub method: &'a str,
    /// The encoded path (`/bucket/key` or `/key`).
    pub path: &'a str,
    /// Lowercase header names and trimmed values, `host` included; any order.
    pub headers: &'a [(String, String)],
    /// Hex SHA-256 of the body (also sent as `x-amz-content-sha256`).
    pub payload_sha256: &'a str,
}

/// The credentials and scope.
pub struct Signer<'a> {
    /// Access key id.
    pub access_key: &'a str,
    /// Secret access key.
    pub secret_key: &'a str,
    /// Region (`us-east-1`; `auto` for R2).
    pub region: &'a str,
}

/// `20130524T000000Z`.
#[must_use]
pub fn amz_date(at: OffsetDateTime) -> String {
    at.format(format_description!(
        "[year][month][day]T[hour][minute][second]Z"
    ))
    .unwrap_or_default()
}

/// The payload hash of a request whose body is not signed (a streamed upload, a presigned URL).
pub const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

/// Canonical headers and the signed-header list of `headers`.
fn canonical_headers(headers: &[(String, String)]) -> (String, String) {
    let mut headers: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    headers.sort();
    let canonical = headers.iter().fold(String::new(), |mut acc, (k, v)| {
        let _ = writeln!(acc, "{k}:{v}");
        acc
    });
    let signed: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    (canonical, signed.join(";"))
}

impl Signer<'_> {
    fn scope(&self, amz_date: &str) -> String {
        let date = amz_date.get(..8).unwrap_or(amz_date);
        format!("{date}/{}/s3/aws4_request", self.region)
    }

    /// The signature of a canonical request at `amz_date`.
    fn signature(&self, canonical: &str, amz_date: &str) -> String {
        let date = amz_date.get(..8).unwrap_or(amz_date);
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{}\n{}",
            self.scope(amz_date),
            sha256_hex(canonical.as_bytes())
        );
        let k_date = hmac(
            format!("AWS4{}", self.secret_key).as_bytes(),
            date.as_bytes(),
        );
        let k_region = hmac(&k_date, self.region.as_bytes());
        let k_service = hmac(&k_region, b"s3");
        let k_signing = hmac(&k_service, b"aws4_request");
        hex::encode(hmac(&k_signing, to_sign.as_bytes()))
    }

    /// The `Authorization` header value for `request` at `amz_date` (`YYYYMMDDTHHMMSSZ`).
    #[must_use]
    pub fn authorization(&self, request: &Request<'_>, amz_date: &str) -> String {
        let (canonical_headers, signed) = canonical_headers(request.headers);
        let canonical = format!(
            "{}\n{}\n\n{canonical_headers}\n{signed}\n{}",
            request.method, request.path, request.payload_sha256
        );
        let signature = self.signature(&canonical, amz_date);
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{},SignedHeaders={signed},Signature={signature}",
            self.access_key,
            self.scope(amz_date)
        )
    }

    /// The query string of a presigned URL for `method` on `path` (encoded), valid `expires_s`
    /// seconds from `amz_date`. Every header of `headers` (`host` included) is signed, so the
    /// request must carry each exactly (a `content-length` bounds what may be uploaded); the
    /// payload is not.
    #[must_use]
    pub fn presign(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        amz_date: &str,
        expires_s: u64,
    ) -> String {
        let (canonical_headers, signed) = canonical_headers(headers);
        let mut query = [
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256".to_owned()),
            (
                "X-Amz-Credential",
                format!("{}/{}", self.access_key, self.scope(amz_date)),
            ),
            ("X-Amz-Date", amz_date.to_owned()),
            ("X-Amz-Expires", expires_s.to_string()),
            ("X-Amz-SignedHeaders", signed.clone()),
        ]
        .map(|(k, v)| (uri_encode(k, false), uri_encode(&v, false)));
        query.sort();
        let query = query
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        let canonical =
            format!("{method}\n{path}\n{query}\n{canonical_headers}\n{signed}\n{UNSIGNED_PAYLOAD}");
        let signature = self.signature(&canonical, amz_date);
        format!("{query}&X-Amz-Signature={signature}")
    }
}

#[cfg(test)]
mod tests {
    use super::{EMPTY_SHA256, Request, Signer, sha256_hex, uri_encode};

    /// AWS's "GET Object" example (Signature Version 4, header-based auth).
    #[test]
    fn matches_the_aws_get_object_example() {
        let signer = Signer {
            access_key: "AKIAIOSFODNN7EXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
        };
        let headers = vec![
            (
                "host".to_owned(),
                "examplebucket.s3.amazonaws.com".to_owned(),
            ),
            ("range".to_owned(), "bytes=0-9".to_owned()),
            ("x-amz-content-sha256".to_owned(), EMPTY_SHA256.to_owned()),
            ("x-amz-date".to_owned(), "20130524T000000Z".to_owned()),
        ];
        let auth = signer.authorization(
            &Request {
                method: "GET",
                path: "/test.txt",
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

    /// AWS's presigned-URL example (Signature Version 4, query parameters): a `GET` of
    /// `test.txt` valid for a day, only `host` signed.
    #[test]
    fn matches_the_aws_presigned_url_example() {
        let signer = Signer {
            access_key: "AKIAIOSFODNN7EXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
        };
        let query = signer.presign(
            "GET",
            "/test.txt",
            &[(
                "host".to_owned(),
                "examplebucket.s3.amazonaws.com".to_owned(),
            )],
            "20130524T000000Z",
            86_400,
        );
        assert_eq!(
            query,
            "X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
        // More signed headers are listed, sorted, and change the signature.
        let bounded = signer.presign(
            "PUT",
            "/test.txt",
            &[
                (
                    "host".to_owned(),
                    "examplebucket.s3.amazonaws.com".to_owned(),
                ),
                ("content-length".to_owned(), "5".to_owned()),
            ],
            "20130524T000000Z",
            900,
        );
        assert!(bounded.contains("X-Amz-SignedHeaders=content-length%3Bhost"));
    }

    #[test]
    fn keys_are_encoded_but_slashes_kept() {
        assert_eq!(uri_encode("a b/c+d~e", true), "a%20b/c%2Bd~e");
        assert_eq!(uri_encode("a/b", false), "a%2Fb");
    }
}
