//! Named local installs. The receipt is an index, never a trust anchor.
//! All paths derive from canonical repository or attachment hashes.
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{
    LIMIT, Source, Verified, compatible, envelope, local, output, profile, publisher, read_file,
};

pub(crate) mod history;
pub(crate) mod retention;

const RECEIPT: &str = "current.json";

fn lock(dir: &Path) -> Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .read(true)
        .open(dir.join("selection.lock"))?;
    file.lock()?;
    Ok(file)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Current {
    schema: u8,
    repository: String,
    attachment: String,
    publisher: String,
    package: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    archived: bool,
}

fn trusted(dir: &Path) -> Result<String> {
    String::from_utf8(read_file(&dir.join("publisher.pem"), 4096)?)
        .context("invalid saved publisher")
}

fn sha(value: &[u8]) -> String {
    hex::encode(Sha256::digest(value))
}

/// A remembered release tag is stable even if a publisher moves a GitHub tag.
/// Hash the tag instead of using it as a file name on the user's system.
pub(super) fn check_tag(dir: &Path, app: &Verified, register: bool) -> Result<()> {
    tag_pin(dir, &app.tag, &app.digest, register)
}

pub(super) fn baseline(dir: &Path, pem: &str) -> Result<Option<Verified>> {
    if !dir.join(RECEIPT).try_exists()? {
        return Ok(None);
    }
    let prior = Installed::open(dir)?;
    Ok((prior.receipt.publisher == publisher::fingerprint(pem)?).then_some(prior.app))
}

pub(super) fn tag_pin(dir: &Path, tag: &str, digest: &str, register: bool) -> Result<()> {
    let path = dir.join(format!("tag-{}.pin", sha(tag.as_bytes())));
    if register {
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(digest.as_bytes())?;
                file.sync_all()?;
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    } else if !path.try_exists()? {
        return Ok(());
    }
    ensure!(
        read_file(&path, 128)? == digest.as_bytes(),
        "the signed package at this release tag changed; ask the publisher for a new tag"
    );
    Ok(())
}

pub(super) fn record(
    dir: &Path,
    report: &Value,
    bytes: &[u8],
    app: &Verified,
    expected: Option<&str>,
) -> Result<bool> {
    if !dir.join("publisher.pem").try_exists()? {
        return Ok(false);
    }
    let _lock = lock(dir)?;
    require_active(dir)?;
    let key = publisher::fingerprint(&trusted(dir)?)?;
    if key != report["publisherFingerprint"] {
        // A one-time key must never replace a remembered installation.
        return Ok(false);
    }
    let path = dir.join(RECEIPT);
    let active = path
        .try_exists()?
        .then(|| Installed::open(dir))
        .transpose()?;
    if let Some(expected) = expected {
        ensure!(
            active
                .as_ref()
                .is_some_and(|prior| prior.receipt.attachment == expected),
            "the current version changed, review again"
        );
    }
    if let Some(active) = &active {
        ensure!(
            active.app.config.name == app.config.name,
            "release changed the App name"
        );
    }
    check_tag(dir, app, true)?;
    let current = Current {
        schema: 1,
        archived: false,
        repository: report["repository"]
            .as_str()
            .context("missing repository")?
            .to_owned(),
        attachment: sha(bytes),
        publisher: key,
        package: report["package"]
            .as_str()
            .context("missing package")?
            .to_owned(),
    };
    let data = serde_json::to_vec(&current)?;
    if let Some(active) = active {
        history::retain(dir, &active.app.tag, &serde_json::to_vec(&active.receipt)?)?;
    }
    history::retain(dir, &app.tag, &data)?;
    if read_file(&path, 4096).is_ok_and(|found| found == data) {
        return Ok(true);
    }
    replace(dir, &path, &data)?;
    Ok(true)
}

fn replace(dir: &Path, path: &Path, data: &[u8]) -> Result<()> {
    let temp = dir.join(format!(".current-{}", ulid::Ulid::new()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temp, path)?;
    Ok(())
}

struct Installed {
    receipt: Current,
    source: Source,
    pem: String,
    app: Verified,
    path: PathBuf,
}

impl Installed {
    fn open(dir: &Path) -> Result<Self> {
        let saved = Self::from_receipt(dir, &dir.join(RECEIPT))?;
        ensure!(
            !saved.receipt.archived,
            "App is archived. Use app restore first"
        );
        Ok(saved)
    }

    fn from_receipt(dir: &Path, receipt_path: &Path) -> Result<Self> {
        ensure!(
            dir.symlink_metadata()?.is_dir(),
            "expected a local App directory"
        );
        let receipt: Current = serde_json::from_slice(&read_file(receipt_path, 4096)?)?;
        let source = Source::parse(&receipt.repository)?;
        ensure!(
            receipt.schema == 1
                && source.tag().is_none()
                && receipt.repository == source.repository()
                && dir == profile(&source)?
                && receipt.attachment.len() == 64
                && receipt.attachment.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid local App receipt"
        );
        let pem = trusted(dir)?;
        publisher::check(&pem, &receipt.publisher)?;
        let path = dir.join(format!("{}.json", receipt.attachment));
        let bytes = read_file(&path, LIMIT)?;
        ensure!(
            sha(&bytes) == receipt.attachment,
            "saved App attachment changed"
        );
        let app = envelope::verify(&source, None, &bytes, &pem)?;
        compatible(&app, false)?;
        check_tag(dir, &app, false)?;
        ensure!(receipt.package == app.digest, "saved App package changed");
        Ok(Self {
            receipt,
            source,
            pem,
            app,
            path,
        })
    }

    fn report(&self) -> Result<Value> {
        Ok(json!({
            "status":if self.receipt.archived { "archived" } else { "installed" }, "name":self.app.config.name, "version":self.app.config.version,
            "tag":self.app.tag, "commit":self.app.config.commit, "form":self.app.config.form.name(),
            "target":"local", "repository":self.source.repository(), "package":self.app.digest,
            "releaseFile":self.path, "publisherFingerprint":publisher::fingerprint(&self.pem)?,
            "assets":self.app.assets.len()
        }))
    }
}

/// Check this before saving bytes and again under the selection lock.
pub(super) fn require_active(dir: &Path) -> Result<()> {
    let path = dir.join(RECEIPT);
    if path.try_exists()? {
        let receipt: Current = serde_json::from_slice(&read_file(&path, 4096)?)?;
        ensure!(!receipt.archived, "App is archived. Use app restore first");
    }
    Ok(())
}

fn visit(archived: bool, mut each: impl FnMut(Installed) -> Result<()>) -> Result<usize> {
    let dir = super::profiles()?;
    if !dir.try_exists()? {
        return Ok(0);
    }
    let mut damaged = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !entry.file_type()?.is_dir()
            || name.len() != 64
            || !name.bytes().all(|b| b.is_ascii_hexdigit())
        {
            continue;
        }
        let profile = entry.path();
        if !profile.join(RECEIPT).try_exists()? {
            continue;
        }
        if let Ok(saved) = Installed::from_receipt(&profile, &profile.join(RECEIPT)) {
            if saved.receipt.archived == archived {
                each(saved)?;
            }
        } else {
            damaged += 1;
        }
    }
    Ok(damaged)
}

