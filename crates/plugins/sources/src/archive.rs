//! Source archives (spec 029 / H08 decision 26, A-H08-9): what an uploaded archive may hold,
//! checked without unpacking it anywhere, and the normalised archive the platform keeps.
//!
//! Accepted: `.zip`, `.tar`, `.tar.gz`, `.tar.zst`, told apart by their first bytes (never by a
//! name the client chose). Two passes over the raw file:
//!
//! 1. **Check** every entry: no absolute path, no `..`, no symlink or hard link that resolves
//!    outside the root, no path through a symlink, no device file or FIFO, no duplicate, at most
//!    100,000 entries and 2 GiB of content (counted as read, never as declared), and no entry of
//!    1 MiB or more whose compression ratio is above 100:1. A single top-level folder is noted
//!    for stripping; macOS's `__MACOSX/` resource folders are dropped.
//! 2. **Write** the normalised archive: a tar (owners cleared, modes `0644`/`0755`, the folder
//!    stripped) compressed with Zstandard (`ruzstd`, pure Rust), with its SHA-256 and size.
//!
//! A refusal names its reason ([`Refusal::reason`]); an I/O failure of the local disk is not a
//! refusal ([`Failure::Io`]): the caller retries it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};

use sha2::{Digest as _, Sha256};

/// What an archive may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    /// Entries (files, folders and links), as read.
    pub(crate) entries: u64,
    /// Bytes of content, as read.
    pub(crate) bytes: u64,
    /// The highest compression ratio of one entry.
    pub(crate) ratio: u64,
    /// Entries smaller than this are not ratio-checked: their share of a compressed stream is not
    /// measurable, and they cannot make a bomb under the size limit.
    pub(crate) ratio_floor: u64,
}

impl Limits {
    /// Decision 26 (Q-H08-4).
    pub(crate) const SPEC: Self = Self {
        entries: 100_000,
        bytes: 2 << 30,
        ratio: 100,
        ratio_floor: 1 << 20,
    };
}

/// An archive format, by its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    /// `.zip`.
    Zip,
    /// `.tar`.
    Tar,
    /// `.tar.gz`.
    TarGz,
    /// `.tar.zst`.
    TarZst,
}

impl Format {
    /// The format of an archive starting with `head` (at least 262 bytes to recognise a tar).
    pub(crate) fn sniff(head: &[u8]) -> Option<Self> {
        if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
            Some(Self::Zip)
        } else if head.starts_with(&[0x1f, 0x8b]) {
            Some(Self::TarGz)
        } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
            Some(Self::TarZst)
        } else if head.get(257..262) == Some(b"ustar".as_slice()) {
            Some(Self::Tar)
        } else {
            None
        }
    }

    /// `zip`, `tar`, `tar.gz`, `tar.zst`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::Tar => "tar",
            Self::TarGz => "tar.gz",
            Self::TarZst => "tar.zst",
        }
    }
}

/// Why an archive is refused: a machine-readable reason and the entry it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// `path-traversal`, `absolute-path`, `escaping-symlink`, …
    pub(crate) reason: &'static str,
    /// What, in words (an entry's name, a count).
    pub(crate) detail: String,
}

impl Refusal {
    fn new(reason: &'static str, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason, self.detail)
    }
}

/// Why normalising stopped.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The archive is refused.
    Refused(Refusal),
    /// The local disk failed: not the archive's fault.
    Io(io::Error),
}

impl From<Refusal> for Failure {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

/// The normalised archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Normalised {
    /// The uploaded format.
    pub(crate) format: Format,
    /// Lowercase hex SHA-256 of the normalised `.tar.zst`.
    pub(crate) sha256: String,
    /// Its size.
    pub(crate) size_bytes: u64,
    /// Entries it holds.
    pub(crate) entries: u64,
    /// Bytes of content it holds.
    pub(crate) content_bytes: u64,
    /// The top-level folder that was stripped.
    pub(crate) stripped: Option<String>,
}

/// What an entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Symlink(String),
    Hardlink(String),
}

/// One entry as read, its path already cleaned.
#[derive(Debug, Clone)]
struct Meta {
    path: String,
    kind: Kind,
    executable: bool,
    mtime: u64,
}

/// The longest path accepted.
const PATH_MAX: usize = 4096;
/// The longest symlink target read from a zip.
const LINK_MAX: u64 = 4096;
/// macOS's resource folder in zips made by the Finder: dropped.
const MACOS_JUNK: &str = "__MACOSX";

/// The raw file under a decoder: counts what was read and keeps the disk's own errors apart from
/// a corrupt stream.
struct Source<R> {
    inner: R,
    read: Arc<AtomicU64>,
    failed: Arc<Mutex<Option<io::Error>>>,
}

impl<R: Read> Read for Source<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(out) {
            Ok(n) => {
                self.read.fetch_add(n as u64, Ordering::Relaxed);
                Ok(n)
            }
            Err(e) => {
                *self.failed.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(io::Error::new(e.kind(), e.to_string()));
                Err(e)
            }
        }
    }
}

impl<R: Seek> Seek for Source<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// An entry's content, counted against what is left of the size limit.
struct Limited<'a> {
    inner: &'a mut dyn Read,
    read: u64,
    budget: u64,
    over: bool,
}

impl Read for Limited<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(out)?;
        self.read += n as u64;
        if self.read > self.budget {
            self.over = true;
            return Err(io::Error::other("the archive holds more than the limit"));
        }
        Ok(n)
    }
}

/// Opens the raw file for one pass.
struct Opened {
    read: Arc<AtomicU64>,
    failed: Arc<Mutex<Option<io::Error>>>,
}

