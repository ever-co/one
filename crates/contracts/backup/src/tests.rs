use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use crate::fake::{FakeDestination, FakeProvider};
use crate::manifest::{
    BackupManifest, ManifestError, ManifestSource, SignedManifest, generate_signing_key, public_key,
};
use crate::{
    BackupDestination as _, BackupDestinations, BackupError, BackupProofs, DestinationConfig,
    DestinationSecrets, ProofSubject, Proven, conformance, events, manifest_key, object_key,
    streamed_copy,
};

/// Decision 17: an object's key names its workspace, resource, month and id; its manifest sits
/// beside it; a part that could leave its place is refused.
#[test]
fn object_keys_follow_the_layout_and_refuse_escapes() {
    let key = object_key("ws_1", "res_2", 2026, 3, "bk_01").unwrap();
    assert_eq!(key, "ever-backups/ws_1/res_2/2026/03/bk_01.tar.zst.age");
    assert_eq!(
        manifest_key(&key),
        "ever-backups/ws_1/res_2/2026/03/bk_01.json"
    );
    for bad in ["", "..", ".", "a/b"] {
        assert!(object_key(bad, "r", 2026, 1, "bk").is_err(), "{bad}");
        assert!(object_key("w", "r", 2026, 1, bad).is_err(), "{bad}");
    }
    assert!(object_key("w", "r", 2026, 13, "bk").is_err());
    assert!(object_key("w", "r", 2026, 0, "bk").is_err());
}

fn manifest() -> BackupManifest {
    BackupManifest {
        format: "tar+zstd+age/v1".into(),
        backup_id: "bk_01".into(),
        workspace: Some("ws_1".into()),
        source: ManifestSource {
            kind: "database".into(),
            id: "res_2".into(),
            name: "main".into(),
            engine: "postgres".into(),
            version: "17".into(),
            method: "pg_dump".into(),
        },
        object_key: "ever-backups/ws_1/res_2/2026/03/bk_01.tar.zst.age".into(),
        created_at: 1_772_000_000,
        bytes_plain: 1000,
        bytes_cipher: 1100,
        file_count: 3,
        sha256_tar: "a".repeat(64),
        sha256_cipher: "b".repeat(64),
        recipients: vec!["fp1".into()],
    }
}

/// A-H15-14 (its manifest half): a signed manifest round-trips through its JSON and verifies; a
/// changed field, another key, or a broken signature fails.
#[test]
fn a_tampered_manifest_fails_its_signature() {
    let key = generate_signing_key().unwrap();
    let public = public_key(&key).unwrap();
    let signed = SignedManifest::sign(&manifest(), &key).unwrap();
    let read = SignedManifest::from_json(&signed.to_json().unwrap()).unwrap();
    assert_eq!(read.verify(&public).unwrap(), manifest());
    let mut tampered = read.clone();
    tampered.manifest = tampered
        .manifest
        .replace("\"bytes_cipher\":", "\"bytes_cipher\":1");
    assert_ne!(tampered.manifest, read.manifest);
    assert_eq!(tampered.verify(&public), Err(ManifestError::Signature));
    // A newer writer's field this version does not know: still verifies, and is read past.
    let mut newer: serde_json::Value = serde_json::from_str(&read.manifest).unwrap();
    newer["added_later"] = serde_json::json!({"x": 1});
    let newer = SignedManifest::sign_text(newer.to_string(), &key).unwrap();
    assert_eq!(newer.verify(&public).unwrap(), manifest());
    let other = public_key(&generate_signing_key().unwrap()).unwrap();
    assert!(matches!(
        read.verify(&other),
        Err(ManifestError::OtherKey(_))
    ));
    let mut broken = read;
    broken.signature = "AAAA".into();
    assert_eq!(broken.verify(&public), Err(ManifestError::Signature));
    assert_eq!(
        SignedManifest::sign(&manifest(), b"no key").unwrap_err(),
        ManifestError::Key
    );
}

