use std::path::PathBuf;

use bytes::Bytes;
use ever_one_backup_api::{
    BackupDestination as _, BackupError, DestinationConfig, DestinationProvider as _,
    DestinationSecrets, UploadPlan, conformance,
};

use super::{FsDestination, FsProvider};

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir() -> Dir {
    Dir(std::env::temp_dir().join(format!("backup-fs-{}", ulid::Ulid::new())))
}

/// A-H15-1 on `backup-fs`: the conformance suite passes.
#[tokio::test]
async fn the_fs_destination_conforms() {
    let d = dir();
    let failures = conformance::failures(&FsDestination::new(d.0.clone()), "conformance/").await;
    assert!(failures.is_empty(), "{failures:?}");
}

/// A writer on this disk writes the object whole at the plan's path; completing it moves it in
/// place, and the upload's directory is gone.
#[tokio::test]
async fn a_local_writer_completes_through_the_plans_path() {
    let d = dir();
    let dest = FsDestination::new(d.0.clone());
    let plan = dest.begin_upload("a/b.tar.zst.age", 1024).await.unwrap();
    let UploadPlan::LocalPath { upload_id, path } = plan else {
        panic!("fs plans a local path");
    };
    std::fs::write(&path, b"ciphertext").unwrap();
    assert_eq!(
        dest.complete_upload("a/b.tar.zst.age", &upload_id)
            .await
            .unwrap(),
        10
    );
    assert_eq!(dest.head("a/b.tar.zst.age").await.unwrap(), Some(10));
    assert_eq!(
        dest.list_incomplete_uploads("").await.unwrap(),
        Vec::<ever_one_backup_api::IncompleteUpload>::new()
    );
    let listed = dest.list("").await.unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
}

/// A key never leaves the destination's directory, and the uploads directory is no object.
#[tokio::test]
async fn keys_stay_inside_the_directory() {
    let d = dir();
    let dest = FsDestination::new(d.0.join("inner"));
    for key in ["../escape", "/etc/passwd", "a/../../b", "", ".uploads/x"] {
        assert!(
            matches!(
                dest.put(key, Bytes::from_static(b"x")).await,
                Err(BackupError::Invalid(_))
            ),
            "{key}"
        );
    }
    assert!(!d.0.join("escape").exists());
    assert!(matches!(
        dest.complete_upload("k", "../../x").await,
        Err(BackupError::NotFound(_))
    ));
}

/// The provider wants an absolute directory, and puts the prefix under it.
#[test]
fn the_provider_wants_an_absolute_directory() {
    let config = |endpoint: Option<&str>, prefix: &str| DestinationConfig {
        id: "bkd_1".into(),
        provider: "fs".into(),
        endpoint: endpoint.map(str::to_owned),
        prefix: prefix.into(),
        ..DestinationConfig::default()
    };
    let secrets = DestinationSecrets::default();
    assert!(FsProvider.open(&config(None, ""), &secrets).is_err());
    assert!(
        FsProvider
            .open(&config(Some("relative/dir"), ""), &secrets)
            .is_err()
    );
    let absolute = std::env::temp_dir().to_string_lossy().into_owned();
    assert!(
        FsProvider
            .open(&config(Some(&absolute), "team/x"), &secrets)
            .is_ok()
    );
    assert!(
        FsProvider
            .open(&config(Some(&absolute), "../up"), &secrets)
            .is_err()
    );
}