impl Opened {
    fn new() -> Self {
        Self {
            read: Arc::new(AtomicU64::new(0)),
            failed: Arc::new(Mutex::new(None)),
        }
    }

    fn source(&self, path: &Path) -> Result<Source<BufReader<File>>, Failure> {
        let file = File::open(path).map_err(Failure::Io)?;
        Ok(Source {
            inner: BufReader::with_capacity(64 * 1024, file),
            read: self.read.clone(),
            failed: self.failed.clone(),
        })
    }

    /// A stream error: the disk's when it failed, else the archive is corrupt.
    fn error(&self, e: impl std::fmt::Display) -> Failure {
        match self
            .failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            Some(io) => Failure::Io(io),
            None => Failure::Refused(Refusal::new("corrupt-archive", e.to_string())),
        }
    }

    fn compressed(&self) -> u64 {
        self.read.load(Ordering::Relaxed)
    }
}

/// A cleaned path: `\` read as `/`, `.` and empty segments dropped; `None` for the root itself.
fn clean(raw: &str) -> Result<Option<String>, Refusal> {
    if raw.contains('\0') || raw.len() > PATH_MAX {
        return Err(Refusal::new("invalid-path", printable(raw)));
    }
    let unified = raw.replace('\\', "/");
    let bytes = unified.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if unified.starts_with('/') || drive {
        return Err(Refusal::new("absolute-path", printable(raw)));
    }
    let mut out: Vec<&str> = Vec::new();
    for segment in unified.split('/') {
        match segment {
            "" | "." => {}
            ".." => return Err(Refusal::new("path-traversal", printable(raw))),
            s => out.push(s),
        }
    }
    Ok((!out.is_empty()).then(|| out.join("/")))
}

/// A name as it may be shown (control characters escaped, at most 200 characters).
fn printable(raw: &str) -> String {
    raw.chars()
        .take(200)
        .flat_map(char::escape_default)
        .collect()
}

/// Where a symlink at `link` pointing to `target` lands, relative to the root; `None` when it
/// leaves the root.
fn resolve(link: &str, target: &str) -> Option<String> {
    let target = target.replace('\\', "/");
    let bytes = target.as_bytes();
    if target.starts_with('/') || (bytes.len() >= 2 && bytes[1] == b':') {
        return None;
    }
    let mut at: Vec<&str> = link.split('/').collect();
    at.pop();
    for segment in target.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                at.pop()?;
            }
            s => at.push(s),
        }
    }
    Some(at.join("/"))
}

/// The entry type of a Unix mode (zip's external attributes).
fn unix_kind(mode: u32) -> u32 {
    mode & 0o170_000
}

const S_IFLNK: u32 = 0o120_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;

/// A zip entry's Unix mode: the high 16 bits of its external attributes whenever they are set,
/// whatever system the entry names, else zip's own reading (0 when it has none). Archives made on
/// Windows (by the zip crate, among other tools) are DOS entries that carry their modes, and so
/// their executable bits and links, only there; zip 9 reads a DOS entry from its DOS attributes
/// alone, which would drop both. Only the type and the executable bits are used below.
fn zip_mode(external_attributes: u32, read: Option<u32>) -> u32 {
    match external_attributes >> 16 {
        0 => read.unwrap_or(0),
        high => high,
    }
}

/// A zip entry's time as Unix seconds (0 when it has none or a bad one).
fn zip_mtime(dt: Option<zip::DateTime>) -> u64 {
    let Some(dt) = dt else { return 0 };
    let Ok(month) = time::Month::try_from(dt.month()) else {
        return 0;
    };
    let Ok(date) = time::Date::from_calendar_date(i32::from(dt.year()), month, dt.day()) else {
        return 0;
    };
    let Ok(at) = time::Time::from_hms(dt.hour(), dt.minute(), dt.second()) else {
        return 0;
    };
    u64::try_from(
        time::PrimitiveDateTime::new(date, at)
            .assume_utc()
            .unix_timestamp(),
    )
    .unwrap_or(0)
}

/// What a pass does with each entry: its cleaned description and its content.
type Visit<'a> = dyn FnMut(&Meta, &mut dyn Read) -> Result<(), Failure> + 'a;

/// Walks every entry of the archive, enforcing the limits on what is read.
fn walk(raw: &Path, format: Format, limits: &Limits, visit: &mut Visit<'_>) -> Result<(), Failure> {
    let opened = Opened::new();
    let mut state = Walk {
        limits,
        entries: 0,
        bytes: 0,
    };
    match format {
        Format::Zip => walk_zip(&opened, raw, &mut state, visit),
        Format::Tar => {
            let source = opened.source(raw)?;
            walk_tar(&opened, source, &mut state, visit)
        }
        Format::TarGz => {
            let source = opened.source(raw)?;
            walk_tar(
                &opened,
                flate2::read::MultiGzDecoder::new(source),
                &mut state,
                visit,
            )
        }
        Format::TarZst => {
            let source = opened.source(raw)?;
            let decoder =
                ruzstd::decoding::StreamingDecoder::new(source).map_err(|e| opened.error(e))?;
            walk_tar(&opened, decoder, &mut state, visit)
        }
    }
}

/// How an entry's compressed size is known.
#[derive(Clone, Copy)]
enum Compressed<'a> {
    /// Measured on the stream: what the decoder has read so far.
    Measured(&'a dyn Fn() -> u64),
    /// Declared by the archive (a zip entry's compressed size).
    Known(u64),
}

/// The running counts of a walk.
struct Walk<'a> {
    limits: &'a Limits,
    entries: u64,
    bytes: u64,
}

