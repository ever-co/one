//! Keep a short-lived secret in a private, ignored file. Never follow a
//! checkout's instructions to contact a host or print its proposed URL.
use anyhow::{Context as _, Result, ensure};
use ever_one_app_gateway_server::{store::Store, vault::Vault};
use nix::{libc, unistd::Uid};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io::{Read as _, Seek as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::time::Duration;

const LOCK: &str = ".ever/gateway.lock";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    port: u16,
    pid: u32,
    key: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    digest: String,
    report: Value,
}

pub(super) struct Files {
    // The exclusive lock on this file protects the entire folder, even when
    // someone moves the checkout lock aside or replaces the checkout.
    profile: File,
    ticket: File,
    issuer: std::path::PathBuf,
}

pub(super) fn random() -> Result<[u8; 32]> {
    Ok(Sha256::digest(ever_one_crypto::random_key()?).into())
}

fn directory(path: &Path, private: bool, create: bool) -> Result<()> {
    if create {
        match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_dir()
            && m.uid() == Uid::effective().as_raw()
            && m.mode() & if private { 0o077 } else { 0o022 } == 0,
        "dev needs an owned directory without symlinks or shared write access"
    );
    Ok(())
}

fn file(path: &Path, create: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    ensure!(
        m.is_file()
            && m.uid() == Uid::effective().as_raw()
            && m.nlink() == 1
            && m.mode() & 0o777 == 0o600,
        "dev needs a private file owned by you with no links"
    );
    Ok(file)
}

fn read(file: &mut File) -> Result<Vec<u8>> {
    file.rewind()?;
    let mut bytes = vec![];
    file.take(8193).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 8192, "oversize dev record");
    Ok(bytes)
}

fn write(file: &mut File, data: &[u8]) -> Result<()> {
    file.rewind()?;
    file.write_all(data)?;
    file.set_len(data.len().try_into()?)?;
    file.sync_data()?;
    Ok(())
}

