//! A-H15-1 on a real S3 implementation: the S3 sandbox (`tools/s3-sandbox`). Skipped with a
//! message unless `S3_SANDBOX_ENV` names a sandbox's `sandbox.env`.

#![allow(clippy::print_stderr, reason = "a skipped test says why")]

use std::collections::BTreeMap;

use bytes::Bytes;
use ever_one_backup_api::{
    BackupDestination as _, DestinationConfig, DestinationSecrets, conformance,
};

use crate::S3Provider;

/// The sandbox's facts, or `None` (the test is skipped).
fn sandbox() -> Option<BTreeMap<String, String>> {
    let Ok(path) = std::env::var("S3_SANDBOX_ENV") else {
        eprintln!("skipped: S3_SANDBOX_ENV names no S3 sandbox (tools/s3-sandbox/up.sh)");
        return None;
    };
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    Some(
        text.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            .collect(),
    )
}

/// The conformance suite passes on a real S3 server, under a fresh prefix; `check` answers, and
/// the probe leaves nothing.
#[tokio::test]
async fn sandbox_a_real_s3_server_conforms() {
    let Some(env) = sandbox() else { return };
    let prefix = format!(
        "conformance-{}",
        ulid::Ulid::new().to_string().to_lowercase()
    );
    let config = DestinationConfig {
        id: "bkd_sandbox".into(),
        provider: "s3".into(),
        endpoint: Some(env["S3_SANDBOX_ENDPOINT"].clone()),
        region: Some(env["S3_SANDBOX_REGION"].clone()),
        bucket: Some(env["S3_SANDBOX_BUCKET"].clone()),
        prefix,
        path_style: true,
    };
    let secrets = DestinationSecrets(BTreeMap::from([
        (
            "access_key".to_owned(),
            env["S3_SANDBOX_ACCESS_KEY"].clone(),
        ),
        (
            "secret_key".to_owned(),
            env["S3_SANDBOX_SECRET_KEY"].clone(),
        ),
    ]));
    // The sandbox listens on loopback.
    let dest = S3Provider::new(true, false)
        .unwrap()
        .destination(&config, &secrets)
        .unwrap();
    let health = dest.check().await.unwrap();
    eprintln!("sandbox health: {health:?}");
    let failures = conformance::failures(&dest, "suite/").await;
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        dest.list("").await.unwrap().is_empty(),
        "the suite cleans up"
    );
    // The control: an object put is listed under the prefix, and goes.
    dest.put("left.json", Bytes::from_static(b"{}"))
        .await
        .unwrap();
    assert_eq!(dest.list("").await.unwrap().len(), 1);
    dest.delete("left.json").await.unwrap();
}