impl Walk<'_> {
    fn count(&mut self) -> Result<(), Refusal> {
        self.entries += 1;
        if self.entries > self.limits.entries {
            return Err(Refusal::new(
                "too-many-entries",
                format!("more than {} entries", self.limits.entries),
            ));
        }
        Ok(())
    }

    /// Hands one entry to `visit` and checks what its content cost: the size limit, and the
    /// ratio of its bytes to the compressed bytes spent on it. A stream's is measured with
    /// `compressed` (what the decoder has read so far); a zip entry's is known up front.
    fn content(
        &mut self,
        meta: &Meta,
        content: &mut dyn Read,
        visit: &mut Visit<'_>,
        compressed: Compressed<'_>,
    ) -> Result<(), Failure> {
        let before = match compressed {
            Compressed::Measured(read) => read(),
            Compressed::Known(_) => 0,
        };
        let mut limited = Limited {
            inner: content,
            read: 0,
            budget: self.limits.bytes - self.bytes,
            over: false,
        };
        let result = visit(meta, &mut limited);
        if limited.over {
            return Err(Refusal::new(
                "too-large",
                format!("more than {} bytes of content", self.limits.bytes),
            )
            .into());
        }
        result?;
        // Whatever the pass left unread still counts.
        io::copy(&mut limited, &mut io::sink()).map_err(|e| {
            if limited.over {
                Failure::Refused(Refusal::new(
                    "too-large",
                    format!("more than {} bytes of content", self.limits.bytes),
                ))
            } else {
                Failure::Refused(Refusal::new("corrupt-archive", e.to_string()))
            }
        })?;
        let bytes = limited.read;
        self.bytes += bytes;
        let spent = match compressed {
            Compressed::Measured(read) => read().saturating_sub(before),
            Compressed::Known(n) => n,
        }
        .max(1);
        if bytes >= self.limits.ratio_floor && bytes > spent.saturating_mul(self.limits.ratio) {
            return Err(Refusal::new(
                "compression-ratio",
                format!(
                    "{} expands {}:1 (at most {}:1)",
                    printable(&meta.path),
                    bytes / spent,
                    self.limits.ratio
                ),
            )
            .into());
        }
        Ok(())
    }
}

fn walk_tar<R: Read>(
    opened: &Opened,
    reader: R,
    state: &mut Walk<'_>,
    visit: &mut Visit<'_>,
) -> Result<(), Failure> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive.entries().map_err(|e| opened.error(e))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| opened.error(e))?;
        let header = entry.header();
        let kind = match header.entry_type() {
            tar::EntryType::Regular | tar::EntryType::Continuous => Kind::File,
            tar::EntryType::Directory => Kind::Dir,
            tar::EntryType::Symlink | tar::EntryType::Link => {
                let target = entry
                    .link_name_bytes()
                    .map(|b| String::from_utf8(b.into_owned()))
                    .transpose()
                    .map_err(|_| Refusal::new("invalid-path", "a link target is not UTF-8"))?
                    .unwrap_or_default();
                if header.entry_type() == tar::EntryType::Symlink {
                    Kind::Symlink(target)
                } else {
                    Kind::Hardlink(target)
                }
            }
            tar::EntryType::Char | tar::EntryType::Block | tar::EntryType::Fifo => {
                let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
                return Err(Refusal::new("device-file", printable(&name)).into());
            }
            // Metadata the reader already applied (long names, extended headers).
            tar::EntryType::XGlobalHeader
            | tar::EntryType::XHeader
            | tar::EntryType::GNULongName
            | tar::EntryType::GNULongLink => continue,
            other => {
                let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
                return Err(Refusal::new(
                    "unsupported-entry",
                    format!("{} ({other:?})", printable(&name)),
                )
                .into());
            }
        };
        state.count()?;
        let raw = String::from_utf8(entry.path_bytes().into_owned())
            .map_err(|_| Refusal::new("invalid-path", "an entry name is not UTF-8"))?;
        let mode = header.mode().unwrap_or(0o644);
        let mtime = header.mtime().unwrap_or(0);
        let Some(path) = clean(&raw)? else {
            continue;
        };
        let meta = Meta {
            path,
            kind,
            executable: mode & 0o111 != 0,
            mtime,
        };
        let read = || opened.compressed();
        state.content(&meta, &mut entry, visit, Compressed::Measured(&read))?;
    }
    Ok(())
}

fn walk_zip(
    opened: &Opened,
    raw: &Path,
    state: &mut Walk<'_>,
    visit: &mut Visit<'_>,
) -> Result<(), Failure> {
    let source = opened.source(raw)?;
    let mut zip = zip::ZipArchive::new(source).map_err(|e| opened.error(e))?;
    if zip.len() as u64 > state.limits.entries {
        return Err(Refusal::new(
            "too-many-entries",
            format!("more than {} entries", state.limits.entries),
        )
        .into());
    }
    for i in 0..zip.len() {
        let mut file = zip.by_index(i).map_err(|e| match e {
            zip::result::ZipError::UnsupportedArchive(what) => {
                Failure::Refused(Refusal::new("unsupported-entry", what.to_string()))
            }
            other => opened.error(other),
        })?;
        state.count()?;
        // zip 9 decodes the name (UTF-8, else CP437) and reports a name it cannot decode.
        let raw = file
            .name()
            .map_err(|_| Refusal::new("invalid-path", "an entry name does not decode"))?
            .into_owned();
        let mode = zip_mode(file.external_attributes(), file.unix_mode());
        let declared = file.compressed_size();
        let kind = if file.is_dir() || unix_kind(mode) == S_IFDIR {
            Kind::Dir
        } else if unix_kind(mode) == S_IFLNK {
            let mut target = String::new();
            (&mut file)
                .take(LINK_MAX)
                .read_to_string(&mut target)
                .map_err(|_| Refusal::new("invalid-path", "a link target is not UTF-8"))?;
            Kind::Symlink(target)
        } else if unix_kind(mode) == 0 || unix_kind(mode) == S_IFREG {
            Kind::File
        } else {
            return Err(Refusal::new("device-file", printable(&raw)).into());
        };
        let Some(path) = clean(&raw)? else {
            continue;
        };
        let meta = Meta {
            path,
            kind,
            executable: mode & 0o111 != 0,
            mtime: zip_mtime(file.last_modified()),
        };
        // A zip entry's compressed size is known: the ratio is exact.
        state.content(&meta, &mut file, visit, Compressed::Known(declared))?;
    }
    Ok(())
}

