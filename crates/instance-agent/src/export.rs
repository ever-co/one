//! The runtime's side of export before destroy (spec 019 decisions 16, 19–20, 39–48; PS §7.6, §8.1).
//!
//! `export_workspace` packs the export roots with the shared format crate (`ever-one-workspace-export`:
//! tar → zstd → age) to the instance's archive **recipient** and streams the ciphertext into the
//! presigned multipart URLs Ever One handed out, one part at a time, each `PUT` tried three times.
//! Ever One completes the upload and verifies the whole object itself; the manifest answered here is
//! the producer's claim it checks.
//!
//! `restore_workspace` restores a hand-over into this instance: `prepare` makes an age key pair that
//! lives only in this process's memory (an hour at most) and answers its recipient; `fetch` downloads
//! the `restore` hand-over Ever One re-encrypted to it, decrypts, verifies and unpacks it into
//! [`RESTORE_ROOTS`]. No archive **identity** ever reaches the runtime.
//!
//! **Who reads and writes the roots.** On a VM the supervisor runs as `ever-agent`, which cannot read
//! `agent`'s workspace (decision 44): the packing and unpacking run as the harness user through the
//! [`Launcher`] (`ever-instance-agent workspace-pack`, `workspace-unpack` and `workspace-clean`;
//! [`pack_main`], [`unpack_main`], [`clean_main`]), the ciphertext crossing the process boundary on
//! stdout or stdin, the restore key on stdin (never argv or the environment). The supervisor keeps the
//! network side: the presigned URLs, the parts and their retries. [`Worker::InProcess`] runs the same
//! code on a thread, for a single-uid pod and for tests.
//!
//! **What never leaves.** A presigned URL is a credential and the restore key is one: neither is
//! logged, put into an error or stored. An error names no file of the workspace either. The plaintext
//! is written only below the restored roots, in a staging directory that is removed when the restore
//! fails; [`Archive::needs_cleaning`] says when that is not confirmed.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead as _, Read as _, Write as _};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use ever_one_instance_proto::link::{
    CommandError, ExportUpload, ExportWorkspaceArgs, ExportWorkspaceResult, RestorePhase,
    RestoreWorkspaceArgs, RestoreWorkspaceResult, WorkspaceManifest,
};
use ever_one_workspace_export::{self as wx, Manifest, PackError, Restored, Root};
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _,
};
use tokio::time::Instant;

use crate::config::Paths;
use crate::launcher::{LaunchSpec, Launcher, Sig, Signaller};

/// S3's smallest part (every part but the last).
pub const MIN_PART_SIZE: u64 = 5 * 1024 * 1024;
/// The largest part this runtime takes: one part is held in memory while it uploads, and the
/// supervisor's unit has a memory limit (Ever One's `archive.part_size_mb` is capped the same).
pub const MAX_PART_SIZE: u64 = 256 * 1024 * 1024;
/// S3's most parts of one object.
const MAX_PARTS: usize = 10_000;
/// How long a restore key lives (decision 16).
pub const RESTORE_KEY_TTL: Duration = Duration::from_hours(1);
/// The roots a restore writes. `memory` is the client memory repo's checkout: a fresh instance clones
/// it again (IA's rebuild row), and `agent` may not write it (IA G1). The export keeps it.
pub const RESTORE_ROOTS: [&str; 3] = ["workspace", "work", "home-agent"];
/// Restore keys held at once; a new `prepare` drops the oldest beyond this.
const MAX_RESTORE_KEYS: usize = 8;
/// Attempts per part: the first and two retries (decision 20).
const PUT_ATTEMPTS: u32 = 3;
/// One attempt at one part gives up after this long.
const PUT_TIMEOUT: Duration = Duration::from_mins(30);
/// A download that delivers nothing for this long is broken.
const STALL: Duration = Duration::from_secs(120);
/// A worker that neither reads, writes nor ends for this long is stopped.
const WORKER_STALL: Duration = Duration::from_mins(10);
/// What is kept of a worker's diagnostics: its last lines, the report among them.
const MAX_WORKER_TEXT: usize = 256 * 1024;
/// The most `git_heads` an answer carries, in JSON bytes: an export of very many repositories names
/// the first ones, so a `command.result` always fits a frame.
const MAX_HEADS_BYTES: usize = 48 * 1024;

fn fail(code: &str, detail: impl Into<String>) -> CommandError {
    CommandError {
        code: code.to_owned(),
        detail: detail.into(),
    }
}

fn verify_error(e: &wx::VerifyError) -> CommandError {
    fail(e.check.as_str(), e.detail.clone())
}

/// A failed pack as the controller sees it: the kind of failure, never a file's name.
fn pack_error(e: &PackError) -> CommandError {
    match e {
        PackError::Recipient(_) => fail("no_recipient", e.to_string()),
        PackError::Output(e) => fail("upload", format!("writing the export: {}", e.kind())),
        PackError::Root(_) => fail("pack", e.to_string()),
        PackError::Source(e) => {
            let refusal = e.get_ref().and_then(|e| e.downcast_ref::<wx::Refusal>());
            fail(
                "pack",
                match (refusal, e.kind()) {
                    (Some(refusal), _) => refusal.to_string(),
                    (None, io::ErrorKind::UnexpectedEof) => {
                        "a file of the workspace changed while it was exported".to_owned()
                    }
                    (None, io::ErrorKind::PermissionDenied) => {
                        "a file or directory of the workspace cannot be read".to_owned()
                    }
                    (None, kind) => format!("reading the workspace: {kind}"),
                },
            )
        }
    }
}