impl Files {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn data_file(&self, app: &str) -> Result<std::path::PathBuf> {
        let dir = self.issuer.with_extension("data");
        directory(&dir, true, true)?;
        let name = format!("{}.db", hex::encode(Sha256::digest(app.as_bytes())));
        let db = dir.join(&name);
        file(&db, true)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let other = dir.join(format!("{name}{suffix}"));
            match other.symlink_metadata() {
                Ok(_) => {
                    file(&other, false)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(db)
    }

    pub(super) async fn issuer(&self) -> Result<(Vault, Store)> {
        // Only the foreground owner can create this directory or initialise
        // an issuer. Never repair half an issuer by issuing a new key.
        let dir = &self.issuer;
        let new = !dir.try_exists()?;
        directory(dir, true, true)?;
        let seal = dir.join("seal");
        let db = dir.join("signing.db");
        let mut line = file(&seal, new)?;
        let data = file(&db, new)?;
        if new {
            write(&mut line, Vault::new_line("k1")?.as_bytes())?;
        } else {
            ensure!(data.metadata()?.len() > 0, "missing local signing table");
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let path = dir.join(format!("signing.db{suffix}"));
            if path.symlink_metadata().is_ok() {
                file(&path, false)?;
            }
        }
        let name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid issuer")?;
        let vault = Vault::read(name, std::str::from_utf8(&read(&mut line)?)?)?;
        Ok((vault, Store::file(&db).await?))
    }

    pub(super) fn publish(&mut self, port: u16, key: [u8; 32], report: &Value) -> Result<()> {
        let bytes = serde_json::to_vec(&Ticket {
            port,
            pid: std::process::id(),
            key: hex::encode(key),
        })?;
        let receipt = Receipt {
            digest: hex::encode(Sha256::digest(&bytes)),
            report: report.clone(),
        };
        write(&mut self.ticket, &bytes)?;
        write(&mut self.profile, &serde_json::to_vec(&receipt)?)
    }

    fn check(&mut self) -> Result<(Ticket, Receipt)> {
        let bytes = read(&mut self.ticket)?;
        let record: Receipt = serde_json::from_slice(&read(&mut self.profile)?)
            .context("unrecognised dev profile")?;
        ensure!(
            record.digest == hex::encode(Sha256::digest(&bytes)),
            "gateway.lock does not match this folder's dev profile"
        );
        Ok((
            serde_json::from_slice(&bytes).context("invalid dev lock")?,
            record,
        ))
    }
}

async fn prove(ticket: &Ticket) -> Result<()> {
    let challenge = hex::encode(random()?);
    let mut key = [0u8; 32];
    hex::decode_to_slice(&ticket.key, &mut key).context("invalid dev key")?;
    let request = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()?
        .post(format!(
            "http://127.0.0.1:{}/.ever/local/proof",
            ticket.port
        ))
        .header("Host", format!("apps.localhost:{}", ticket.port))
        .header("X-Ever-Local-Challenge", &challenge);
    let mut response = request
        .send()
        .await
        .context("local gateway did not answer")?;
    ensure!(
        response.status() == reqwest::StatusCode::OK && response.content_length() == Some(64),
        "local gateway is paused or did not prove its key"
    );
    let mut body = Vec::with_capacity(64);
    while let Some(chunk) = response.chunk().await? {
        ensure!(body.len() + chunk.len() <= 64, "invalid gateway proof");
        body.extend_from_slice(&chunk);
    }
    let proof = std::str::from_utf8(&body).context("invalid gateway proof")?;
    ensure!(
        proof.len() == 64
            && ever_one_crypto::hmac_sha256_verify(
                &key,
                format!("ever-one-dev-v1:{challenge}").as_bytes(),
                proof,
            ),
        "local gateway did not prove its key"
    );
    Ok(())
}

pub(super) fn profile_record(
    root: &Path,
    create: bool,
) -> Result<(File, bool, std::path::PathBuf)> {
    let home = std::env::home_dir()
        .context("missing local profile")?
        .canonicalize()?;
    ensure!(
        home.is_absolute() && !home.starts_with(root),
        "use a separate App folder"
    );
    let profile = home.join(".ever/dev/gateways");
    ensure!(
        !profile.starts_with(root),
        "choose an App folder separate from the dev profile"
    );
    directory(&home.join(".ever"), false, create)?;
    directory(&home.join(".ever/dev"), false, create)?;
    directory(&profile, true, create)?;
    let id = hex::encode(Sha256::digest(root.as_os_str().as_encoded_bytes()));
    let record = file(&profile.join(&id), create)?;
    let busy = match record.try_lock() {
        Ok(()) => false,
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(e)) => return Err(e.into()),
    };
    Ok((record, busy, profile.join(format!("{id}.issuer"))))
}

fn records(root: &Path, create: bool) -> Result<(Files, bool)> {
    if root.ancestors().any(|dir| dir.join(".git").exists()) {
        super::super::ignored(
            root,
            LOCK,
            "keep .ever/gateway.lock untracked and ignored before starting dev",
        )?;
    }
    let (record, busy, issuer) = profile_record(root, create)?;
    directory(&root.join(".ever"), false, create)?;
    let files = Files {
        profile: record,
        issuer,
        ticket: file(&root.join(LOCK), create && !busy)?,
    };
    Ok((files, busy))
}

pub(super) async fn running(root: &Path, name: &str, form: &str) -> Result<(u16, Value)> {
    let (files, busy) =
        records(root, false).context("open this folder's dev records, run ever one dev first")?;
    ensure!(busy, "run ever one dev in this folder first");
    verified(files, 0, name, form).await
}

pub(super) async fn open(
    root: &Path,
    port: u16,
    name: &str,
    form: &str,
    json: bool,
) -> Result<Option<Files>> {
    let (mut files, busy) = records(root, true)?;
    if !busy {
        // Only replace an earlier record that we can tie to this same folder.
        if files.ticket.metadata()?.len() > 0 {
            files.check()?;
        }
        files
            .ticket
            .try_lock()
            .context("folder already in use by another dev profile")?;
        return Ok(Some(files));
    }
    let (_, mut report) = verified(files, port, name, form).await?;
    report["reused"] = Value::Bool(true);
    crate::app_release::output(json, &report)?;
    Ok(None)
}

async fn verified(mut files: Files, port: u16, name: &str, form: &str) -> Result<(u16, Value)> {
    let (ticket, receipt) = files.check()?;
    ensure!(
        ticket.pid != 0
            && ticket.port != 0
            && (port == 0 || port == ticket.port)
            && receipt.report["name"] == name
            && receipt.report["form"] == form,
        "this folder is already serving a different App or port"
    );
    prove(&ticket).await?;
    ensure!(
        matches!(files.profile.try_lock(), Err(TryLockError::WouldBlock))
            && files.check()?.1.digest == receipt.digest,
        "local gateway changed while checking it"
    );
    Ok((ticket.port, receipt.report))
}