/// Decision 4: with no prover installed the gate answers `NeedsBackup` (it fails closed).
#[tokio::test]
async fn the_gate_fails_closed_without_a_prover() {
    let subject = ProofSubject {
        workspace: None,
        kind: "database".into(),
        id: "res_1".into(),
    };
    let answer = BackupProofs::new()
        .prove(&subject, Duration::from_hours(24))
        .await
        .unwrap();
    assert!(matches!(answer, Proven::NeedsBackup { .. }), "{answer:?}");
}

/// Decision 35: an event carries only allow-listed fields.
#[test]
fn events_carry_only_allowed_fields() {
    assert!(events::allowed(
        &serde_json::json!({ "resource": "res_1", "backup_id": "bk_1" })
    ));
    assert!(!events::allowed(&serde_json::json!({ "url": "https://…" })));
    assert!(!events::allowed(&serde_json::json!("not an object")));
    assert_eq!(events::ALL.len(), 10);
}

/// A-H15-1 on `backup-fake`: the conformance suite passes.
#[tokio::test]
async fn the_fake_destination_conforms() {
    let failures = conformance::failures(&FakeDestination::new(), "conformance/").await;
    assert!(failures.is_empty(), "{failures:?}");
}

/// The fake's hooks: a refused destination fails every call (scenario 6), a lost object is gone
/// (scenario 2), a flipped bit changes one byte (A-H15-3).
#[tokio::test]
async fn the_fakes_hooks_refuse_lose_and_flip() {
    let d = FakeDestination::new();
    d.put("k", Bytes::from_static(b"abc")).await.unwrap();
    d.flip("k", 1);
    assert_eq!(d.object("k").unwrap().as_ref(), b"acc");
    d.refuse(true);
    assert!(matches!(d.check().await, Err(BackupError::Refused(_))));
    assert!(d.head("k").await.is_err());
    d.refuse(false);
    d.lose("k");
    assert_eq!(d.head("k").await.unwrap(), None);
}

/// A streamed copy between two destinations moves the bytes across parts, and a short source is
/// refused, leaving no upload open at the target.
#[tokio::test]
async fn a_streamed_copy_moves_every_part() {
    let (a, b) = (FakeDestination::new(), FakeDestination::new());
    let bytes = conformance::pattern(usize::try_from(crate::COPY_PART).unwrap() + 100, 3);
    a.put("x", Bytes::from(bytes.clone())).await.unwrap();
    streamed_copy(&a, "x", &b, "y").await.unwrap();
    assert_eq!(b.object("y").unwrap().as_ref(), &bytes[..]);
    assert!(matches!(
        streamed_copy(&a, "absent", &b, "z").await,
        Err(BackupError::NotFound(_))
    ));
    assert_eq!(
        b.list_incomplete_uploads("").await.unwrap(),
        [] as [crate::IncompleteUpload; 0]
    );
}

/// The registry opens a destination with its provider, and names a provider not in the build.
#[test]
fn the_registry_opens_by_provider() {
    let registry = BackupDestinations::new();
    let fake = FakeProvider::new();
    registry.register(Arc::new(fake.clone()));
    assert_eq!(registry.ids(), ["fake"]);
    let config = DestinationConfig {
        id: "bkd_1".into(),
        provider: "fake".into(),
        ..DestinationConfig::default()
    };
    let opened = registry
        .open(&config, &DestinationSecrets::default())
        .unwrap();
    assert_eq!(opened.provider(), "fake");
    let missing = DestinationConfig {
        provider: "sftp".into(),
        ..config
    };
    assert!(matches!(
        registry.open(&missing, &DestinationSecrets::default()),
        Err(BackupError::Unsupported(_))
    ));
    let secrets = DestinationSecrets(
        [("secret_key".to_owned(), "hidden-value".to_owned())]
            .into_iter()
            .collect(),
    );
    assert!(!format!("{secrets:?}").contains("hidden-value"));
}