/// Keeps the first entries of `heads` that fit [`MAX_HEADS_BYTES`] of JSON.
fn cap_heads(heads: &mut BTreeMap<String, String>) {
    let mut left = MAX_HEADS_BYTES;
    heads.retain(|path, hash| {
        let size = serde_json::to_string(&(path, hash)).map_or(usize::MAX, |s| s.len());
        left = left.saturating_sub(size);
        left > 0
    });
}

/// The wire form of a manifest.
#[must_use]
pub fn to_wire(mut m: Manifest) -> WorkspaceManifest {
    cap_heads(&mut m.git_heads);
    WorkspaceManifest {
        file_count: m.file_count,
        bytes: m.bytes,
        sha256_tar: m.sha256_tar,
        sha256_ciphertext: m.sha256_ciphertext,
        git_heads: m.git_heads,
        skipped: m.skipped,
        format: m.format,
    }
}

/// What a restore is checked against. A hand-over is the same payload under another recipient: its
/// ciphertext differs by construction, so the counts and the tar's SHA-256 are what bind it to the
/// export.
fn expected_of(m: &WorkspaceManifest) -> Manifest {
    Manifest {
        file_count: m.file_count,
        bytes: m.bytes,
        sha256_tar: m.sha256_tar.clone(),
        sha256_ciphertext: String::new(),
        git_heads: BTreeMap::new(),
        skipped: m.skipped,
        format: wx::FORMAT.to_owned(),
    }
}

/// Whether the runtime uses this presigned URL: `https`, or `http` to this machine itself (a store
/// beside the process, as in tests). Anything else would show the URL to the network.
fn usable_url(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    match url.scheme() {
        "https" => true,
        "http" => {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        _ => false,
    }
}

/// An id a command names, as it is answered and logged: short, and nothing but a plain word.
fn check_id(what: &str, id: &str) -> Result<(), CommandError> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':');
    if id.is_empty() || id.len() > 128 || !id.bytes().all(plain) {
        return Err(fail(
            "bad_args",
            format!("{what} is 1–128 letters, digits, `-`, `_`, `.` or `:`"),
        ));
    }
    Ok(())
}

/// Where the packing and unpacking run.
#[derive(Clone)]
pub enum Worker {
    /// On a thread of this process (a pod's single uid; tests).
    InProcess,
    /// As the harness user: `exe workspace-pack`, `workspace-unpack` and `workspace-clean` through
    /// `launcher`.
    Launched {
        /// Starts processes as the harness user.
        launcher: Arc<dyn Launcher>,
        /// This binary.
        exe: PathBuf,
    },
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InProcess => f.write_str("InProcess"),
            Self::Launched { exe, .. } => f.debug_struct("Launched").field("exe", exe).finish(),
        }
    }
}

#[derive(Clone)]
struct RestoreKey {
    identity: String,
    made: Instant,
}

type Keys = Arc<Mutex<HashMap<String, RestoreKey>>>;

/// Export and restore for one process.
pub struct Archive {
    client: reqwest::Client,
    roots: Vec<Root>,
    worker: Worker,
    keys: Keys,
    retry: Duration,
    key_ttl: Duration,
    stall: Duration,
    /// One of export, restore and cleaning runs at a time.
    running: tokio::sync::Mutex<()>,
    /// A restore ran and its staging directories are not confirmed gone.
    dirty: AtomicBool,
}

impl std::fmt::Debug for Archive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Archive")
            .field("roots", &self.roots)
            .field("worker", &self.worker)
            .finish_non_exhaustive()
    }
}

/// A started pack: the ciphertext, then the manifest.
struct PackJob {
    output: Pin<Box<dyn AsyncRead + Send>>,
    done: BoxFuture<'static, Result<Manifest, CommandError>>,
    signal: Option<Signaller>,
}

/// A started unpack, its targets checked: the ciphertext goes in, the figures come out.
struct UnpackJob {
    input: Pin<Box<dyn AsyncWrite + Send>>,
    done: BoxFuture<'static, Result<Restored, CommandError>>,
    signal: Option<Signaller>,
}

/// What a worker process reports on its last line (stderr for `workspace-pack`, whose stdout is the
/// export; stdout for the others).
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Report {
    Manifest(Manifest),
    Ready(bool),
    Restored(Restored),
    Cleaned(u64),
    Error(CommandError),
}

impl Archive {
    /// The export roots of PS §8.1 at `paths`: `workspace`, `work` (the task worktrees), `memory`
    /// and `home-agent`. `client` reaches the object store (presigned URLs: no credentials).
    #[must_use]
    pub fn new(client: reqwest::Client, paths: &Paths, worker: Worker) -> Self {
        Self::with_roots(
            client,
            vec![
                Root::new("workspace", &paths.workspace),
                Root::new("work", &paths.tasks),
                Root::new("memory", &paths.memory),
                Root::new("home-agent", &paths.home),
            ],
        )
        .with_worker(worker)
    }

