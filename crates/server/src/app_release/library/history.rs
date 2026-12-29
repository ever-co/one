//! Offline local release choices. Remote rollbacks belong to the deployment controller.
//! Each receipt indexes one signed attachment. Never trust a cached app name or path.
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use serde_json::json;

use super::{Current, Installed, RECEIPT, find, output, profile, read_file, sha};
use crate::app_release::{github::valid_tag, report_error};

fn receipt_path(dir: &Path, tag: &str) -> PathBuf {
    dir.join(format!("version-{}.json", sha(tag.as_bytes())))
}

pub(super) fn retain(dir: &Path, tag: &str, data: &[u8]) -> Result<()> {
    let path = receipt_path(dir, tag);
    if path.try_exists()? {
        // A release may be signed again without changing its S6 digest.
        // Keep the first verified attachment, including its original signature.
        let prior = Installed::from_receipt(dir, &path)?;
        let current: Current = serde_json::from_slice(data)?;
        ensure!(
            !prior.receipt.archived && prior.app.tag == tag && prior.app.digest == current.package,
            "retained release does not match this tag"
        );
        return Ok(());
    }
    super::replace(dir, &path, data)
}

fn retained(dir: &Path, path: &Path, active: &Installed) -> Result<Installed> {
    let candidate = Installed::from_receipt(dir, path)?;
    ensure!(
        !candidate.receipt.archived
            && candidate.source == active.source
            && candidate.app.config.name == active.app.config.name
            && candidate.pem == active.pem
            && path == receipt_path(dir, &candidate.app.tag)
            && read_file(
                &dir.join(format!("tag-{}.pin", sha(candidate.app.tag.as_bytes()))),
                128
            )? == candidate.app.digest.as_bytes(),
        "release is not a verified installation of this App"
    );
    Ok(candidate)
}

#[derive(Debug, clap::Args)]
pub(crate) struct Versions {
    /// Installed name or full repository URL.
    app: String,
    #[arg(long)]
    json: bool,
}

impl Versions {
    pub(crate) fn command(&self) -> Result<i32> {
        let active = find(&self.app)?;
        let dir = profile(&active.source)?;
        let mut releases = vec![];
        let mut unverified = 0;
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("version-")
                || path
                    .extension()
                    .is_none_or(|ext| !ext.eq_ignore_ascii_case("json"))
            {
                continue;
            }
            match retained(&dir, &path, &active) {
                Ok(candidate) => {
                    let mut report = candidate.report()?;
                    report["current"] = json!(candidate.app.tag == active.app.tag);
                    releases.push(report);
                }
                Err(_) => unverified += 1,
            }
        }
        // Profiles made before version history have a current receipt only.
        if !releases.iter().any(|r| r["current"] == true) {
            let mut item = active.report()?;
            item["current"] = json!(true);
            releases.push(item);
        }
        releases.sort_by(|a, b| a["tag"].as_str().cmp(&b["tag"].as_str()));
        if self.json {
            output(true, &json!({"versions":releases,"unverified":unverified}))?;
        } else {
            let mut out = std::io::stdout().lock();
            for entry in releases {
                writeln!(
                    out,
                    "{} {}  {}",
                    if entry["current"] == true { "*" } else { " " },
                    entry["tag"].as_str().unwrap_or_default(),
                    entry["package"].as_str().unwrap_or_default()
                )?;
            }
            if unverified > 0 {
                writeln!(out, "Could not verify {unverified} saved release(s).")?;
            }
        }
        Ok(if unverified == 0 { 0 } else { 2 })
    }
}

#[derive(Debug, clap::Args)]
pub(crate) struct Rollback {
    /// Installed name or full repository URL.
    app: String,
    /// Previously installed signed release tag.
    #[arg(long)]
    tag: String,
    /// Exact package digest shown by app versions.
    #[arg(long)]
    digest: String,
    /// Verify the proposed local change without selecting it.
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

impl Rollback {
    fn execute(&self) -> Result<()> {
        ensure!(valid_tag(&self.tag), "invalid release tag");
        let active = find(&self.app)?;
        let dir = profile(&active.source)?;
        let _lock = (!self.dry_run).then(|| super::lock(&dir)).transpose()?;
        let current = Installed::open(&dir)?;
        ensure!(
            active.path == current.path && active.pem == current.pem,
            "local installation changed, review again"
        );
        let candidate = if active.app.tag == self.tag {
            current
        } else {
            retained(&dir, &receipt_path(&dir, &self.tag), &active)
                .context("could not verify this retained release")?
        };
        ensure!(
            candidate.app.tag == self.tag && candidate.app.digest == self.digest,
            "retained release differs from the requested digest"
        );
        if !self.dry_run && candidate.path != active.path {
            let data = serde_json::to_vec(&active.receipt)?;
            retain(&dir, &active.app.tag, &data)?;
            super::replace(
                &dir,
                &dir.join(RECEIPT),
                &serde_json::to_vec(&candidate.receipt)?,
            )?;
        }
        let mut report = candidate.report()?;
        report["previousTag"] = json!(active.app.tag);
        report["status"] = json!(if self.dry_run { "verified" } else { "selected" });
        report["next"] = json!(format!(
            "ever one app run {}",
            candidate.source.repository()
        ));
        output(self.json, &report)
    }