fn find(selector: &str) -> Result<Installed> {
    find_state(selector, false)
}

fn find_state(selector: &str, archived: bool) -> Result<Installed> {
    if selector.starts_with("https://") {
        let requested = Source::parse(selector)?;
        let dir = profile(&requested)?;
        let installed = Installed::from_receipt(&dir, &dir.join(RECEIPT))
            .map_err(|_| anyhow::anyhow!("no verified local installation for this repository"))?;
        ensure!(
            requested.tag().is_none_or(|tag| tag == installed.app.tag),
            "different release installed"
        );
        ensure!(
            installed.receipt.archived == archived,
            "wrong local state. Check app list and app list --archived"
        );
        return Ok(installed);
    }
    let mut found = None;
    let damaged = visit(archived, |app| {
        if app.app.config.name == selector {
            ensure!(
                found.is_none(),
                "multiple Apps share this name; choose a repository URL"
            );
            found = Some(app);
        }
        Ok(())
    })?;
    ensure!(
        damaged == 0,
        "could not verify all named Apps; use the full repository URL"
    );
    found.context(if archived {
        "no matching archived App"
    } else {
        "no active installation. Check app list --archived or install with --remember-publisher"
    })
}

#[derive(Debug, clap::Args)]
pub(crate) struct Select {
    /// Installed name or exact GitHub repository URL.
    app: String,
    /// Require this installed package digest.
    #[arg(long)]
    digest: Option<String>,
    #[arg(long)]
    json: bool,
}

impl Select {
    async fn execute(&self, updates: bool) -> Result<i32> {
        let saved = find(&self.app)?;
        ensure!(
            self.digest.as_ref().is_none_or(|d| d == &saved.app.digest),
            "installed release differs from the requested digest"
        );
        let mut report = saved.report()?;
        if !updates {
            return local::serve(saved.app, report, self.json).await.map(|()| 0);
        }
        let (tag, bytes) = saved.source.download(false).await?;
        let (info, latest) = super::review::check(
            &saved.source,
            Some(&tag),
            &bytes,
            &saved.pem,
            Some(&saved.app),
            None,
        )?;
        let latest = match latest {
            Ok(app) => app,
            Err(error) => return super::review::refused(self.json, &info, &error),
        };
        report["review"] = info;
        let same = latest.digest == saved.app.digest;
        ensure!(
            same || latest.tag != saved.app.tag,
            "the current tag now identifies a different package"
        );
        report["status"] = json!(if same { "current" } else { "different" });
        report["latestTag"] = json!(latest.tag);
        report["latestPackage"] = json!(latest.digest);
        if !same {
            report["next"] = json!(format!(
                "Review before installing with ever one install {}/releases/tag/{} --digest {}",
                saved.source.repository(),
                latest.tag,
                latest.digest
            ));
        }
        output(self.json, &report)?;
        Ok(0)
    }

    pub(crate) async fn command(&self, updates: bool) -> i32 {
        match self.execute(updates).await {
            Ok(code) => code,
            Err(error) => super::report_error(self.json, 2, &error.to_string()),
        }
    }
}

pub(crate) fn list(json: bool, archived: bool) -> Result<i32> {
    let mut apps = Vec::new();
    let damaged = visit(archived, |app| {
        apps.push(app.report()?);
        Ok(())
    })?;
    apps.sort_by(|a, b| a["repository"].as_str().cmp(&b["repository"].as_str()));
    if json {
        output(true, &json!({"apps":apps,"unverified":damaged}))?;
    } else {
        let mut out = std::io::stdout().lock();
        if apps.is_empty() {
            if archived {
                writeln!(out, "No verified archived Apps.")?;
            } else {
                writeln!(
                    out,
                    "No verified local Apps. Choose to remember the publisher at install time."
                )?;
            }
        }
        for item in apps {
            writeln!(
                out,
                "{}  {}  {}",
                item["name"].as_str().unwrap_or_default(),
                item["version"].as_str().unwrap_or_default(),
                item["repository"].as_str().unwrap_or_default()
            )?;
        }
        if damaged > 0 {
            writeln!(out, "Could not verify {damaged} local installation(s).")?;
        }
    }
    Ok(if damaged == 0 { 0 } else { 2 })
}