    /// Explicit roots (each one of the format's root names), packed and unpacked in this process.
    #[must_use]
    pub fn with_roots(client: reqwest::Client, roots: Vec<Root>) -> Self {
        Self {
            client,
            roots,
            worker: Worker::InProcess,
            keys: Arc::default(),
            retry: Duration::from_secs(2),
            key_ttl: RESTORE_KEY_TTL,
            stall: STALL,
            running: tokio::sync::Mutex::new(()),
            dirty: AtomicBool::new(false),
        }
    }

    /// Where the packing and unpacking run.
    #[must_use]
    pub fn with_worker(mut self, worker: Worker) -> Self {
        self.worker = worker;
        self
    }

    /// The pause before a part's second attempt (doubled before the third); tests shorten it.
    #[must_use]
    pub const fn with_retry(mut self, retry: Duration) -> Self {
        self.retry = retry;
        self
    }

    /// How long a restore key lives; tests shorten it.
    #[must_use]
    pub const fn with_key_ttl(mut self, ttl: Duration) -> Self {
        self.key_ttl = ttl;
        self
    }

    /// How long a download may deliver nothing; tests shorten it.
    #[must_use]
    pub const fn with_stall(mut self, stall: Duration) -> Self {
        self.stall = stall;
        self
    }

    fn restore_roots(&self) -> Vec<Root> {
        self.roots
            .iter()
            .filter(|r| RESTORE_ROOTS.contains(&r.name.as_str()))
            .cloned()
            .collect()
    }

    /// The checks of `export_workspace` that need no I/O: `known` is the recipient read from the
    /// secrets edge's `archive` item, and the controller's must equal it. Answers the part size.
    /// No refusal repeats an argument.
    ///
    /// # Errors
    /// `no_recipient`, `recipient_mismatch`, `bad_args`, `upload_expired`.
    pub fn check_export(
        args: &ExportWorkspaceArgs,
        known: Option<&str>,
    ) -> Result<usize, CommandError> {
        check_id("export_id", &args.export_id)?;
        let Some(known) = known.map(str::trim).filter(|k| !k.is_empty()) else {
            return Err(fail(
                "no_recipient",
                "the archive recipient has not been read from the secrets edge",
            ));
        };
        if args.recipient.trim() != known {
            return Err(fail(
                "recipient_mismatch",
                "the controller's recipient is not the one the secrets edge holds",
            ));
        }
        if !wx::valid_recipient(known) {
            return Err(fail(
                "no_recipient",
                "the secrets edge's archive recipient does not parse",
            ));
        }
        if args.upload.urls.is_empty() || args.upload.urls.len() > MAX_PARTS {
            return Err(fail("bad_args", format!("1–{MAX_PARTS} upload URLs")));
        }
        if !args.upload.urls.iter().all(|u| usable_url(u)) {
            return Err(fail("bad_args", "an upload URL is not an https URL"));
        }
        if !(MIN_PART_SIZE..=MAX_PART_SIZE).contains(&args.upload.part_size) {
            return Err(fail(
                "bad_args",
                format!("part_size is {MIN_PART_SIZE}–{MAX_PART_SIZE} bytes"),
            ));
        }
        if args.upload.expires_at <= OffsetDateTime::now_utc() {
            return Err(fail("upload_expired", "the upload URLs have expired"));
        }
        usize::try_from(args.upload.part_size)
            .map_err(|_| fail("bad_args", "part_size does not fit this machine"))
    }

    /// `export_workspace` (decision 20): [`Archive::check_export`], then pack and upload. The
    /// answer is given only once the packer reported success and what was uploaded hashes to what it
    /// packed: a packer that failed half-way, or a stream cut short, leaves parts behind but no
    /// manifest.
    ///
    /// # Errors
    /// Those of [`Archive::check_export`], `too_large`, `upload`, `upload_expired`, `pack`.
    pub async fn export(
        &self,
        args: &ExportWorkspaceArgs,
        known: Option<&str>,
    ) -> Result<ExportWorkspaceResult, CommandError> {
        let part_size = Self::check_export(args, known)?;
        let _one = self.running.lock().await;
        let mut job = self.start_pack(args.recipient.trim()).await?;
        let uploaded = upload(
            &self.client,
            &mut job.output,
            &args.upload,
            part_size,
            self.retry,
        )
        .await;
        // Closing the output stops a packer that still writes.
        drop(job.output);
        if uploaded.is_err()
            && let Some(signal) = &job.signal
        {
            signal.send(Sig::Kill);
        }
        let packed = settle(job.done, job.signal.as_ref(), "pack").await;
        let uploaded = uploaded?;
        let manifest = packed?;
        if manifest.sha256_ciphertext != uploaded.sha256 {
            return Err(fail(
                "pack",
                "the bytes uploaded are not the bytes the packer wrote",
            ));
        }
        Ok(ExportWorkspaceResult {
            export_id: args.export_id.clone(),
            manifest: to_wire(manifest),
            parts: uploaded.parts,
            ciphertext_bytes: uploaded.bytes,
        })
    }