/// What the check pass learnt: every entry kept, in order, with its content size, and the folder
/// to strip.
#[derive(Debug, Default)]
struct Plan {
    sizes: Vec<u64>,
    strip: Option<String>,
}

fn is_junk(path: &str) -> bool {
    path == MACOS_JUNK || path.starts_with("__MACOSX/")
}

/// Pass 1.
fn check(raw: &Path, format: Format, limits: &Limits) -> Result<Plan, Failure> {
    let mut seen: BTreeMap<String, Kind> = BTreeMap::new();
    let mut links: BTreeSet<String> = BTreeSet::new();
    let mut plan = Plan::default();
    let mut files = 0u64;
    walk(raw, format, limits, &mut |meta, content| {
        let mut size = 0u64;
        if is_junk(&meta.path) {
            plan.sizes.push(0);
            return Ok(());
        }
        match &meta.kind {
            Kind::File => {
                size = io::copy(content, &mut io::sink()).map_err(|e| {
                    Failure::Refused(Refusal::new("corrupt-archive", e.to_string()))
                })?;
                files += 1;
            }
            Kind::Dir => {}
            Kind::Symlink(target) => {
                if resolve(&meta.path, target).is_none() {
                    return Err(Refusal::new(
                        "escaping-symlink",
                        format!("{} -> {}", printable(&meta.path), printable(target)),
                    )
                    .into());
                }
                links.insert(meta.path.clone());
            }
            Kind::Hardlink(target) => {
                let target_path = clean(target).ok().flatten();
                let inside = target_path
                    .as_ref()
                    .is_some_and(|t| seen.get(t) == Some(&Kind::File));
                if !inside {
                    return Err(Refusal::new(
                        "escaping-hardlink",
                        format!(
                            "{} -> {} (a link must name a file earlier in the archive)",
                            printable(&meta.path),
                            printable(target)
                        ),
                    )
                    .into());
                }
            }
        }
        match seen.get(&meta.path) {
            Some(Kind::Dir) if meta.kind == Kind::Dir => {}
            Some(_) => {
                return Err(Refusal::new("duplicate-entry", printable(&meta.path)).into());
            }
            None => {
                seen.insert(meta.path.clone(), meta.kind.clone());
            }
        }
        plan.sizes.push(size);
        Ok(())
    })?;
    if files == 0 {
        return Err(Refusal::new("empty-archive", "the archive holds no file").into());
    }
    // No entry may be written through a symlink the archive itself made.
    for path in seen.keys() {
        let mut ancestor = path.as_str();
        while let Some((parent, _)) = ancestor.rsplit_once('/') {
            if links.contains(parent) {
                return Err(Refusal::new(
                    "path-through-symlink",
                    format!(
                        "{} is under the link {}",
                        printable(path),
                        printable(parent)
                    ),
                )
                .into());
            }
            ancestor = parent;
        }
    }
    plan.strip = strip_of(&seen);
    if let Some(top) = &plan.strip {
        // A link keeps its target text: once the folder is stripped it must still land inside.
        for (path, kind) in &seen {
            if let Kind::Symlink(target) = kind {
                let moved = stripped(path, Some(top)).unwrap_or(path);
                if resolve(moved, target).is_none() {
                    return Err(Refusal::new(
                        "escaping-symlink",
                        format!(
                            "{} -> {} leaves the top folder {} that is removed",
                            printable(path),
                            printable(target),
                            printable(top)
                        ),
                    )
                    .into());
                }
            }
        }
    }
    Ok(plan)
}

/// The single top-level folder every entry is under, if there is one.
fn strip_of(seen: &BTreeMap<String, Kind>) -> Option<String> {
    let mut tops = seen.keys().map(|p| p.split('/').next().unwrap_or(p));
    let first = tops.next()?;
    if !tops.all(|t| t == first) {
        return None;
    }
    let inside = seen.keys().any(|p| p.len() > first.len());
    let is_folder = seen.get(first).is_none_or(|k| *k == Kind::Dir);
    (inside && is_folder).then(|| first.to_owned())
}

/// `path` with the stripped folder removed (`None`: the folder itself).
fn stripped<'a>(path: &'a str, strip: Option<&str>) -> Option<&'a str> {
    match strip {
        None => Some(path),
        Some(top) if path == top => None,
        Some(top) => path.strip_prefix(top).and_then(|r| r.strip_prefix('/')),
    }
}

/// Normalises `raw` into `out` (a `.tar.zst`), refusing what decision 26 refuses.
///
/// # Errors
/// [`Failure::Refused`] with the reason; [`Failure::Io`] when the local disk failed.
pub(crate) fn normalise(raw: &Path, out: &Path, limits: &Limits) -> Result<Normalised, Failure> {
    let mut head = [0u8; 512];
    let n = {
        let mut f = File::open(raw).map_err(Failure::Io)?;
        read_up_to(&mut f, &mut head).map_err(Failure::Io)?
    };
    let format = Format::sniff(&head[..n]).ok_or_else(|| {
        Refusal::new(
            "unsupported-format",
            "not a .zip, .tar, .tar.gz or .tar.zst archive",
        )
    })?;
    let plan = check(raw, format, limits)?;
    write(raw, out, format, limits, plan)
}

