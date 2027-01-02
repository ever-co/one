use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use ever_one_backup_api::{
    BackupDestination as _, BackupError, DestinationConfig, DestinationSecrets, UploadPlan,
    conformance,
};
use ever_one_provisioner_mocks::s3::{S3Config, S3Mock};
use futures_util::StreamExt as _;

use super::{MIN_PART, S3Destination, S3Provider, presets};

const BUCKET: &str = "ever-one-archive-test";

fn config(endpoint: &str, prefix: &str) -> DestinationConfig {
    DestinationConfig {
        id: "bkd_test".into(),
        provider: "s3".into(),
        endpoint: Some(endpoint.to_owned()),
        region: Some("us-east-1".into()),
        bucket: Some(BUCKET.into()),
        prefix: prefix.into(),
        path_style: true,
    }
}

fn secrets(s3: &S3Mock) -> DestinationSecrets {
    let (access, secret, _) = s3.credentials();
    DestinationSecrets(BTreeMap::from([
        ("access_key".to_owned(), access),
        ("secret_key".to_owned(), secret),
    ]))
}

async fn double(prefix: &str) -> (S3Mock, S3Destination) {
    let s3 = S3Mock::spawn(S3Config::default()).await.unwrap();
    let provider = S3Provider::new(true, false).unwrap();
    let dest = provider
        .destination(&config(&s3.base_url, prefix), &secrets(&s3))
        .unwrap();
    (s3, dest)
}

async fn read(dest: &S3Destination, key: &str, range: Option<(u64, u64)>) -> Vec<u8> {
    let mut stream = dest.get_range(key, range).await.unwrap();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk.unwrap());
    }
    out
}

/// A-H15-1 on the in-repo S3 double: the conformance suite passes, and every key is under the
/// destination's prefix.
#[tokio::test]
async fn the_s3_double_conforms() {
    let (s3, dest) = double("team/backups/").await;
    let failures = conformance::failures(&dest, "conformance/").await;
    assert!(failures.is_empty(), "{failures:?}");
    dest.put("k.json", Bytes::from_static(b"{}")).await.unwrap();
    assert_eq!(
        s3.object(BUCKET, "team/backups/k.json").as_deref(),
        Some(&b"{}"[..])
    );
    assert_eq!(s3.open_uploads(), 0);
}

/// `check` reads the bucket's versioning, no object lock and a clock within a minute, and leaves
/// no version of its probe behind.
#[tokio::test]
async fn check_reports_the_bucket_and_leaves_no_probe() {
    let (s3, dest) = double("p").await;
    let health = dest.check().await.unwrap();
    assert_eq!(health.versioning, Some(true));
    assert_eq!(health.object_lock_days, None);
    assert!(
        health.clock_skew_s.is_some_and(|s| s.abs() < 60),
        "{health:?}"
    );
    assert_eq!(
        s3.versions(BUCKET, "p/"),
        Vec::<ever_one_provisioner_mocks::ObjectVersion>::new()
    );
}

/// A node uploads through the plan's presigned URLs with no credential; One completes it from
/// the parts the store holds.
#[tokio::test]
async fn parts_put_to_presigned_urls_complete() {
    let (_s3, dest) = double("").await;
    let key = "w/r/2026/12/b1.tar.zst.age";
    let plan = dest.begin_upload(key, MIN_PART).await.unwrap();
    let UploadPlan::PartUrls {
        upload_id, urls, ..
    } = plan
    else {
        panic!("s3 plans part URLs");
    };
    assert_eq!(urls.len(), 16);
    let size = usize::try_from(MIN_PART).unwrap();
    let first = vec![7_u8; size];
    let http = reqwest::Client::new();
    let put = http.put(&urls[0].url).body(first).send().await.unwrap();
    assert!(put.status().is_success(), "{}", put.status());
    let more = dest.part_urls(key, &upload_id, 2, 1).await.unwrap();
    assert_eq!(more[0].number, 2);
    let put = http
        .put(&more[0].url)
        .body(vec![9_u8; 10])
        .send()
        .await
        .unwrap();
    assert!(put.status().is_success());
    assert_eq!(
        dest.complete_upload(key, &upload_id).await.unwrap(),
        MIN_PART + 10
    );
    let tail = read(&dest, key, Some((MIN_PART - 1, MIN_PART + 9))).await;
    assert_eq!(tail[0], 7);
    assert_eq!(&tail[1..], &[9_u8; 10]);
    assert!(dest.presign_get(key, Duration::from_secs(60)).await.is_ok());
    assert!(
        dest.presign_get(key, Duration::from_hours(8 * 24))
            .await
            .is_err()
    );
}