    async fn start_pack(&self, recipient: &str) -> Result<PackJob, CommandError> {
        match &self.worker {
            Worker::InProcess => {
                let (sink, output) = tokio::io::duplex(1 << 20);
                let roots = self.roots.clone();
                let recipient = recipient.to_owned();
                let handle = tokio::task::spawn_blocking(move || {
                    let sink = tokio_util::io::SyncIoBridge::new(sink);
                    wx::pack(&roots, &recipient, sink)
                        .map(|(manifest, _)| manifest)
                        .map_err(|e| pack_error(&e))
                });
                Ok(PackJob {
                    output: Box::pin(output),
                    done: async move {
                        handle
                            .await
                            .map_err(|_| fail("pack", "the export thread panicked"))?
                    }
                    .boxed(),
                    signal: None,
                })
            }
            Worker::Launched { launcher, exe } => {
                let mut argv = vec![
                    exe.display().to_string(),
                    "workspace-pack".to_owned(),
                    "--recipient".to_owned(),
                    recipient.to_owned(),
                ];
                argv.extend(root_args(&self.roots));
                let mut p = launcher
                    .spawn(spec(argv))
                    .await
                    .map_err(|e| fail("pack", format!("the packer did not start: {e:#}")))?;
                drop(p.stdin.take());
                let output = p
                    .stdout
                    .take()
                    .ok_or_else(|| fail("pack", "the packer has no stdout"))?;
                let notes = tokio::spawn(read_tail(p.stderr.take()));
                let signal = p.signaller();
                Ok(PackJob {
                    output,
                    done: async move {
                        let exit = p.wait().await;
                        let text = notes.await.unwrap_or_default();
                        match (last_report(&text), exit) {
                            (Some(Report::Manifest(m)), Some(0)) => Ok(m),
                            (Some(Report::Error(e)), _) => Err(e),
                            (_, exit) => Err(fail(
                                "pack",
                                format!("the packer exited with {exit:?} and no manifest"),
                            )),
                        }
                    }
                    .boxed(),
                    signal: Some(signal),
                })
            }
        }
    }

    /// `restore_workspace {phase: prepare}`: a fresh key pair for `restore_id`, kept in memory for an
    /// hour (then dropped by a timer); answers its recipient.
    ///
    /// # Errors
    /// `bad_args` for an id that is no plain word.
    pub fn prepare(&self, restore_id: &str) -> Result<RestoreWorkspaceResult, CommandError> {
        check_id("restore_id", restore_id)?;
        let pair = wx::generate();
        let now = Instant::now();
        let ttl = self.key_ttl;
        {
            let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
            keys.retain(|_, k| now.duration_since(k.made) < ttl);
            keys.remove(restore_id);
            while keys.len() >= MAX_RESTORE_KEYS {
                let Some(oldest) = keys
                    .iter()
                    .min_by_key(|(_, k)| k.made)
                    .map(|(id, _)| id.clone())
                else {
                    break;
                };
                keys.remove(&oldest);
            }
            keys.insert(
                restore_id.to_owned(),
                RestoreKey {
                    identity: pair.identity,
                    made: now,
                },
            );
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let keys = Arc::downgrade(&self.keys);
            let id = restore_id.to_owned();
            runtime.spawn(async move {
                tokio::time::sleep(ttl).await;
                if let Some(keys) = keys.upgrade() {
                    forget(&keys, &id, now);
                }
            });
        }
        Ok(RestoreWorkspaceResult {
            restore_id: restore_id.to_owned(),
            phase: RestorePhase::Prepare,
            recipient: Some(pair.recipient),
            expires_at: Some(OffsetDateTime::now_utc() + ttl),
            file_count: None,
            bytes: None,
            sha256_tar: None,
            links_left_out: None,
        })
    }

    /// Whether a restore key for `restore_id` is held.
    #[must_use]
    pub fn holds_key(&self, restore_id: &str) -> bool {
        self.key(restore_id).is_some()
    }

    fn key(&self, restore_id: &str) -> Option<RestoreKey> {
        let keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        keys.get(restore_id)
            .filter(|k| k.made.elapsed() < self.key_ttl)
            .cloned()
    }

    /// The checks of a `fetch` that need no I/O: a `url`, a manifest of this format, and the key
    /// `prepare` made.
    ///
    /// # Errors
    /// `bad_args`, `no_key`.
    pub fn check_fetch(&self, args: &RestoreWorkspaceArgs) -> Result<(), CommandError> {
        self.fetch_inputs(args).map(|_| ())
    }

