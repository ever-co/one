//! Foreground loopback host for verified static assets. No archive member becomes a disk path.
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{Verified, output};

pub(super) fn persist(dir: &Path, bytes: &[u8]) -> Result<PathBuf> {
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
    options: &super::Install,
) -> Result<()> {
    let json = options.json;
    report["releaseFile"] = json!(persist(&dir, bytes)?);
    let remembered = options.publisher_workspace.is_none()
        && super::library::record(&dir, &report, bytes, &app, None)?;
    report["remembered"] = json!(remembered);
    if options.no_run {
        report["status"] = json!("installed");
        report["next"] = if remembered {
            json!(format!("ever one app run {}", app.config.name))
        } else if let Some(workspace) = &options.publisher_workspace {
            json!(format!(
                "ever one install {}/releases/tag/{} --publisher-workspace {} --digest {}",
                report["repository"].as_str().unwrap_or_default(),
                app.tag,
                workspace,
                app.digest,
            ))
        } else {
            json!("To reopen, use install with --release-file and your trusted publisher key.")
        };
        return output(json, &report);
    }
    serve(app, report, json).await
}

pub(super) async fn serve(app: Verified, mut report: Value, json: bool) -> Result<()> {
    if app.config.form == ever_app_package::PackageForm::Worker {
        let bundle =
            crate::app_dev::worker::build(&app.config.name, &app.spec, &app.worker, &app.assets)?;
        return Box::pin(crate::app_dev::worker::serve(bundle, 0, None, report, json)).await;
    }
    let (running, url) = crate::app_dev::serve_package(super::envelope::snapshot(app)).await?;
    report["url"] = json!(url);
    report["gateway"] = json!("local");
    report["status"] = json!("serving");
    output(json, &report)?;
    tokio::signal::ctrl_c().await?;
    running.drain().await;
    Ok(())
}