    pub(crate) fn command(&self) -> i32 {
        match self.execute() {
            Ok(()) => 0,
            Err(e) => report_error(self.json, 2, &e.to_string()),
        }
    }
}

/// Fetch a release using the saved key. Without a digest this is a read-only check.
#[derive(Debug, clap::Args)]
pub(crate) struct Update {
    /// Installed name or full repository URL.
    app: String,
    /// Pin a release tag instead of selecting the latest.
    #[arg(long)]
    tag: Option<String>,
    /// Confirm only the reviewed S6 digest. Omit to inspect without saving.
    #[arg(long)]
    digest: Option<String>,
    /// Read a signed attachment offline instead of contacting the release host.
    #[arg(long)]
    release_file: Option<PathBuf>,
    /// Require GitHub asset metadata and digest as well as a signature.
    #[arg(long, conflicts_with = "release_file")]
    require_asset_digest: bool,
    #[arg(long)]
    json: bool,
}

impl Update {
    async fn execute(&self) -> Result<()> {
        let active = find(&self.app)?;
        let repo = active.source.repository();
        let source = if let Some(tag) = &self.tag {
            ensure!(valid_tag(tag), "invalid release tag");
            super::Source::parse(&format!("{repo}/releases/tag/{tag}"))?
        } else {
            super::Source::parse(&repo)?
        };
        let (tag, bytes) = if let Some(file) = &self.release_file {
            (self.tag.clone(), read_file(file, super::LIMIT)?)
        } else {
            let (tag, bytes) = source.download(self.require_asset_digest).await?;
            (Some(tag), bytes)
        };
        let candidate = super::envelope::verify(&source, tag.as_deref(), &bytes, &active.pem)?;
        super::compatible(&candidate, false)?;
        let dir = profile(&active.source)?;
        super::check_tag(&dir, &candidate, false)?;
        ensure!(
            candidate.config.name == active.app.config.name,
            "release changed the App name"
        );
        let mut report = json!({
            "status":"verified", "repository":repo, "tag":candidate.tag, "package":candidate.digest,
            "name":candidate.config.name,"version":candidate.config.version, "target":"local",
            "publisherFingerprint":active.receipt.publisher, "previousTag":active.app.tag,
        });
        if let Some(expected) = &self.digest {
            ensure!(
                expected == &candidate.digest,
                "release differs from the requested digest"
            );
            let path = super::local::persist(&dir, &bytes)?;
            ensure!(
                super::record(
                    &dir,
                    &report,
                    &bytes,
                    &candidate,
                    Some(&active.receipt.attachment)
                )?,
                "publisher changed while verifying, review again"
            );
            report["releaseFile"] = json!(path);
            report["status"] = json!("selected");
            report["next"] = json!(format!("ever one app run {repo}"));
        } else if candidate.digest == active.app.digest && candidate.tag == active.app.tag {
            report["status"] = json!("current");
        } else {
            report["next"] = json!(if self.release_file.is_some() {
                format!(
                    "Repeat with --tag {} --digest {} and the same release file",
                    candidate.tag, candidate.digest
                )
            } else {
                let extra = if self.require_asset_digest {
                    " --require-asset-digest"
                } else {
                    ""
                };
                format!(
                    "ever one app update {repo} --tag {} --digest {}{extra}",
                    candidate.tag, candidate.digest
                )
            });
        }
        output(self.json, &report)
    }

    pub(crate) async fn command(&self) -> i32 {
        match self.execute().await {
            Ok(()) => 0,
            Err(e) => report_error(self.json, 2, &e.to_string()),
        }
    }
}