    fn fetch_inputs<'a>(
        &self,
        args: &'a RestoreWorkspaceArgs,
    ) -> Result<(&'a str, RestoreKey, Manifest), CommandError> {
        check_id("restore_id", &args.restore_id)?;
        let url = args
            .url
            .as_deref()
            .filter(|u| !u.is_empty())
            .ok_or_else(|| fail("bad_args", "fetch needs the hand-over's url"))?;
        if !usable_url(url) {
            return Err(fail("bad_args", "the hand-over's url is not an https URL"));
        }
        let manifest = args.manifest.as_ref().ok_or_else(|| {
            fail(
                "bad_args",
                "fetch needs the export's manifest (Ever One's verified figures)",
            )
        })?;
        if !manifest.format.is_empty() && manifest.format != wx::FORMAT {
            return Err(fail(
                "bad_args",
                format!("the manifest's format is not {}", wx::FORMAT),
            ));
        }
        let key = self.key(&args.restore_id).ok_or_else(|| {
            fail(
                "no_key",
                "no restore key for this restore: prepare first (keys live an hour, in memory only)",
            )
        })?;
        Ok((url, key, expected_of(manifest)))
    }

    /// `restore_workspace {phase: fetch}` (decision 16): checks the targets first, then downloads the
    /// hand-over at `url`, decrypts it with the key `prepare` made, verifies it against the manifest
    /// and unpacks it into [`RESTORE_ROOTS`] — a root that already holds files only with `overwrite`
    /// (its entries are moved aside and kept). The key is dropped once the copy was read, whatever
    /// the verdict; it is kept for a retry when the download broke, a target held files or the disk
    /// refused a write.
    ///
    /// Nothing is moved into place before the whole copy verified, and after a failure the staging
    /// directories are swept: [`Archive::needs_cleaning`] stays set when that did not succeed.
    ///
    /// # Errors
    /// `bad_args`, `no_key`, `download`, `restore`, or the failed check of the format crate
    /// (`decrypt`, `tar`, `file_count`, `target_not_empty`, …).
    pub async fn fetch(
        &self,
        args: &RestoreWorkspaceArgs,
    ) -> Result<RestoreWorkspaceResult, CommandError> {
        let (url, key, expected) = self.fetch_inputs(args)?;
        let _one = self.running.lock().await;
        self.dirty.store(true, Ordering::SeqCst);
        let outcome = self
            .restore(url, key.identity, expected, args.overwrite)
            .await;
        match &outcome {
            Ok(_) => self.dirty.store(false, Ordering::SeqCst),
            // The unpacker removes its own staging directories; one that was stopped did not.
            Err(_) => {
                let _ = self.sweep().await;
            }
        }
        if outcome.as_ref().err().is_none_or(|e| !keeps_key(&e.code)) {
            forget(&self.keys, &args.restore_id, key.made);
        }
        let restored = outcome?;
        Ok(RestoreWorkspaceResult {
            restore_id: args.restore_id.clone(),
            phase: RestorePhase::Fetch,
            recipient: None,
            expires_at: None,
            file_count: Some(restored.figures.file_count),
            bytes: Some(restored.figures.bytes),
            sha256_tar: Some(restored.figures.sha256_tar),
            links_left_out: Some(restored.links_left_out),
        })
    }

    async fn restore(
        &self,
        url: &str,
        identity: String,
        expected: Manifest,
        overwrite: bool,
    ) -> Result<Restored, CommandError> {
        let mut job = self.start_unpack(identity, expected, overwrite).await?;
        let streamed = download(&self.client, url, &mut job.input, self.stall).await;
        // The end of its input is how the unpacker learns that no more comes: after a download that
        // broke it finds the copy cut short, removes what it wrote and ends. It is not killed: a
        // killed unpacker leaves the plaintext it wrote.
        let _ = tokio::time::timeout(WORKER_STALL, job.input.shutdown()).await;
        drop(job.input);
        let verdict = settle(job.done, job.signal.as_ref(), "restore").await;
        match (streamed, verdict) {
            // Verified to its last byte and in place, however the connection ended.
            (_, Ok(restored)) => Ok(restored),
            (Err(broken), Err(_)) => Err(broken),
            (Ok(()), Err(e)) => Err(e),
        }
    }

    /// Whether a restore may have left plaintext in a staging directory: it is running, or it failed
    /// and the sweep after it did too.
    #[must_use]
    pub fn needs_cleaning(&self) -> bool {
        self.dirty.load(Ordering::SeqCst)
    }

    /// Removes what an interrupted restore left in the roots' staging directories (never anything
    /// that was moved into place). After a restart that cut a restore off.
    ///
    /// # Errors
    /// `restore`: the worker did not run, or a directory could not be removed.
    pub async fn clean(&self) -> Result<u64, CommandError> {
        let _one = self.running.lock().await;
        self.dirty.store(true, Ordering::SeqCst);
        self.sweep().await
    }

    async fn sweep(&self) -> Result<u64, CommandError> {
        let swept = self.discard_staging().await;
        match &swept {
            Ok(_) => self.dirty.store(false, Ordering::SeqCst),
            Err(e) => tracing::warn!(
                detail = %e.detail,
                "restore_workspace: the staging directories were not removed; the next start tries again"
            ),
        }
        swept
    }

    async fn discard_staging(&self) -> Result<u64, CommandError> {
        let roots = self.restore_roots();
        match &self.worker {
            Worker::InProcess => tokio::task::spawn_blocking(move || wx::discard_staging(&roots))
                .await
                .map_err(|_| fail("restore", "the cleaning thread panicked"))?
                .map_err(|e| fail("restore", format!("cleaning up: {e}"))),
            Worker::Launched { launcher, exe } => {
                let mut argv = vec![exe.display().to_string(), "workspace-clean".to_owned()];
                argv.extend(root_args(&roots));
                let mut p = launcher
                    .spawn(spec(argv))
                    .await
                    .map_err(|e| fail("restore", format!("the cleaner did not start: {e:#}")))?;
                drop(p.stdin.take());
                let notes = tokio::spawn(read_tail(p.stdout.take()));
                let signal = p.signaller();
                let done = async move {
                    let exit = p.wait().await;
                    match (last_report(&notes.await.unwrap_or_default()), exit) {
                        (Some(Report::Cleaned(n)), Some(0)) => Ok(n),
                        (Some(Report::Error(e)), _) => Err(e),
                        (_, exit) => Err(fail(
                            "restore",
                            format!("the cleaner exited with {exit:?} and no answer"),
                        )),
                    }
                }
                .boxed();
                settle(done, Some(&signal), "restore").await
            }
        }
    }

    /// Starts the unpacker and waits until it checked the targets.
    async fn start_unpack(
        &self,
        identity: String,
        expected: Manifest,
        overwrite: bool,
    ) -> Result<UnpackJob, CommandError> {
        let roots = self.restore_roots();
        match &self.worker {
            Worker::InProcess => {
                let checked = {
                    let roots = roots.clone();
                    tokio::task::spawn_blocking(move || wx::check_targets(&roots, overwrite))
                        .await
                        .map_err(|_| fail("restore", "the restore thread panicked"))?
                };
                checked.map_err(|e| verify_error(&e))?;
                let (input, source) = tokio::io::duplex(1 << 20);
                let handle = tokio::task::spawn_blocking(move || {
                    let source = tokio_util::io::SyncIoBridge::new(source);
                    wx::unpack(source, &identity, Some(&expected), &roots, overwrite)
                        .map_err(|e| verify_error(&e))
                });
                Ok(UnpackJob {
                    input: Box::pin(input),
                    done: async move {
                        handle
                            .await
                            .map_err(|_| fail("restore", "the restore thread panicked"))?
                    }
                    .boxed(),
                    signal: None,
                })
            }
            Worker::Launched { launcher, exe } => {
                launched_unpack(launcher, exe, &roots, identity, &expected, overwrite).await
            }
        }
    }
}