fn read_up_to(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// Pass 2: the tar is built on a thread of its own and streamed into the compressor (whose
/// reads and writes never fail: `ruzstd` panics on an I/O error).
fn write(
    raw: &Path,
    out: &Path,
    format: Format,
    limits: &Limits,
    plan: Plan,
) -> Result<Normalised, Failure> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(16);
    let abort = Arc::new(AtomicBool::new(false));
    let strip = plan.strip.clone();
    let tar_thread = {
        let raw: PathBuf = raw.to_owned();
        let limits = *limits;
        let abort = abort.clone();
        std::thread::spawn(move || {
            let result = build_tar(&raw, format, &limits, &plan, ChannelWriter::new(tx));
            if result.is_err() {
                abort.store(true, Ordering::Relaxed);
            }
            result
        })
    };
    let file = File::create(out).map_err(Failure::Io)?;
    let mut drain = Drain {
        inner: BufWriter::with_capacity(256 * 1024, file),
        hash: Sha256::new(),
        bytes: 0,
        error: None,
        abort: abort.clone(),
    };
    let reader = ChannelReader {
        rx,
        chunk: Vec::new(),
        pos: 0,
        abort,
    };
    let compressed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ruzstd::encoding::compress(
            reader,
            &mut drain,
            ruzstd::encoding::CompressionLevel::Fastest,
        );
    }));
    let built = tar_thread
        .join()
        .map_err(|_| Failure::Io(io::Error::other("the archive writer stopped")))?;
    let (entries, content_bytes) = built?;
    if compressed.is_err() {
        return Err(Failure::Io(io::Error::other("the compressor stopped")));
    }
    if let Some(e) = drain.error.take() {
        return Err(Failure::Io(e));
    }
    drain.inner.flush().map_err(Failure::Io)?;
    drain.inner.get_ref().sync_all().map_err(Failure::Io)?;
    Ok(Normalised {
        format,
        sha256: hex::encode(drain.hash.finalize()),
        size_bytes: drain.bytes,
        entries,
        content_bytes,
        stripped: strip,
    })
}

/// Writes the normalised tar: `(entries, content bytes)`.
fn build_tar(
    raw: &Path,
    format: Format,
    limits: &Limits,
    plan: &Plan,
    writer: ChannelWriter,
) -> Result<(u64, u64), Failure> {
    let mut builder = tar::Builder::new(writer);
    builder.mode(tar::HeaderMode::Deterministic);
    let mut index = 0usize;
    let mut entries = 0u64;
    let mut bytes = 0u64;
    let strip = plan.strip.as_deref();
    walk(raw, format, limits, &mut |meta, content| {
        let size = plan.sizes.get(index).copied().unwrap_or(0);
        index += 1;
        if is_junk(&meta.path) {
            return Ok(());
        }
        let Some(path) = stripped(&meta.path, strip) else {
            return Ok(());
        };
        let mut header = tar::Header::new_gnu();
        header.set_mtime(meta.mtime);
        header.set_uid(0);
        header.set_gid(0);
        let io_err = |e: io::Error| {
            if e.kind() == io::ErrorKind::BrokenPipe {
                Failure::Io(e)
            } else {
                Failure::Refused(Refusal::new("corrupt-archive", e.to_string()))
            }
        };
        match &meta.kind {
            Kind::Dir => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(0o755);
                header.set_size(0);
                builder
                    .append_data(&mut header, format!("{path}/"), io::empty())
                    .map_err(io_err)?;
            }
            Kind::File => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(if meta.executable { 0o755 } else { 0o644 });
                header.set_size(size);
                builder
                    .append_data(&mut header, path, content.take(size))
                    .map_err(io_err)?;
                bytes += size;
            }
            Kind::Symlink(target) => {
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(0o777);
                header.set_size(0);
                builder
                    .append_link(&mut header, path, target.replace('\\', "/"))
                    .map_err(io_err)?;
            }
            Kind::Hardlink(target) => {
                let target = clean(target).ok().flatten().unwrap_or_default();
                let target = stripped(&target, strip).unwrap_or_default().to_owned();
                header.set_entry_type(tar::EntryType::Link);
                header.set_mode(if meta.executable { 0o755 } else { 0o644 });
                header.set_size(0);
                builder
                    .append_link(&mut header, path, target)
                    .map_err(io_err)?;
            }
        }
        entries += 1;
        Ok(())
    })?;
    builder
        .into_inner()
        .map_err(Failure::Io)?
        .flush()
        .map_err(Failure::Io)?;
    Ok((entries, bytes))
}

/// Chunks between the tar thread and the compressor.
const CHUNK: usize = 64 * 1024;

/// The tar thread's end: a gone receiver is `BrokenPipe`.
struct ChannelWriter {
    tx: SyncSender<Vec<u8>>,
    buf: Vec<u8>,
}

impl ChannelWriter {
    fn new(tx: SyncSender<Vec<u8>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(CHUNK),
        }
    }

    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK));
        self.tx
            .send(chunk)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the compressor stopped"))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= CHUNK {
            self.send()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send()
    }
}