/// Keys, ranges, part sizes and part numbers outside the rules are refused before any request.
#[tokio::test]
async fn bad_keys_ranges_and_parts_are_refused() {
    let (s3, dest) = double("x").await;
    let before = s3.requests();
    for key in ["", "/a", "a/../b", "a//b", "./a", "a\\b"] {
        assert!(
            matches!(
                dest.put(key, Bytes::from_static(b"x")).await,
                Err(BackupError::Invalid(_))
            ),
            "{key}"
        );
    }
    assert!(matches!(
        dest.get_range("a", Some((5, 2))).await.map(|_| ()),
        Err(BackupError::Invalid(_))
    ));
    assert!(matches!(
        dest.begin_upload("a", 1024).await,
        Err(BackupError::Invalid(_))
    ));
    assert!(matches!(
        dest.upload_part("a", "u", 0, Bytes::new()).await,
        Err(BackupError::Invalid(_))
    ));
    assert!(matches!(
        dest.part_urls("a", "u", 9_999, 5).await,
        Err(BackupError::Invalid(_))
    ));
    assert_eq!(s3.requests(), before, "nothing reached the store");
}

/// A destination needs a public `https` endpoint (`http` to this machine only on a loopback
/// installation, private addresses only when allowed), a bucket, both keys and a relative prefix.
#[tokio::test]
async fn configurations_are_checked() {
    let s3 = S3Mock::spawn(S3Config::default()).await.unwrap();
    let keys = secrets(&s3);
    let strict = S3Provider::new(false, false).unwrap();
    let loopback = S3Provider::new(true, false).unwrap();
    let private = S3Provider::new(false, true).unwrap();
    let refused = |p: &S3Provider, c: DestinationConfig, k: &DestinationSecrets| {
        matches!(p.destination(&c, k), Err(BackupError::Invalid(_)))
    };
    // The control: the double on a loopback installation opens.
    assert!(
        loopback
            .destination(&config(&s3.base_url, ""), &keys)
            .is_ok()
    );
    assert!(refused(&strict, config(&s3.base_url, ""), &keys));
    assert!(refused(
        &strict,
        config("http://store.example.com", ""),
        &keys
    ));
    assert!(refused(&strict, config("https://10.0.0.5", ""), &keys));
    assert!(
        private
            .destination(&config("https://10.0.0.5", ""), &keys)
            .is_ok()
    );
    assert!(refused(
        &private,
        config("https://169.254.169.254", ""),
        &keys
    ));
    assert!(refused(
        &strict,
        config("https://store.example.com/path", ""),
        &keys
    ));
    assert!(
        strict
            .destination(&config("https://store.example.com", "team/a"), &keys)
            .is_ok()
    );
    assert!(refused(
        &strict,
        config("https://store.example.com", "../up"),
        &keys
    ));
    let mut no_bucket = config("https://store.example.com", "");
    no_bucket.bucket = None;
    assert!(refused(&strict, no_bucket, &keys));
    assert!(refused(
        &strict,
        config("https://store.example.com", ""),
        &DestinationSecrets::default()
    ));
}

/// Presets have distinct ids; an endpoint is an `https` pattern whose placeholders are the ones a
/// form fills, or empty (typed in whole); the neutral fallbacks are there.
#[test]
fn presets_are_distinct_https_patterns() {
    let all = presets();
    let mut ids: Vec<&str> = all.iter().map(|p| p.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), all.len());
    for p in &all {
        let filled = p
            .endpoint
            .replace("{region}", "eu-1")
            .replace("{account}", "acct")
            .replace("{host}", "store.example.com");
        assert!(
            p.endpoint.is_empty()
                || (filled.starts_with("https://")
                    && !filled.contains(['{', '}'])
                    && ever_one_outbound::public::check_url(&filled, false, false).is_ok()),
            "{}: {}",
            p.id,
            p.endpoint
        );
    }
    for fallback in ["s3-virtual-host", "s3-path-style", "custom"] {
        assert!(ids.contains(&fallback), "{fallback}");
    }
}
