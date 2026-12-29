//! Local retirement and export. Keep the saved trust decision, tag pins and history intact.
use std::io::Write as _;
use std::path::PathBuf;

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{
    Installed, LIMIT, RECEIPT, find_state, lock, output, profile, read_file, replace, sha,
};
use crate::app_release::report_error;

#[derive(Debug, clap::Args)]
pub(crate) struct Change {
    /// App name or full GitHub repository URL.
    app: String,
    /// Apply only to this exact package. Omit to inspect the proposed change.
    #[arg(long)]
    digest: Option<String>,
    #[arg(long)]
    json: bool,
}

impl Change {
    fn execute(&self, archive: bool) -> Result<Value> {
        let saved = find_state(&self.app, !archive)?;
        let dir = profile(&saved.source)?;
        let mut report = saved.report()?;
        let repo = saved.source.repository();
        let package = &saved.app.digest;
        let action = if archive { "archive" } else { "restore" };
        let Some(expected) = &self.digest else {
            report["status"] = json!("verified");
            report["next"] = json!(format!("ever one app {action} {repo} --digest {package}"));
            return Ok(report);
        };
        ensure!(
            expected == package,
            "selected App differs from the requested digest"
        );
        let _lock = lock(&dir)?;
        let path = dir.join(RECEIPT);
        let mut current = Installed::from_receipt(&dir, &path)?;
        ensure!(
            current.receipt.archived != archive
                && current.path == saved.path
                && current.pem == saved.pem,
            "local installation changed, review again"
        );
        current.receipt.archived = archive;
        replace(&dir, &path, &serde_json::to_vec(&current.receipt)?)?;
        report["status"] = json!(if archive { "archived" } else { "restored" });
        report["next"] = if archive {
            json!(format!("ever one app restore {repo} --digest {package}"))
        } else {
            json!(format!("ever one app run {repo}"))
        };
        Ok(report)
    }

    pub(crate) fn command(&self, archive: bool) -> i32 {
        finish(self.json, self.execute(archive))
    }
}

#[derive(Debug, clap::Args)]
pub(crate) struct Export {
    /// App name or full GitHub repository URL.
    app: String,
    /// New file for the original signed release attachment.
    #[arg(long)]
    out: PathBuf,
    /// Export from the archived list.
    #[arg(long)]
    archived: bool,
    /// Require this exact package.
    #[arg(long)]
    digest: Option<String>,
    #[arg(long)]
    json: bool,
}

impl Export {
    fn execute(&self) -> Result<Value> {
        let saved = find_state(&self.app, self.archived)?;
        ensure!(
            self.digest.as_ref().is_none_or(|d| d == &saved.app.digest),
            "selected App differs from the requested digest"
        );
        let mut report = saved.report()?;
        let bytes = read_file(&saved.path, LIMIT)?;
        ensure!(
            sha(&bytes) == saved.receipt.attachment,
            "signed attachment changed"
        );
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&self.out)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        report["status"] = json!("exported");
        report["releaseFile"] = json!(self.out);
        report["attachment"] = json!(format!("sha256:{}", saved.receipt.attachment));
        Ok(report)
    }

    pub(crate) fn command(&self) -> i32 {
        finish(self.json, self.execute())
    }
}

fn finish(json: bool, result: Result<Value>) -> i32 {
    match result.and_then(|report| output(json, &report)) {
        Ok(()) => 0,
        Err(e) => report_error(json, 2, &e.to_string()),
    }
}