async fn launched_unpack(
    launcher: &Arc<dyn Launcher>,
    exe: &std::path::Path,
    roots: &[Root],
    identity: String,
    expected: &Manifest,
    overwrite: bool,
) -> Result<UnpackJob, CommandError> {
    let manifest = serde_json::to_string(expected).map_err(|e| fail("restore", e.to_string()))?;
    let mut argv = vec![
        exe.display().to_string(),
        "workspace-unpack".to_owned(),
        "--manifest".to_owned(),
        manifest,
    ];
    if overwrite {
        argv.push("--overwrite".to_owned());
    }
    argv.extend(root_args(roots));
    let mut p = launcher
        .spawn(spec(argv))
        .await
        .map_err(|e| fail("restore", format!("the unpacker did not start: {e:#}")))?;
    let signal = p.signaller();
    let stdout = p
        .stdout
        .take()
        .ok_or_else(|| fail("restore", "the unpacker has no stdout"))?;
    let mut stdin = p
        .stdin
        .take()
        .ok_or_else(|| fail("restore", "the unpacker has no stdin"))?;
    let notes = tokio::spawn(read_tail(p.stderr.take()));
    let mut lines = tokio::io::BufReader::new(stdout.take(MAX_WORKER_TEXT as u64));
    let mut first = String::new();
    let read = tokio::time::timeout(STALL, lines.read_line(&mut first)).await;
    match (read, serde_json::from_str::<Report>(first.trim())) {
        (Ok(Ok(_)), Ok(Report::Ready(true))) => {}
        (_, Ok(Report::Error(e))) => {
            let _ = p.wait().await;
            return Err(e);
        }
        // Nothing was written yet, so nothing is left behind by stopping it.
        _ => {
            signal.send(Sig::Kill);
            let _ = p.wait().await;
            let text = notes.await.unwrap_or_default();
            return Err(fail(
                "restore",
                format!("the unpacker did not start: {}", last_line(&text)),
            ));
        }
    }
    // The key goes over the pipe, never through argv or the environment.
    let sent = async {
        stdin.write_all(identity.as_bytes()).await?;
        stdin.write_all(b"\n").await
    }
    .await;
    drop(identity);
    if sent.is_err() {
        signal.send(Sig::Kill);
        let _ = p.wait().await;
        return Err(fail("restore", "the unpacker stopped reading"));
    }
    Ok(UnpackJob {
        input: stdin,
        done: async move {
            let mut rest = String::new();
            let _ = lines.read_to_string(&mut rest).await;
            let exit = p.wait().await;
            match (last_report(&rest), exit) {
                (Some(Report::Restored(r)), Some(0)) => Ok(r),
                (Some(Report::Error(e)), _) => Err(e),
                (_, exit) => Err(fail(
                    "restore",
                    format!("the unpacker exited with {exit:?} and no figures"),
                )),
            }
        }
        .boxed(),
        signal: Some(signal),
    })
}

/// Waits for a worker's verdict; one that does not end within [`WORKER_STALL`] is stopped.
async fn settle<T>(
    mut done: BoxFuture<'static, Result<T, CommandError>>,
    signal: Option<&Signaller>,
    code: &str,
) -> Result<T, CommandError> {
    if let Ok(verdict) = tokio::time::timeout(WORKER_STALL, &mut done).await {
        return verdict;
    }
    if let Some(signal) = signal {
        signal.send(Sig::Kill);
        let _ = tokio::time::timeout(STALL, done).await;
    }
    Err(fail(
        code,
        format!("the worker did not end within {} s", WORKER_STALL.as_secs()),
    ))
}

