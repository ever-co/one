use std::sync::Arc;
use std::time::Duration;

use super::{Client, Endpoint, S3Error, Secrets, StaticSecrets, tags};

fn endpoint(path_style: bool) -> Endpoint {
    Endpoint {
        name: "archive".into(),
        endpoint: "https://s3.example.test:9443".into(),
        region: "eu-central-1".into(),
        bucket: "backups".into(),
        path_style,
    }
}

fn client(path_style: bool) -> Client {
    Client::new(
        reqwest::Client::new(),
        endpoint(path_style),
        Arc::new(StaticSecrets::new("AKIDEXAMPLE", "not-a-real-secret")),
    )
    .unwrap()
}

#[test]
fn xml_tags_are_read_and_unescaped() {
    let xml = "<R><Part><PartNumber>1</PartNumber><ETag>&quot;ab&quot;</ETag></Part><Part><PartNumber>2</PartNumber><ETag>&quot;cd&quot;</ETag></Part></R>";
    let parts = tags(xml, "Part");
    assert_eq!(parts.len(), 2);
    assert_eq!(tags(&parts[1], "ETag"), vec!["\"cd\"".to_owned()]);
    // Numeric entities, as some stores write quotes (a real server's ListParts did).
    let numeric = "<Part><ETag>&#34;ef&#34;</ETag><Key>a&#x26;b</Key></Part>";
    let part = &tags(numeric, "Part")[0];
    assert_eq!(tags(part, "ETag"), vec!["\"ef\"".to_owned()]);
    assert_eq!(tags(part, "Key"), vec!["a&b".to_owned()]);
    // Decoded once: a key holding the text `&lt;` stays so through its container.
    let nested = "<Contents><Key>x&amp;lt;y &amp; z</Key></Contents>";
    let entry = &tags(nested, "Contents")[0];
    assert_eq!(tags(entry, "Key"), vec!["x&lt;y & z".to_owned()]);
    // Not an entity: left as it is.
    assert_eq!(
        tags("<K>a & b &bogus; &#;</K>", "K"),
        vec!["a & b &bogus; &#;".to_owned()]
    );
}

/// A part's presigned URL names its upload and part, for the bucket's addressing, and carries a
/// signature but never the secret key; `Debug` shows neither.
#[test]
fn presigned_urls_follow_the_addressing_and_hold_no_secret() {
    let path = client(true)
        .presign_part(
            "ever-backups/w/r/x.tar.zst.age",
            "u-1",
            3,
            Duration::from_secs(60),
        )
        .unwrap();
    assert!(
        path.starts_with("https://s3.example.test:9443/backups/ever-backups/w/r/x.tar.zst.age?"),
        "{path}"
    );
    assert!(
        path.contains("partNumber=3") && path.contains("uploadId=u-1"),
        "{path}"
    );
    assert!(path.contains("X-Amz-Signature="), "{path}");
    assert!(!path.contains("not-a-real-secret"));
    let hosted = client(false)
        .presign_get("a/b.json", Duration::from_secs(60))
        .unwrap();
    assert!(
        hosted.starts_with("https://backups.s3.example.test:9443/a/b.json?"),
        "{hosted}"
    );
    let shown = format!("{:?}", client(true));
    assert!(
        !shown.contains("not-a-real-secret") && !shown.contains("AKIDEXAMPLE"),
        "{shown}"
    );
}

struct Missing;

impl Secrets for Missing {
    fn keys(&self) -> Result<(String, String), S3Error> {
        Err(S3Error::new("ACCESS_KEY is not set"))
    }
}

/// Without keys nothing is signed, and the error names what is missing.
#[test]
fn missing_keys_are_named() {
    let c = Client::new(reqwest::Client::new(), endpoint(true), Arc::new(Missing)).unwrap();
    let e = c.presign_get("k", Duration::from_secs(1)).unwrap_err();
    assert_eq!(e.0, "ACCESS_KEY is not set");
    assert!(!e.1, "a missing key may come back");
}

#[test]
fn an_endpoint_without_a_host_is_refused() {
    let e = Client::new(
        reqwest::Client::new(),
        Endpoint {
            endpoint: "not a url".into(),
            ..endpoint(true)
        },
        Arc::new(Missing),
    )
    .unwrap_err();
    assert!(e.starts_with("store `archive`:"), "{e}");
}
