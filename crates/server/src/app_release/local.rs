//! Foreground loopback host for verified static assets. No archive member becomes a disk path.
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{Verified, output};

fn persist(dir: &Path, bytes: &[u8]) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.json", hex::encode(Sha256::digest(bytes))));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => {
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                super::read_file(&path, bytes.len())? == bytes,
                "the saved release is damaged"
            );
        }
        Err(e) => return Err(e.into()),
    }
    Ok(path)
}

pub(super) async fn install(
    dir: PathBuf,
    app: Verified,
    bytes: &[u8],
    mut report: Value,
    json: bool,
) -> Result<()> {
    let runtime = &app.spec["runtime"];
    let selected = runtime
        .get("alternatives")
        .and_then(Value::as_array)
        .and_then(|list| list.iter().find(|r| r["form"] == "static"))
        .unwrap_or(runtime);
    report["releaseFile"] = json!(persist(&dir, bytes)?);
    let (running, url) = crate::app_dev::serve_package(
        app.config.name,
        app.assets,
        selected["static"]["notFound"] == "index",
    )
    .await?;
    report["url"] = json!(url);
    report["gateway"] = json!("local");
    report["status"] = json!("serving");
    output(json, &report)?;
    tokio::signal::ctrl_c().await?;
    running.drain().await;
    Ok(())
}