fn forget(keys: &Mutex<HashMap<String, RestoreKey>>, restore_id: &str, made: Instant) {
    let mut keys = keys.lock().unwrap_or_else(PoisonError::into_inner);
    // A later `prepare` of the same restore made another key: that one stays.
    if keys.get(restore_id).is_some_and(|k| k.made == made) {
        keys.remove(restore_id);
    }
}

/// A failure that keeps the restore key: nothing was read, or the copy is fine and the disk was not.
fn keeps_key(code: &str) -> bool {
    matches!(code, "download" | "target_not_empty" | "output" | "restore")
}

fn root_args(roots: &[Root]) -> Vec<String> {
    roots
        .iter()
        .flat_map(|r| {
            [
                "--root".to_owned(),
                format!("{}={}", r.name, r.path.display()),
            ]
        })
        .collect()
}

/// A worker's launch: a fresh name the image's polkit rule admits (`[a-z0-9_]+`), a minimal
/// environment (IA §11.5: never a secret).
fn spec(argv: Vec<String>) -> LaunchSpec {
    LaunchSpec {
        name: format!("ws_{}", ulid::Ulid::new().to_string().to_ascii_lowercase()),
        argv,
        cwd: std::env::temp_dir(),
        env: vec![("PATH".to_owned(), "/usr/local/bin:/usr/bin:/bin".to_owned())],
    }
}

/// Reads to the end and keeps the last [`MAX_WORKER_TEXT`] bytes.
async fn read_tail(reader: Option<Pin<Box<dyn AsyncRead + Send>>>) -> String {
    let mut bytes = Vec::new();
    if let Some(mut r) = reader {
        while let Ok(n) = r.read_buf(&mut bytes).await {
            if n == 0 {
                break;
            }
            if bytes.len() > 2 * MAX_WORKER_TEXT {
                bytes.drain(..bytes.len() - MAX_WORKER_TEXT);
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The last line of a worker's diagnostics, short and without anything secret-shaped.
fn last_line(text: &str) -> String {
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no output");
    crate::redact::redact(line).chars().take(300).collect()
}

fn last_report(text: &str) -> Option<Report> {
    text.lines()
        .rev()
        .find_map(|l| serde_json::from_str::<Report>(l.trim()).ok())
}

/// What went to the store.
#[derive(Debug)]
struct Uploaded {
    parts: u32,
    bytes: u64,
    sha256: String,
}

/// Reads the packer's output part by part and `PUT`s each one; every part but the last is exactly
/// `part_size` bytes, and an output that ends on a part boundary sends no empty part. One part is in
/// memory at a time.
async fn upload<R: AsyncRead + Unpin + ?Sized>(
    client: &reqwest::Client,
    source: &mut R,
    plan: &ExportUpload,
    part_size: usize,
    retry: Duration,
) -> Result<Uploaded, CommandError> {
    let mut hash = Sha256::new();
    let mut next = 0usize;
    let mut sent = 0u64;
    loop {
        let mut buf = Vec::with_capacity(part_size);
        while buf.len() < part_size {
            let have = buf.len();
            let mut rest = (&mut *source).take((part_size - have) as u64);
            let n = tokio::time::timeout(WORKER_STALL, rest.read_buf(&mut buf))
                .await
                .map_err(|_| fail("pack", "the packer stopped writing"))?
                .map_err(|e| fail("pack", format!("reading the packer: {}", e.kind())))?;
            if n == 0 {
                break;
            }
            hash.update(&buf[have..]);
        }
        if buf.is_empty() && next > 0 {
            break;
        }
        let last = buf.len() < part_size;
        let Some(url) = plan.urls.get(next) else {
            return Err(fail(
                "too_large",
                format!(
                    "the export needs more than {} parts of {part_size} bytes",
                    plan.urls.len()
                ),
            ));
        };
        let len = buf.len() as u64;
        put(client, url, Bytes::from(buf), plan.expires_at, retry).await?;
        next += 1;
        sent += len;
        if last {
            break;
        }
    }
    Ok(Uploaded {
        parts: u32::try_from(next).unwrap_or(u32::MAX),
        bytes: sent,
        sha256: hex::encode(hash.finalize()),
    })
}

/// One part: up to [`PUT_ATTEMPTS`] attempts; a refusal (a `4xx` but `408`/`429`) is final, and a
/// `403` after the URLs' expiry is `upload_expired`. No error holds the URL.
async fn put(
    client: &reqwest::Client,
    url: &str,
    body: Bytes,
    expires_at: OffsetDateTime,
    retry: Duration,
) -> Result<(), CommandError> {
    let mut last = String::new();
    for attempt in 0..PUT_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(retry * attempt).await;
        }
        match client
            .put(url)
            .timeout(PUT_TIMEOUT)
            .body(body.clone())
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => return Ok(()),
            Ok(r)
                if r.status() == reqwest::StatusCode::FORBIDDEN
                    && OffsetDateTime::now_utc() >= expires_at =>
            {
                return Err(fail("upload_expired", "the upload URLs expired mid-export"));
            }
            Ok(r)
                if r.status().is_client_error()
                    && r.status() != reqwest::StatusCode::REQUEST_TIMEOUT
                    && r.status() != reqwest::StatusCode::TOO_MANY_REQUESTS =>
            {
                return Err(fail(
                    "upload",
                    format!("the store refused a part: HTTP {}", r.status()),
                ));
            }
            Ok(r) => last = format!("HTTP {}", r.status()),
            Err(e) => last = e.without_url().to_string(),
        }
    }
    Err(fail(
        "upload",
        format!("a part failed {PUT_ATTEMPTS} times: {last}"),
    ))
}

/// Streams the hand-over into the unpacker. A transport failure is `download`; an unpacker that
/// stopped reading (it found the copy bad) is left to report its own verdict.
async fn download<W: AsyncWrite + Unpin + ?Sized>(
    client: &reqwest::Client,
    url: &str,
    sink: &mut W,
    stall: Duration,
) -> Result<(), CommandError> {
    let stalled = || {
        fail(
            "download",
            format!("nothing arrived for {} s", stall.as_secs()),
        )
    };
    let broken = |e: reqwest::Error| fail("download", e.without_url().to_string());
    let mut response = tokio::time::timeout(stall, client.get(url).send())
        .await
        .map_err(|_| stalled())?
        .map_err(broken)?;
    if !response.status().is_success() {
        return Err(fail(
            "download",
            format!("the store answered HTTP {}", response.status()),
        ));
    }
    while let Some(chunk) = tokio::time::timeout(stall, response.chunk())
        .await
        .map_err(|_| stalled())?
        .map_err(broken)?
    {
        match tokio::time::timeout(WORKER_STALL, sink.write_all(&chunk)).await {
            Ok(Ok(())) => {}
            // It has its verdict, or it will not get one: `settle` finds out.
            _ => return Ok(()),
        }
    }
    Ok(())
}

/// `ever-instance-agent workspace-pack` (run as the harness user): packs `roots` to `recipient`
/// onto stdout and reports `{"manifest": …}` or `{"error": …}` on stderr's last line. Exit 0 on
/// success.
#[must_use]
pub fn pack_main(recipient: &str, roots: &[Root]) -> i32 {
    let stdout = io::BufWriter::with_capacity(1 << 20, io::stdout().lock());
    let report = match wx::pack(roots, recipient, stdout) {
        Ok((mut manifest, mut out)) => match out.flush() {
            Ok(()) => {
                cap_heads(&mut manifest.git_heads);
                Report::Manifest(manifest)
            }
            Err(e) => Report::Error(pack_error(&PackError::Output(e))),
        },
        Err(e) => Report::Error(pack_error(&e)),
    };
    let ok = matches!(report, Report::Manifest(_));
    let mut stderr = io::stderr().lock();
    let _ = writeln!(
        stderr,
        "{}",
        serde_json::to_string(&report).unwrap_or_default()
    );
    i32::from(!ok)
}

fn report_out(report: &Report) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{}", serde_json::to_string(report).unwrap_or_default());
    let _ = out.flush();
}

