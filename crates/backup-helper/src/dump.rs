//! A dump, end to end on the node (decisions 11-12): each client's standard output is cut into the
//! archive's `dump/<name>.part-NNNNN` entries as it streams, packed (tar, zstd, age to the plan's
//! recipients) and uploaded part by part. No temporary file holds the dump, and no plaintext leaves
//! the helper.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

use ever_one_workspace_export::Packer;
use serde::Serialize;

use crate::pgpass::{self, PassFile};
use crate::plan::{DumpPlan, Input};
use crate::upload::{PartSink, PartWriter};

/// The most of a client's standard error kept for its failure, from the end.
const STDERR_KEPT: usize = 64 * 1024;

/// What a dump made: the figures One checks against the object it completes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    /// The archive format.
    pub format: String,
    /// Entries in the tar.
    pub file_count: u64,
    /// Their plaintext bytes.
    pub bytes_plain: u64,
    /// SHA-256 of the tar.
    pub sha256_tar: String,
    /// Parts uploaded.
    pub parts: u32,
    /// Ciphertext bytes.
    pub bytes_cipher: u64,
    /// SHA-256 of the ciphertext.
    pub sha256_cipher: String,
    /// Each stream and how many entries it was cut into.
    pub streams: Vec<(String, u32)>,
}

/// One stream of the archive: its reader, and what to check once it is read to its end.
pub struct Source {
    /// The client's standard output.
    pub reader: Box<dyn Read + Send>,
    /// Waits for the client and checks how it ended.
    pub done: Box<dyn FnOnce() -> Result<(), String> + Send>,
}

/// The streams of `plan`, in order: `globals.sql` first when asked, then each database.
#[must_use]
pub fn stream_names(plan: &DumpPlan) -> Vec<String> {
    let mut names = Vec::new();
    if plan.globals {
        names.push("globals.sql".to_owned());
    }
    names.extend(plan.databases.iter().cloned());
    names
}

/// Packs `meta/backup.json` and every stream `open` gives, uploading through `sink`.
///
/// # Errors
/// A stream that cannot open or that ended badly, the archive, an upload.
pub fn pack<S: PartSink + 'static>(
    plan: &DumpPlan,
    sink: S,
    mut open: impl FnMut(&str, bool) -> Result<Source, String>,
) -> Result<Outcome, String> {
    let recipients: Vec<&str> = plan.recipients.iter().map(String::as_str).collect();
    let writer = PartWriter::new(sink, plan.parts.clone(), plan.part_size);
    let mut packer = Packer::new(&recipients, writer).map_err(|e| e.to_string())?;
    let meta = serde_json::to_vec_pretty(&plan.meta).map_err(|e| e.to_string())?;
    packer
        .add_bytes("meta/backup.json", &meta)
        .map_err(|e| e.to_string())?;
    let names = stream_names(plan);
    let mut streams = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let source = open(name, i + 1 == names.len())?;
        let entries = packer
            .add_stream(&format!("dump/{name}"), source.reader, plan.chunk)
            .map_err(|e| format!("dump/{name}: {e}"))?;
        (source.done)()?;
        streams.push((name.clone(), entries));
    }
    let (manifest, writer) = packer.finish().map_err(|e| e.to_string())?;
    let uploaded = writer.finish().map_err(|e| e.to_string())?;
    Ok(Outcome {
        format: manifest.format,
        file_count: manifest.file_count,
        bytes_plain: manifest.bytes,
        sha256_tar: manifest.sha256_tar,
        parts: uploaded.parts,
        bytes_cipher: uploaded.bytes,
        sha256_cipher: uploaded.sha256,
        streams,
    })
}

/// A reader that calls `first` once, at its first byte (the client has connected).
struct FirstByte<R> {
    inner: R,
    first: Option<Box<dyn FnOnce() + Send>>,
}

impl<R: Read> Read for FirstByte<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0
            && let Some(first) = self.first.take()
        {
            first();
        }
        Ok(n)
    }
}

/// The argv of stream `name`'s client (never a password).
#[must_use]
pub fn argv(plan: &DumpPlan, name: &str) -> Vec<String> {
    let port = plan.port.to_string();
    let common = ["-h", &plan.host, "-p", &port, "-U", &plan.user, "-w"].map(str::to_owned);
    if name == "globals.sql" {
        let mut v = vec![
            "pg_dumpall".to_owned(),
            "--globals-only".to_owned(),
            "--no-role-passwords".to_owned(),
        ];
        v.extend(common);
        v
    } else {
        let mut v = vec!["pg_dump".to_owned(), "--format=custom".to_owned()];
        v.extend(common);
        v.push(format!("--dbname={name}"));
        v
    }
}

fn spawn(argv: &[String], passfile: Option<&std::path::Path>) -> Result<Child, String> {
    let (program, rest) = argv.split_first().ok_or("an empty command")?;
    let mut command = Command::new(program);
    command
        .args(rest)
        .env_remove("PGPASSWORD")
        .env("PGCONNECT_TIMEOUT", "30")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match passfile {
        Some(path) => command.env("PGPASSFILE", path),
        None => command.env_remove("PGPASSFILE"),
    };
    command
        .spawn()
        .map_err(|e| format!("{program} does not start: {e}"))
}

/// Runs the plan's dump with the engine's own clients, uploading through `sink`.
///
/// # Errors
/// As [`pack`]; the password file; a client failing (its standard error, end kept, password
/// redacted by the caller).
pub fn run<S: PartSink + 'static>(input: &Input, sink: S) -> Result<Outcome, String> {
    let plan = &input.plan;
    let dir = std::env::var_os("EVER_HELPER_RUN").map_or_else(pgpass::default_dir, PathBuf::from);
    let pass = match &input.password {
        Some(password) => Some(PassFile::create(
            &dir, &plan.host, plan.port, &plan.user, password,
        )?),
        None => None,
    };
    let path = pass.as_ref().and_then(|p| p.path().map(ToOwned::to_owned));
    let pass = Arc::new(Mutex::new(pass));
    let outcome = pack(plan, sink, |name, last| {
        let mut child = spawn(&argv(plan, name), path.as_deref())?;
        let stdout = child.stdout.take().ok_or("no standard output")?;
        let mut stderr = child.stderr.take().ok_or("no standard error")?;
        let collected = std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = stderr.read_to_end(&mut all);
            let start = all.len().saturating_sub(STDERR_KEPT);
            (
                String::from_utf8_lossy(&all[start..]).into_owned(),
                start > 0,
            )
        });
        let first: Option<Box<dyn FnOnce() + Send>> = last.then(|| {
            let pass = Arc::clone(&pass);
            Box::new(move || {
                // The last client has connected: the file is no longer needed.
                if let Some(p) = pass.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
                    p.forget();
                }
            }) as Box<dyn FnOnce() + Send>
        });
        let program = argv(plan, name).first().cloned().unwrap_or_default();
        Ok(Source {
            reader: Box::new(FirstByte {
                inner: stdout,
                first,
            }),
            done: Box::new(move || {
                let status = child.wait().map_err(|e| format!("{program}: {e}"))?;
                let (err, cut) = collected.join().unwrap_or_default();
                if status.success() {
                    Ok(())
                } else {
                    Err(format!(
                        "{program} exited {}: {}{}",
                        status.code().unwrap_or(-1),
                        if cut { "…" } else { "" },
                        err.trim()
                    ))
                }
            }),
        })
    });
    // Every exit path: the file goes with its guard.
    if let Some(p) = pass.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
        p.forget();
    }
    outcome
}