/// The compressor's source: never an error; a closed channel or an abort ends the stream.
struct ChannelReader {
    rx: Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    pos: usize,
    abort: Arc<AtomicBool>,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.abort.load(Ordering::Relaxed) {
                return Ok(0);
            }
            if self.pos < self.chunk.len() {
                let n = out.len().min(self.chunk.len() - self.pos);
                out[..n].copy_from_slice(&self.chunk[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            match self.rx.recv() {
                Ok(chunk) => {
                    self.chunk = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
    }
}

/// The compressor's drain: hashes and counts; the first error is kept and raises the abort flag,
/// later writes are swallowed so the encoder finishes without panicking.
struct Drain<W: Write> {
    inner: W,
    hash: Sha256,
    bytes: u64,
    error: Option<io::Error>,
    abort: Arc<AtomicBool>,
}

impl<W: Write> Write for Drain<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.error.is_none() {
            match self.inner.write_all(data) {
                Ok(()) => {
                    self.hash.update(data);
                    self.bytes += data.len() as u64;
                }
                Err(e) => {
                    self.error = Some(e);
                    self.abort.store(true, Ordering::Relaxed);
                }
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::path::{Path, PathBuf};

    use super::{Failure, Format, Limits, normalise};

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("one-archive-{}", ulid::Ulid::new()));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A tar entry written as is (names unchecked, so hostile ones can be made).
    enum E<'a> {
        File(&'a str, &'a [u8]),
        Exec(&'a str, &'a [u8]),
        Dir(&'a str),
        Symlink(&'a str, &'a str),
        Hardlink(&'a str, &'a str),
        Char(&'a str),
        Fifo(&'a str),
    }

    fn raw_header(name: &str, kind: tar::EntryType, size: u64, mode: u32) -> tar::Header {
        let mut h = tar::Header::new_ustar();
        let bytes = h.as_mut_bytes();
        bytes[..100].fill(0);
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        h.set_entry_type(kind);
        h.set_size(size);
        h.set_mode(mode);
        h.set_mtime(1_700_000_000);
        h
    }

    fn tar_bytes(entries: &[E<'_>]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for e in entries {
            let (name, kind, data, mode, link): (&str, tar::EntryType, &[u8], u32, Option<&str>) =
                match e {
                    E::File(n, d) => (n, tar::EntryType::Regular, d, 0o644, None),
                    E::Exec(n, d) => (n, tar::EntryType::Regular, d, 0o755, None),
                    E::Dir(n) => (n, tar::EntryType::Directory, b"", 0o755, None),
                    E::Symlink(n, t) => (n, tar::EntryType::Symlink, b"", 0o777, Some(t)),
                    E::Hardlink(n, t) => (n, tar::EntryType::Link, b"", 0o644, Some(t)),
                    E::Char(n) => (n, tar::EntryType::Char, b"", 0o644, None),
                    E::Fifo(n) => (n, tar::EntryType::Fifo, b"", 0o644, None),
                };
            let mut h = raw_header(name, kind, data.len() as u64, mode);
            if let Some(t) = link {
                let bytes = h.as_mut_bytes();
                bytes[157..257].fill(0);
                bytes[157..157 + t.len()].copy_from_slice(t.as_bytes());
            }
            h.set_cksum();
            b.append(&h, data).unwrap();
        }
        b.into_inner().unwrap()
    }

    fn gz(bytes: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(bytes).unwrap();
        e.finish().unwrap()
    }

    fn zst(bytes: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(bytes, ruzstd::encoding::CompressionLevel::Fastest)
    }

    fn zip_bytes(entries: &[(&str, &[u8], Option<u32>)]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data, mode) in entries {
            let mut o = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            if let Some(m) = mode {
                o = o.unix_permissions(*m & 0o7777);
            }
            if name.ends_with('/') {
                w.add_directory(*name, o).unwrap();
            } else if mode.is_some_and(|m| m & 0o170_000 == 0o120_000) {
                w.add_symlink(*name, std::str::from_utf8(data).unwrap(), o)
                    .unwrap();
            } else {
                w.start_file(*name, o).unwrap();
                w.write_all(data).unwrap();
            }
        }
        w.finish().unwrap().into_inner()
    }

    fn run(dir: &Dir, bytes: &[u8], limits: &Limits) -> Result<super::Normalised, String> {
        let raw = dir.path(&format!("raw-{}", ulid::Ulid::new()));
        std::fs::write(&raw, bytes).unwrap();
        let out = dir.path(&format!("out-{}.tar.zst", ulid::Ulid::new()));
        normalise(&raw, &out, limits).map_err(|f| match f {
            Failure::Refused(r) => r.reason.to_owned(),
            Failure::Io(e) => panic!("I/O: {e}"),
        })
    }

    fn refused(bytes: &[u8]) -> String {
        let dir = Dir::new();
        run(&dir, bytes, &Limits::SPEC).expect_err("refused")
    }

    /// The normalised archive's entries: `(path, kind, mode, content or link target)`.
    fn listing(out: &Path) -> Vec<(String, char, u32, String)> {
        let file = std::fs::File::open(out).unwrap();
        let decoder = ruzstd::decoding::StreamingDecoder::new(file).unwrap();
        let mut archive = tar::Archive::new(decoder);
        let mut v = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
            let h = entry.header().clone();
            let kind = match h.entry_type() {
                tar::EntryType::Directory => 'd',
                tar::EntryType::Symlink => 'l',
                tar::EntryType::Link => 'h',
                _ => 'f',
            };
            let mut body = String::new();
            if kind == 'f' {
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                body = String::from_utf8_lossy(&bytes).into_owned();
            } else if let Some(t) = entry.link_name_bytes() {
                body = String::from_utf8(t.into_owned()).unwrap();
            }
            assert_eq!(h.uid().unwrap(), 0);
            v.push((path, kind, h.mode().unwrap(), body));
        }
        v
    }

    fn accepted(bytes: &[u8]) -> (super::Normalised, Vec<(String, char, u32, String)>) {
        let dir = Dir::new();
        let raw = dir.path("raw");
        std::fs::write(&raw, bytes).unwrap();
        let out = dir.path("out.tar.zst");
        let n = match normalise(&raw, &out, &Limits::SPEC) {
            Ok(n) => n,
            Err(Failure::Refused(r)) => panic!("refused: {r}"),
            Err(Failure::Io(e)) => panic!("I/O: {e}"),
        };
        let listed = listing(&out);
        assert_eq!(std::fs::metadata(&out).unwrap().len(), n.size_bytes);
        (n, listed)
    }

    fn project() -> Vec<u8> {
        tar_bytes(&[
            E::Dir("app/"),
            E::File("app/Dockerfile", b"FROM scratch\n"),
            E::Dir("app/src/"),
            E::File("app/src/main.rs", b"fn main() {}\n"),
            E::Exec("app/run.sh", b"#!/bin/sh\n"),
            E::Symlink("app/src/lib.rs", "main.rs"),
            E::Hardlink("app/copy.sh", "app/run.sh"),
        ])
    }

    /// A-H08-9: the control. A well-formed archive with one root folder is accepted, stripped
    /// and normalised (owners cleared, modes 0644/0755, links kept inside).
    #[test]
    fn a_well_formed_archive_is_accepted_and_its_root_folder_stripped() {
        for (format, bytes) in [
            (Format::Tar, project()),
            (Format::TarGz, gz(&project())),
            (Format::TarZst, zst(&project())),
        ] {
            let (n, listed) = accepted(&bytes);
            assert_eq!(n.format, format);
            assert_eq!(n.stripped.as_deref(), Some("app"));
            assert_eq!(n.entries, 6, "{listed:?}");
            assert_eq!(
                listed,
                [
                    ("Dockerfile".into(), 'f', 0o644, "FROM scratch\n".into()),
                    ("src/".into(), 'd', 0o755, String::new()),
                    ("src/main.rs".into(), 'f', 0o644, "fn main() {}\n".into()),
                    ("run.sh".into(), 'f', 0o755, "#!/bin/sh\n".into()),
                    ("src/lib.rs".into(), 'l', 0o777, "main.rs".into()),
                    // A hard link keeps its own header's mode (the file is the target's).
                    ("copy.sh".into(), 'h', 0o644, "run.sh".into()),
                ]
            );
            assert_eq!(n.sha256.len(), 64);
        }
        // The same archive normalises to the same bytes.
        assert_eq!(accepted(&project()).0.sha256, accepted(&project()).0.sha256);
    }

    #[test]
    fn archives_without_one_root_folder_keep_their_paths() {
        let bytes = tar_bytes(&[E::File("Dockerfile", b"FROM x\n"), E::File("src/a.rs", b"")]);
        let (n, listed) = accepted(&bytes);
        assert_eq!(n.stripped, None);
        assert_eq!(listed[0].0, "Dockerfile");
        // A lone file at the top is not a folder to strip.
        let (n, _) = accepted(&tar_bytes(&[E::File("only.txt", b"x")]));
        assert_eq!(n.stripped, None);
    }

    /// A-H08-9: the malicious-archive set, each refused with a named reason.
    #[test]
    fn the_malicious_archive_set_is_refused_by_name() {
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("path-traversal", tar_bytes(&[E::File("../evil.sh", b"x")])),
            (
                "path-traversal",
                tar_bytes(&[E::File("app/../../evil", b"x")]),
            ),
            ("absolute-path", tar_bytes(&[E::File("/etc/passwd", b"x")])),
            (
                "absolute-path",
                tar_bytes(&[E::File("C:\\Windows\\x", b"x")]),
            ),
            (
                "escaping-symlink",
                tar_bytes(&[E::File("a", b"x"), E::Symlink("link", "../../etc/passwd")]),
            ),
            (
                "escaping-symlink",
                tar_bytes(&[E::File("a", b"x"), E::Symlink("link", "/etc/passwd")]),
            ),
            (
                "escaping-hardlink",
                tar_bytes(&[E::File("a", b"x"), E::Hardlink("h", "../../etc/shadow")]),
            ),
            (
                "escaping-hardlink",
                tar_bytes(&[E::File("a", b"x"), E::Hardlink("h", "not-in-archive")]),
            ),
            (
                "path-through-symlink",
                tar_bytes(&[
                    E::Dir("real/"),
                    E::Symlink("ln", "real"),
                    E::File("ln/x", b"x"),
                ]),
            ),
            (
                "device-file",
                tar_bytes(&[E::File("a", b"x"), E::Char("dev/null")]),
            ),
            (
                "device-file",
                tar_bytes(&[E::File("a", b"x"), E::Fifo("pipe")]),
            ),
            (
                "duplicate-entry",
                tar_bytes(&[E::File("a", b"x"), E::File("a", b"y")]),
            ),
            ("empty-archive", tar_bytes(&[E::Dir("empty/")])),
            (
                "unsupported-format",
                b"just some text, not an archive".to_vec(),
            ),
            ("corrupt-archive", {
                let mut g = gz(&project());
                let n = g.len();
                g.truncate(n / 2);
                g
            }),
        ];
        for (reason, bytes) in cases {
            assert_eq!(refused(&bytes), reason);
        }
    }

    /// A-H08-9: an entry expanding 1000:1 (2 MiB of zeros) is refused in every format; a
    /// compressible but ordinary file is the control.
    #[test]
    fn an_entry_with_a_compression_ratio_above_100_is_refused() {
        let zeros = vec![0u8; 2 << 20];
        let bomb = tar_bytes(&[E::File("z.bin", &zeros)]);
        assert_eq!(refused(&gz(&bomb)), "compression-ratio");
        assert_eq!(refused(&zst(&bomb)), "compression-ratio");
        assert_eq!(
            refused(&zip_bytes(&[("z.bin", &zeros, None)])),
            "compression-ratio"
        );
        // A plain tar is not compressed: nothing to expand.
        accepted(&bomb);
        // Large entries that do not compress are the control, in every format.
        let mut random = vec![0u8; 3 << 20];
        let mut x: u32 = 0x9e37_79b9;
        for b in &mut random {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *b = x.to_le_bytes()[0];
        }
        accepted(&zip_bytes(&[("noise.bin", &random, None)]));
        accepted(&gz(&tar_bytes(&[E::File("noise.bin", &random)])));
        accepted(&zst(&tar_bytes(&[E::File("noise.bin", &random)])));
        // Ordinary text compresses well below the limit.
        let words = [
            "fn ", "let ", "match ", "self", "value", "(", ")", "{\n", "}\n", "=> ", "Ok", "Err",
            "return ", "String", "&mut ", "; ",
        ];
        let mut text = Vec::with_capacity(3 << 20);
        while text.len() < (2 << 20) + 4096 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            text.extend_from_slice(words[(x % 16) as usize].as_bytes());
        }
        accepted(&gz(&tar_bytes(&[E::File("src.rs", &text)])));
    }

    /// A-H08-9: 100,001 entries are refused; the limit itself is the control.
    #[test]
    fn more_than_100000_entries_are_refused() {
        let mut b = tar::Builder::new(Vec::new());
        let mut add = |name: &str| {
            let mut h = tar::Header::new_gnu();
            h.set_size(0);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            b.append_data(&mut h, name, std::io::empty()).unwrap();
        };
        for i in 0..100_000 {
            add(&format!("f/{i}"));
        }
        let mut b2 = tar::Builder::new(Vec::new());
        std::mem::swap(&mut b, &mut b2);
        let at_limit = gz(&b2.into_inner().unwrap());
        let (n, _) = accepted(&at_limit);
        assert_eq!(n.entries, 100_000);
        // One more.
        let mut raw = flate2::read::GzDecoder::new(at_limit.as_slice());
        let mut plain = Vec::new();
        raw.read_to_end(&mut plain).unwrap();
        plain.truncate(plain.len() - 1024);
        let mut more = tar::Builder::new(plain);
        let mut h = tar::Header::new_gnu();
        h.set_size(0);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        more.append_data(&mut h, "f/100000", std::io::empty())
            .unwrap();
        assert_eq!(
            refused(&gz(&more.into_inner().unwrap())),
            "too-many-entries"
        );
    }

    /// A-H08-9: content over the limit is refused, counted as read (here with the limit scaled
    /// down: 2 GiB + 1 byte works the same way, only slower).
    #[test]
    fn content_over_the_size_limit_is_refused() {
        let limits = Limits {
            bytes: 1000,
            ..Limits::SPEC
        };
        let dir = Dir::new();
        let ok = tar_bytes(&[E::File("a", &[7; 600]), E::File("b", &[7; 400])]);
        assert!(run(&dir, &ok, &limits).is_ok(), "exactly the limit");
        let over = tar_bytes(&[E::File("a", &[7; 600]), E::File("b", &[7; 401])]);
        assert_eq!(run(&dir, &over, &limits).unwrap_err(), "too-large");
        assert_eq!(
            run(&dir, &zip_bytes(&[("a", &[7; 1001], None)]), &limits).unwrap_err(),
            "too-large"
        );
    }

    #[test]
    fn zips_are_read_with_their_modes_links_and_windows_separators() {
        let bytes = zip_bytes(&[
            ("site/", b"", None),
            ("site/index.html", b"<h1>hi</h1>", Some(0o100_644)),
            ("site/bin\\start", b"#!/bin/sh", Some(0o100_755)),
            ("site/current", b"index.html", Some(0o120_777)),
            ("__MACOSX/site/._index.html", b"junk", None),
        ]);
        let (n, listed) = accepted(&bytes);
        assert_eq!(n.format, Format::Zip);
        assert_eq!(n.stripped.as_deref(), Some("site"));
        assert_eq!(
            listed,
            [
                ("index.html".into(), 'f', 0o644, "<h1>hi</h1>".into()),
                ("bin/start".into(), 'f', 0o755, "#!/bin/sh".into()),
                ("current".into(), 'l', 0o777, "index.html".into()),
            ]
        );
        assert_eq!(
            refused(&zip_bytes(&[
                ("a", b"x", None),
                ("up", b"../../x", Some(0o120_777))
            ])),
            "escaping-symlink"
        );
        assert_eq!(
            refused(&zip_bytes(&[("a", b"x", None), ("../x", b"x", None)])),
            "path-traversal"
        );
        assert_eq!(refused(&zip_bytes(&[])), "empty-archive");
    }

    /// DOS entries with their Unix mode in the high bits, as the zip crate writes them on Windows:
    /// the mode, and so the executable bit and the link, still count (zip 9 alone would drop them).
    #[test]
    fn zips_made_on_windows_keep_their_modes_and_links() {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let dos = zip::write::SimpleFileOptions::default().system(zip::System::Dos);
        w.start_file("start", dos.unix_permissions(0o755)).unwrap();
        w.write_all(b"#!/bin/sh").unwrap();
        w.start_file("current", dos.external_attributes(0o120_777 << 16))
            .unwrap();
        w.write_all(b"start").unwrap();
        let bytes = w.finish().unwrap().into_inner();
        let (_, listed) = accepted(&bytes);
        assert_eq!(
            listed,
            [
                ("start".into(), 'f', 0o755, "#!/bin/sh".into()),
                ("current".into(), 'l', 0o777, "start".into()),
            ]
        );
    }

    #[test]
    fn a_link_that_only_stays_inside_through_the_stripped_folder_is_refused() {
        let bytes = tar_bytes(&[E::File("app/a", b"x"), E::Symlink("app/ln", "../app/a")]);
        assert_eq!(refused(&bytes), "escaping-symlink");
    }
}