/// `ever-instance-agent workspace-unpack` (run as the harness user): checks the targets and reports
/// `{"ready": true}` (or the refusal) on stdout, then reads the restore key's line and the
/// ciphertext from stdin, unpacks into `roots` and reports `{"restored": …}` or `{"error": …}`.
/// Exit 0 on success.
#[must_use]
pub fn unpack_main(manifest: &str, overwrite: bool, roots: &[Root]) -> i32 {
    let Ok(expected) = serde_json::from_str::<Manifest>(manifest) else {
        report_out(&Report::Error(fail(
            "bad_args",
            "the manifest does not parse",
        )));
        return 1;
    };
    if let Err(e) = wx::check_targets(roots, overwrite) {
        report_out(&Report::Error(verify_error(&e)));
        return 1;
    }
    report_out(&Report::Ready(true));
    let mut input = io::BufReader::with_capacity(1 << 20, io::stdin().lock());
    let mut identity = String::new();
    if (&mut input).take(512).read_line(&mut identity).is_err() {
        report_out(&Report::Error(fail("restore", "no restore key on stdin")));
        return 1;
    }
    let outcome = wx::unpack(input, identity.trim(), Some(&expected), roots, overwrite);
    drop(identity);
    match outcome {
        Ok(restored) => {
            report_out(&Report::Restored(restored));
            0
        }
        Err(e) => {
            report_out(&Report::Error(verify_error(&e)));
            1
        }
    }
}

/// `ever-instance-agent workspace-clean` (run as the harness user): removes what an interrupted
/// restore left in the staging directories of `roots` and reports `{"cleaned": n}` or
/// `{"error": …}` on stdout. Exit 0 on success.
#[must_use]
pub fn clean_main(roots: &[Root]) -> i32 {
    match wx::discard_staging(roots) {
        Ok(n) => {
            report_out(&Report::Cleaned(n));
            0
        }
        Err(e) => {
            report_out(&Report::Error(fail("restore", format!("cleaning up: {e}"))));
            1
        }
    }
}

/// Parses `name=path` (the workers' `--root`).
///
/// # Errors
/// Not `name=path`, or a name that is not an export root.
pub fn parse_root(arg: &str) -> Result<Root, String> {
    let (name, path) = arg
        .split_once('=')
        .ok_or_else(|| format!("`{arg}` is not name=path"))?;
    if !wx::ROOTS.contains(&name) {
        return Err(format!("`{name}` is not an export root"));
    }
    Ok(Root::new(name, path))
}

#[cfg(test)]
mod tests;
