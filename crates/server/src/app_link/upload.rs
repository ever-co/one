//! Build a deterministic archive from a frozen, checked snapshot. No second read of the checkout.
use std::io::Write as _;

use anyhow::{Context as _, Result, ensure};
use sha2::{Digest as _, Sha256};

use super::{Binding, Snapshot};

fn tar_entry(writer: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(data.len() as u64);
    header.set_cksum();
    writer.append_data(&mut header, path, data)?;
    Ok(())
}

pub(super) struct Archive {
    pub digest: String,
    bytes: Vec<u8>,
}

impl Archive {
    pub(super) async fn prepare(snapshot: Snapshot) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            let mut writer = tar::Builder::new(Vec::new());
            tar_entry(&mut writer, ".works/works.yml", &snapshot.document)?;
            for (file, data) in &snapshot.files {
                tar_entry(&mut writer, &format!("public/{file}"), data)?;
            }
            let tar = writer.into_inner()?;
            let digest = hex::encode(Sha256::digest(&tar));
            let mut bytes = Vec::new();
            ruzstd::encoding::compress(
                &tar[..],
                &mut bytes,
                ruzstd::encoding::CompressionLevel::Fastest,
            );
            ensure!(
                bytes.len() <= 100 * 1024 * 1024,
                "archive exceeds the direct upload limit"
            );
            Ok(Self { digest, bytes })
        })
        .await
        .context("the archive builder stopped")?
    }

    pub(super) async fn upload(self, binding: &Binding) -> Result<String> {
        let scratch = std::env::temp_dir().join(format!("ever-one-app-{}", ulid::Ulid::new()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(&scratch)?;
        let archive = scratch.join("source.tar.zst");
        let result = async {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&archive)?;
            file.write_all(&self.bytes)?;
            drop(file);
            crate::deploy_dir::upload_checked_app(&archive, &binding.resource).await
        }
        .await;
        let _ = std::fs::remove_file(archive);
        let _ = std::fs::remove_dir(scratch);
        result
    }
}
