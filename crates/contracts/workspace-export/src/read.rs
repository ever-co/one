//! Reading an export: [`verify`] (Ever One's full check, PS §7.6 E3), [`reencrypt`] (the hand-over:
//! age → age without touching the plaintext's layers) and [`unpack`] (a fresh instance's restore).

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use serde::{Deserialize, Serialize};

use crate::io::{FirstFailure, HashReader, HashWriter, Layer, Tally};
use crate::{
    Check, DOCKER_DATA, Figures, MAX_ENTRIES, MAX_WINDOW_BYTES, Manifest, ROOTS, Root, VerifyError,
    parse_identity, parse_recipient,
};

/// An entry handler's failure: an I/O error of the stream (attributed to the layer that caused it)
/// or a refusal of its own.
enum EntryError {
    Stream(io::Error),
    Refused(VerifyError),
}

/// The error of a layer, attributed to the deepest layer that failed first. The tar reader's own
/// messages can name the entry they stopped at; a file name of the workspace has no place in an error
/// that is sent and recorded, so those get a fixed text.
fn attribute(first: &FirstFailure, fallback: Check, error: &impl std::fmt::Display) -> VerifyError {
    match (first.get(), fallback) {
        (None, Check::Tar) => VerifyError::new(
            Check::Tar,
            "the tar does not read (a damaged header, or an entry cut short)",
        ),
        (first, fallback) => VerifyError::new(first.unwrap_or(fallback), error.to_string()),
    }
}

/// The longest GNU long name or link target an export may carry (the packer writes paths, never
/// more): a hostile export cannot make the reader buffer more.
const MAX_LONG_NAME: u64 = 64 * 1024;

/// Decompressed bytes may be at most this many times the ciphertext read so far, plus
/// [`EXPANSION_FLOOR`]: a small hostile export cannot make the reader produce gigabytes of zeros.
const MAX_EXPANSION: u64 = 64;

/// The decompressed bytes always allowed, whatever the ratio (1 GiB; 4 MiB in this crate's tests, so
/// the control stays fast).
const EXPANSION_FLOOR: u64 = if cfg!(test) { 4 << 20 } else { 1 << 30 };

/// Fails the stream once it expands beyond the cap (attributed to the zstd layer).
struct Expansion<R: Read> {
    inner: R,
    ciphertext: Tally,
    out: u64,
}

impl<R: Read> Read for Expansion<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.out += n as u64;
        let cap =
            EXPANSION_FLOOR.saturating_add(self.ciphertext.bytes().saturating_mul(MAX_EXPANSION));
        if self.out > cap {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the export expands more than {MAX_EXPANSION}x its ciphertext"),
            ));
        }
        Ok(n)
    }
}

/// A path from tar bytes (non-UTF-8 names are accepted only where the platform has byte paths).
#[cfg_attr(
    unix,
    allow(
        clippy::unnecessary_wraps,
        reason = "only platforms without byte paths can fail"
    )
)]
fn bytes_to_path(bytes: &[u8]) -> Result<PathBuf, VerifyError> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes)
            .map(PathBuf::from)
            .map_err(|_| VerifyError::new(Check::Path, "an entry name is not UTF-8"))
    }
}

/// The body of a GNU long-name or long-link entry: at most [`MAX_LONG_NAME`] bytes, NUL-trimmed.
fn long_name(entry: &mut dyn Read, size: u64) -> Result<Vec<u8>, EntryError> {
    if size > MAX_LONG_NAME {
        return Err(EntryError::Refused(VerifyError::new(
            Check::Tar,
            format!("a long name of {size} bytes (the limit is {MAX_LONG_NAME})"),
        )));
    }
    let mut body = Vec::new();
    entry
        .take(MAX_LONG_NAME)
        .read_to_end(&mut body)
        .map_err(EntryError::Stream)?;
    while body.last() == Some(&0) {
        body.pop();
    }
    Ok(body)
}

/// How much of an archive is read at most; a reader that only counts has no limit.
#[derive(Default)]
struct Limits {
    entries: Option<u64>,
    files: Option<u64>,
    bytes: Option<u64>,
}

impl Limits {
    /// Checked before an entry's body is read, so nothing beyond a limit is ever written.
    fn check(&self, entries: u64, files: u64, bytes: u64) -> Result<(), VerifyError> {
        let over = |limit: Option<u64>, n: u64| limit.filter(|max| n > *max);
        if let Some(max) = over(self.entries, entries) {
            return Err(VerifyError::new(
                Check::Tar,
                format!("more than {max} entries"),
            ));
        }
        if let Some(max) = over(self.files, files) {
            return Err(VerifyError::new(
                Check::FileCount,
                format!("more regular files than the manifest's {max}"),
            ));
        }
        if let Some(max) = over(self.bytes, bytes) {
            return Err(VerifyError::new(
                Check::Bytes,
                format!("more bytes than the manifest's {max}"),
            ));
        }
        Ok(())
    }
}

/// One archive entry as the handlers see it.
struct Item<'a> {
    header: &'a tar::Header,
    path: &'a Path,
    link: Option<&'a Path>,
}

/// Decrypts, decompresses and reads the whole tar, calling `on_entry` for every regular file,
/// directory and symbolic link with its header, its checked path, its link target and the entry's
/// reader (a regular file's handler must read it to the end and answer the bytes read). Entries are
/// read **raw**: GNU long names and link targets are parsed here with a size limit, and every other
/// type (PAX extensions, sparse files, hard links, devices, FIFOs — none of which the packer writes)
/// is refused before its body is read. Checks every layer to its end: the age payload's final chunk,
/// the zstd frame with nothing after it (and a bounded expansion), the tar's end-of-archive marker
/// with only zero padding after it; and the `workspace` root must be there (a machine whose `/srv`
/// did not mount exports nothing, and an empty export must not open the gate).
#[allow(
    clippy::too_many_lines,
    reason = "every layer read to its end, in order, in one place"
)]
fn read_archive<R: Read>(
    input: R,
    identity: &age::x25519::Identity,
    allowed: &[&str],
    limits: &Limits,
    mut on_entry: impl FnMut(&Item<'_>, &mut dyn Read) -> Result<u64, EntryError>,
) -> Result<Figures, VerifyError> {
    let ciphertext = Tally::default();
    let first: FirstFailure = Rc::default();
    let decryptor = age::Decryptor::new(HashReader::new(input, ciphertext.clone()))
        .map_err(|e| VerifyError::new(Check::Decrypt, e.to_string()))?;
    let plain = decryptor
        .decrypt(std::iter::once(identity as &dyn age::Identity))
        .map_err(|e| VerifyError::new(Check::Decrypt, e.to_string()))?;
    let plain = Layer::new(plain, Check::Decrypt, first.clone());
    let zstd =
        ruzstd::decoding::StreamingDecoder::new_with_max_window_size(plain, MAX_WINDOW_BYTES)
            .map_err(|e| attribute(&first, Check::Decompress, &e))?;
    let tar_tally = Tally::default();
    let tar_in = HashReader::new(
        Layer::new(
            Expansion {
                inner: zstd,
                ciphertext: ciphertext.clone(),
                out: 0,
            },
            Check::Decompress,
            first.clone(),
        ),
        tar_tally.clone(),
    );
    let mut archive = tar::Archive::new(tar_in);
    let (mut file_count, mut bytes, mut entries) = (0u64, 0u64, 0u64);
    let mut roots = std::collections::BTreeSet::new();
    let (mut long_path, mut long_link): (Option<Vec<u8>>, Option<Vec<u8>>) = (None, None);
    for entry in archive
        .entries()
        .map_err(|e| attribute(&first, Check::Tar, &e))?
        .raw(true)
    {
        let mut entry = entry.map_err(|e| attribute(&first, Check::Tar, &e))?;
        let header = entry.header().clone();
        let kind = header.entry_type();
        let size = header
            .entry_size()
            .map_err(|e| attribute(&first, Check::Tar, &e))?;
        let refused = |e: EntryError| match e {
            EntryError::Stream(e) => attribute(&first, Check::Tar, &e),
            EntryError::Refused(e) => e,
        };
        if kind.is_gnu_longname() {
            long_path = Some(long_name(&mut entry, size).map_err(refused)?);
            continue;
        }
        if kind.is_gnu_longlink() {
            long_link = Some(long_name(&mut entry, size).map_err(refused)?);
            continue;
        }
        if !matches!(
            kind,
            tar::EntryType::Regular
                | tar::EntryType::Continuous
                | tar::EntryType::Directory
                | tar::EntryType::Symlink
        ) {
            return Err(VerifyError::new(
                Check::Tar,
                format!("an entry of a type the format does not use ({kind:?})"),
            ));
        }
        let is_file = matches!(kind, tar::EntryType::Regular | tar::EntryType::Continuous);
        entries += 1;
        limits.check(
            entries,
            file_count + u64::from(is_file),
            bytes.saturating_add(if is_file { size } else { 0 }),
        )?;
        let path = match long_path.take() {
            Some(bytes) => bytes_to_path(&bytes)?,
            None => bytes_to_path(&header.path_bytes())?,
        };
        let link = match (long_link.take(), header.link_name_bytes()) {
            (Some(bytes), _) => Some(bytes_to_path(&bytes)?),
            (None, Some(bytes)) => Some(bytes_to_path(&bytes)?),
            (None, None) => None,
        };
        checked_path(&path, allowed)?;
        if let Some(Component::Normal(r)) = path.components().next() {
            roots.insert(r.to_string_lossy().into_owned());
        }
        let item = Item {
            header: &header,
            path: &path,
            link: link.as_deref(),
        };
        let read = on_entry(&item, &mut entry).map_err(refused)?;
        if is_file {
            if read != size {
                return Err(VerifyError::new(
                    Check::Tar,
                    format!("a file holds {read} of the {size} bytes its header says"),
                ));
            }
            file_count += 1;
            bytes += read;
        }
    }
    if long_path.is_some() || long_link.is_some() {
        return Err(VerifyError::new(
            Check::Tar,
            "a long name with no entry after it",
        ));
    }
    // After the end-of-archive block the tar reader stopped at: only zeros, and at least the second
    // block (an archive that simply ends has no marker).
    let mut rest = archive.into_inner();
    let mut buf = vec![0u8; 64 * 1024];
    let mut padding = 0u64;
    loop {
        let n = rest
            .read(&mut buf)
            .map_err(|e| attribute(&first, Check::Tar, &e))?;
        if n == 0 {
            break;
        }
        if buf[..n].iter().any(|b| *b != 0) {
            return Err(VerifyError::new(
                Check::TrailingData,
                "data after the tar's end-of-archive marker",
            ));
        }
        padding += n as u64;
    }
    if padding < 512 {
        return Err(VerifyError::new(
            Check::Tar,
            "the tar has no end-of-archive marker (truncated)",
        ));
    }
    // The zstd frame ended; the decrypted payload must end with it.
    let mut plain = rest.inner.inner.inner.into_inner();
    let n = plain
        .read(&mut buf)
        .map_err(|e| attribute(&first, Check::Decrypt, &e))?;
    if n > 0 {
        return Err(VerifyError::new(
            Check::TrailingData,
            "data after the compressed stream",
        ));
    }
    // The first allowed root must be there: an export's `workspace`, a backup's `meta`.
    let required = allowed.first().copied().unwrap_or("workspace");
    if !roots.contains(required) {
        return Err(VerifyError::new(
            Check::MissingRoot,
            if required == "workspace" {
                "the export has no `workspace` root (did /srv mount?)".to_owned()
            } else {
                format!("the archive has no `{required}` root")
            },
        ));
    }
    let (sha256_tar, _) = tar_tally.finish();
    let (sha256_ciphertext, ciphertext_bytes) = ciphertext.finish();
    Ok(Figures {
        file_count,
        bytes,
        sha256_tar,
        sha256_ciphertext,
        ciphertext_bytes,
    })
}

/// A relative path of normal components whose first one is one of `roots`.
fn checked_path(path: &Path, roots: &[&str]) -> Result<(), VerifyError> {
    let mut components = path.components();
    let root_ok =
        matches!(components.next(), Some(Component::Normal(r)) if roots.iter().any(|n| r == *n));
    if !root_ok || !components.all(|c| matches!(c, Component::Normal(_))) {
        return Err(VerifyError::new(
            Check::Path,
            "an entry is outside the export roots (absolute, `..`, or another root)",
        ));
    }
    Ok(())
}

/// Compares Ever One's own figures with the producer's manifest.
fn compare(figures: &Figures, expected: &Manifest) -> Result<(), VerifyError> {
    if !expected.sha256_ciphertext.is_empty()
        && !expected
            .sha256_ciphertext
            .eq_ignore_ascii_case(&figures.sha256_ciphertext)
    {
        return Err(VerifyError::new(
            Check::Sha256Ciphertext,
            "the ciphertext's SHA-256 differs from the manifest's",
        ));
    }
    if figures.file_count != expected.file_count {
        return Err(VerifyError::new(
            Check::FileCount,
            format!(
                "{} regular files, the manifest says {}",
                figures.file_count, expected.file_count
            ),
        ));
    }
    if figures.bytes != expected.bytes {
        return Err(VerifyError::new(
            Check::Bytes,
            format!(
                "{} bytes, the manifest says {}",
                figures.bytes, expected.bytes
            ),
        ));
    }
    if !expected
        .sha256_tar
        .eq_ignore_ascii_case(&figures.sha256_tar)
    {
        return Err(VerifyError::new(
            Check::Sha256Tar,
            "the tar's SHA-256 differs from the manifest's",
        ));
    }
    Ok(())
}

/// **The full verification** (PS §7.6 E3): decrypts the whole object with the instance's archive
/// identity, decompresses it and reads it as a tar to its end, counts the regular files and their
/// bytes, hashes the ciphertext and the tar, and compares everything with `expected`. Nothing the
/// producer computed is trusted.
///
/// # Errors
/// [`VerifyError`] with the first [`Check`] that failed.
pub fn verify<R: Read>(
    input: R,
    identity: &str,
    expected: &Manifest,
) -> Result<Figures, VerifyError> {
    verify_in(input, identity, expected, &ROOTS)
}

/// [`verify`] for an archive of other roots (a backup's `meta`, `dump`, `volume`; spec 036 /
/// H15 decision 15): every entry's first component is one of `roots`, and the first of `roots`
/// must hold an entry (as an export's `workspace` must); the rest as [`verify`].
///
/// # Errors
/// [`VerifyError`] with the first [`Check`] that failed.
pub fn verify_in<R: Read>(
    input: R,
    identity: &str,
    expected: &Manifest,
    roots: &[&str],
) -> Result<Figures, VerifyError> {
    let identity = parse_identity(identity)?;
    let figures = read_archive(input, &identity, roots, &Limits::default(), |_, entry| {
        io::copy(entry, &mut io::sink()).map_err(EntryError::Stream)
    })?;
    compare(&figures, expected)?;
    Ok(figures)
}

/// The hand-over (PS §7.8 D3): decrypts the age layer with `identity` and encrypts the same payload
/// to `recipient`, chunk by chunk — the zstd and tar layers pass through untouched and the plaintext
/// exists only in memory. Answers `out` with the SHA-256 and size of what it wrote. The source must
/// already be verified: this checks only its age layer.
///
/// # Errors
/// [`Check::Identity`] / [`Check::Decrypt`] for the source, [`Check::Output`] for `recipient` or `out`.
pub fn reencrypt<R: Read, W: Write>(
    input: R,
    identity: &str,
    recipient: &str,
    out: W,
) -> Result<(W, String, u64), VerifyError> {
    let identity = parse_identity(identity)?;
    let recipient = parse_recipient(recipient).map_err(|e| VerifyError::new(Check::Output, e))?;
    let mut plain = age::Decryptor::new(input)
        .and_then(|d| d.decrypt(std::iter::once(&identity as &dyn age::Identity)))
        .map_err(|e| VerifyError::new(Check::Decrypt, e.to_string()))?;
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .map_err(|e| VerifyError::new(Check::Output, e.to_string()))?;
    let mut sealed = encryptor
        .wrap_output(HashWriter::new(out))
        .map_err(|e| VerifyError::new(Check::Output, e.to_string()))?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = plain
            .read(&mut buf)
            .map_err(|e| VerifyError::new(Check::Decrypt, e.to_string()))?;
        if n == 0 {
            break;
        }
        sealed
            .write_all(&buf[..n])
            .map_err(|e| VerifyError::new(Check::Output, e.to_string()))?;
    }
    let (out, sha256, bytes) = sealed
        .finish()
        .map_err(|e| VerifyError::new(Check::Output, e.to_string()))?
        .finish();
    Ok((out, sha256, bytes))
}

/// The staging directory of a restore, inside each root: this and 16 lowercase hex digits. Only such
/// a name is ever removed, so a directory of the customer's own that merely looks alike is safe.
const STAGE: &str = ".restore-";

/// Where a restore with `overwrite` keeps what a root held: this and the restore's 16 hex digits.
const ASIDE: &str = ".before-restore-";

/// Whether `name` is a restore's staging directory (see [`discard_staging`]).
#[must_use]
pub fn is_stage(name: &std::ffi::OsStr) -> bool {
    hex_suffix(name, STAGE)
}

fn hex_suffix(name: &std::ffi::OsStr, prefix: &str) -> bool {
    name.to_str()
        .and_then(|n| n.strip_prefix(prefix))
        .is_some_and(|hex| {
            hex.len() == 16
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

/// Whether a directory holds anything but a restore's own hidden directories. A directory that does
/// not exist holds nothing; one that cannot be listed is an error, never "empty".
fn holds_files(path: &Path) -> io::Result<bool> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let name = entry?.file_name();
        if !is_stage(&name) && !hex_suffix(&name, ASIDE) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The checks [`unpack`] makes before it reads anything: every root is an export root, and (unless
/// `overwrite`) none already holds files. A caller can make them before it fetches the export.
///
/// # Errors
/// [`Check::Path`], [`Check::TargetNotEmpty`], [`Check::Output`] for a root that cannot be listed.
pub fn check_targets(roots: &[Root], overwrite: bool) -> Result<(), VerifyError> {
    for root in roots {
        if !ROOTS.contains(&root.name.as_str()) {
            return Err(VerifyError::new(
                Check::Path,
                format!("`{}` is not an export root", root.name),
            ));
        }
        if !overwrite && holds_files(&root.path).map_err(|e| output(&e))? {
            return Err(not_empty(&root.name));
        }
    }
    Ok(())
}

fn not_empty(root: &str) -> VerifyError {
    VerifyError::new(
        Check::TargetNotEmpty,
        format!("the `{root}` root already holds files"),
    )
}

/// Removes what a restore that was cut off (a kill, a power loss) left in the roots' staging
/// directories: plaintext of a copy that was never complete. Answers how many it removed. What was
/// already moved into place, and what an `overwrite` set aside, stays. [`unpack`] calls it first;
/// call it after an interrupted restore that is not tried again. Never while a restore runs.
///
/// # Errors
/// A root that cannot be listed, or a staging directory that cannot be removed (it is tried for
/// every root first).
pub fn discard_staging(roots: &[Root]) -> io::Result<u64> {
    let mut removed = 0;
    let mut failed = None;
    for root in roots {
        let entries = match fs::read_dir(&root.path) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                failed = Some(e);
                continue;
            }
        };
        for entry in entries {
            let gone = entry.and_then(|entry| {
                // `file_type` does not follow a link, and `remove_dir_all` removes links, not what
                // they point to.
                if !is_stage(&entry.file_name()) || !entry.file_type()?.is_dir() {
                    return Ok(0);
                }
                fs::remove_dir_all(entry.path()).map(|()| 1)
            });
            match gone {
                Ok(n) => removed += n,
                Err(e) => failed = Some(e),
            }
        }
    }
    failed.map_or(Ok(removed), Err)
}

/// Refuses a path whose existing parts under `base` include a symbolic link (an archive could
/// otherwise write through a link it planted).
fn no_links_below(base: &Path, rel: &Path) -> Result<(), VerifyError> {
    let mut at = base.to_path_buf();
    for component in rel.components() {
        at.push(component);
        if fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(VerifyError::new(
                Check::Path,
                "an entry would be written through a symbolic link",
            ));
        }
    }
    Ok(())
}

/// Whether a link at `rel` (below its root) to `target` stays inside the restored roots, read from
/// the text alone: a relative target may climb only at its start and not above its own root, an
/// absolute one names a path below one of `bases`, and neither has a `..` further on. Every link
/// that is created keeps to this, so following several of them never leaves the roots either.
pub(crate) fn link_stays(rel: &Path, target: &Path, bases: &[&Path]) -> bool {
    let plain = |p: &Path| p.components().all(|c| matches!(c, Component::Normal(_)));
    if matches!(
        target.components().next(),
        Some(Component::RootDir | Component::Prefix(_))
    ) {
        return bases
            .iter()
            .any(|base| target.strip_prefix(base).is_ok_and(plain));
    }
    let mut above = rel.components().count().saturating_sub(1);
    let mut down = false;
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if !down && above > 0 => above -= 1,
            Component::Normal(_) => down = true,
            _ => return false,
        }
    }
    !target.as_os_str().is_empty()
}

fn output(e: &io::Error) -> VerifyError {
    VerifyError::new(Check::Output, e.to_string())
}

/// What a restore did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restored {
    /// What was read: the whole export, a root that was not asked for included.
    pub figures: Figures,
    /// Symbolic links that were not created: their target is outside the restored roots, or the
    /// platform has none.
    pub links_left_out: u64,
}

/// One restore target: the root's directory, whether this restore created it, and its staging
/// directory **inside** it (so the final moves never cross a filesystem or a mount point: on a
/// machine `/home/agent` is a bind mount of `/srv/state/home-agent`).
pub(crate) struct Target {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) created: bool,
    pub(crate) stage: PathBuf,
}

/// The targets of a running restore. Dropping it (a failure, a panic) removes the staging
/// directories and the roots this restore created, so no plaintext of a bad export stays behind.
pub(crate) struct Staging {
    pub(crate) targets: Vec<Target>,
}

impl Staging {
    fn new(roots: &[Root], nonce: &str) -> io::Result<Self> {
        let mut staging = Self {
            targets: Vec::with_capacity(roots.len()),
        };
        for root in roots {
            let created = !root.path.exists();
            fs::create_dir_all(&root.path)?;
            let stage = root.path.join(format!("{STAGE}{nonce}"));
            staging.targets.push(Target {
                name: root.name.clone(),
                path: root.path.clone(),
                created,
                stage: stage.clone(),
            });
            private_dir(&stage)?;
        }
        Ok(staging)
    }

    /// Removes the staging directories and the empty roots this restore created.
    fn discard(&mut self) -> io::Result<()> {
        let mut failed = Ok(());
        for t in self.targets.drain(..) {
            match fs::remove_dir_all(&t.stage) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => failed = Err(e),
                _ => {}
            }
            if t.created {
                let _ = fs::remove_dir(&t.path);
            }
        }
        failed
    }

    /// The restore is in place: the empty staging directories go, the roots stay.
    fn finish(mut self) {
        for t in &mut self.targets {
            t.created = false;
        }
    }

    /// `error`, after the staging directories are gone; says so when they are not.
    fn abandon(mut self, mut error: VerifyError) -> VerifyError {
        if let Err(e) = self.discard() {
            error.detail = format!(
                "{}; a staging directory could not be removed ({e}): the next restore removes it",
                error.detail
            );
        }
        error
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = self.discard();
    }
}

/// **Restore** (spec 019 decision 16): decrypts, verifies (against `expected` when given) and
/// unpacks the export into `roots`. Each root is written to a staging directory inside it, and its
/// entries are moved into place only after the whole export verified; a move that fails is undone
/// with every move before it. So a bad export, a full disk or a cut stream leaves the targets as they
/// were, and no plaintext behind. What an earlier restore that was killed left in a staging
/// directory is removed first.
///
/// A root that already holds files is refused unless `overwrite`, which first moves the old entries
/// into `<root>/.before-restore-<nonce>/` (kept, never deleted), except Docker's data of the agent's
/// home ([`DOCKER_DATA`]), which stays where Docker runs on it; the check is made again right before
/// the moves. Writing stops as soon as the export holds more files, more bytes or more entries than
/// `expected` and [`MAX_ENTRIES`] allow. A symbolic link whose target is outside `roots` is not
/// created, only counted: an export may hold some in good faith (a virtual environment links to the
/// system's interpreter).
///
/// # Errors
/// [`VerifyError`]: any check of [`verify`], [`Check::TargetNotEmpty`], [`Check::Path`],
/// [`Check::Output`].
pub fn unpack<R: Read>(
    input: R,
    identity: &str,
    expected: Option<&Manifest>,
    roots: &[Root],
    overwrite: bool,
) -> Result<Restored, VerifyError> {
    let identity = parse_identity(identity)?;
    check_targets(roots, overwrite)?;
    discard_staging(roots).map_err(|e| {
        VerifyError::new(
            Check::Output,
            format!("an earlier restore's staging directory could not be removed: {e}"),
        )
    })?;
    let nonce = nonce();
    let staging = Staging::new(roots, &nonce).map_err(|e| output(&e))?;
    let limits = Limits {
        entries: Some(MAX_ENTRIES),
        files: expected.map(|m| m.file_count),
        bytes: expected.map(|m| m.bytes),
    };
    let bases: Vec<&Path> = roots.iter().map(|r| r.path.as_path()).collect();
    let mut links_left_out = 0;
    let read = read_archive(input, &identity, &ROOTS, &limits, |item, entry| {
        let mut components = item.path.components();
        let Some(Component::Normal(root)) = components.next() else {
            return Ok(0);
        };
        let Some(t) = staging.targets.iter().find(|t| root == t.name.as_str()) else {
            // A root the caller did not ask for: read past it.
            return io::copy(entry, &mut io::sink()).map_err(EntryError::Stream);
        };
        let rel: PathBuf = components.collect();
        if rel.as_os_str().is_empty() {
            return Ok(0);
        }
        write_entry(&t.stage, &rel, item, &bases, entry, &mut links_left_out)
    });
    let done = read
        .and_then(|figures| match expected {
            Some(expected) => compare(&figures, expected).map(|()| figures),
            None => Ok(figures),
        })
        .and_then(|figures| commit(&staging.targets, &nonce, overwrite).map(|()| figures));
    match done {
        Ok(figures) => {
            staging.finish();
            Ok(Restored {
                figures,
                links_left_out,
            })
        }
        Err(e) => Err(staging.abandon(e)),
    }
}

/// Moves every staged entry into its root (with `overwrite`, the root's old entries aside first, and
/// Docker's data back to its place last). When a move fails, every move made before it is undone.
pub(crate) fn commit(targets: &[Target], nonce: &str, overwrite: bool) -> Result<(), VerifyError> {
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut asides = Vec::new();
    let outcome = place(targets, nonce, overwrite, &mut moved, &mut asides);
    let Err(mut error) = outcome else {
        return Ok(());
    };
    let mut stuck = 0;
    for (from, to) in moved.iter().rev() {
        stuck += u32::from(fs::rename(to, from).is_err());
    }
    for aside in asides.iter().rev() {
        // Empty again unless a move could not be undone.
        let _ = fs::remove_dir(aside);
    }
    if stuck > 0 {
        error.detail = format!(
            "{}; {stuck} moves could not be undone: the old entries are in `{ASIDE}{nonce}`",
            error.detail
        );
    }
    Err(error)
}

/// The target whose Docker data ([`DOCKER_DATA`]) stays where it is, with room for it in the staged
/// tree: rootless Docker of the agent's home runs on it, and no export holds it. `None` when there is
/// none, or when the export has something else in its place: the data then stays with the old entries.
fn docker_home(targets: &[Target]) -> Result<Option<&Target>, VerifyError> {
    let data = Path::new(DOCKER_DATA);
    let Some(t) = targets.iter().find(|t| t.name == "home-agent") else {
        return Ok(None);
    };
    let there = fs::symlink_metadata(t.path.join(data)).is_ok_and(|m| m.is_dir());
    let staged = t.stage.join(data);
    if !there
        || no_links_below(&t.path, data).is_err()
        || no_links_below(&t.stage, data).is_err()
        || fs::symlink_metadata(&staged).is_ok()
    {
        return Ok(None);
    }
    match staged.parent().map_or(Ok(()), fs::create_dir_all) {
        Ok(()) => Ok(Some(t)),
        // A file where a directory has to be.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(output(&e)),
    }
}

fn place(
    targets: &[Target],
    nonce: &str,
    overwrite: bool,
    moved: &mut Vec<(PathBuf, PathBuf)>,
    asides: &mut Vec<PathBuf>,
) -> Result<(), VerifyError> {
    let list = |dir: &Path| -> Result<Vec<fs::DirEntry>, VerifyError> {
        fs::read_dir(dir)
            .and_then(Iterator::collect)
            .map_err(|e| output(&e))
    };
    let mut rename = |from: PathBuf, to: PathBuf| {
        fs::rename(&from, &to).map_err(|e| output(&e))?;
        moved.push((from, to));
        Ok(())
    };
    let docker = if overwrite {
        docker_home(targets)?
    } else {
        None
    };
    for t in targets {
        if overwrite {
            let stage = t.stage.file_name();
            let old: Vec<_> = list(&t.path)?
                .into_iter()
                .filter(|e| Some(e.file_name().as_os_str()) != stage)
                .collect();
            if !old.is_empty() {
                let aside = t.path.join(format!("{ASIDE}{nonce}"));
                private_dir(&aside).map_err(|e| output(&e))?;
                asides.push(aside.clone());
                for e in old {
                    rename(e.path(), aside.join(e.file_name()))?;
                }
            }
        } else if holds_files(&t.path).map_err(|e| output(&e))? {
            // Something wrote here while the export was read: a rename would replace its files.
            return Err(not_empty(&t.name));
        }
        for e in list(&t.stage)? {
            let to = t.path.join(e.file_name());
            match fs::symlink_metadata(&to) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(output(&e)),
                Ok(_) => return Err(not_empty(&t.name)),
            }
            rename(e.path(), to)?;
        }
    }
    // The last move of all: nothing can fail after it, so an undo never touches Docker's data while it
    // is below an entry that goes back to the staging directory, which is then removed.
    if let Some(t) = docker {
        let aside = t.path.join(format!("{ASIDE}{nonce}"));
        rename(aside.join(DOCKER_DATA), t.path.join(DOCKER_DATA))?;
    }
    Ok(())
}

/// 16 hex digits that no other restore of this machine uses: the process, a counter and the time.
fn nonce() -> String {
    use sha2::Digest as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static RESTORES: AtomicU64 = AtomicU64::new(0);
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut hash = sha2::Sha256::new();
    hash.update(std::process::id().to_le_bytes());
    hash.update(RESTORES.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    hash.update(time.to_le_bytes());
    hex::encode(&hash.finalize()[..8])
}

fn write_entry(
    stage: &Path,
    rel: &Path,
    item: &Item<'_>,
    bases: &[&Path],
    entry: &mut dyn Read,
    links_left_out: &mut u64,
) -> Result<u64, EntryError> {
    let output = |e: io::Error| EntryError::Refused(VerifyError::new(Check::Output, e.to_string()));
    no_links_below(stage, rel).map_err(EntryError::Refused)?;
    let dest = stage.join(rel);
    match item.header.entry_type() {
        tar::EntryType::Directory => {
            fs::create_dir_all(&dest).map_err(output)?;
            set_dir_mode(&dest, item.header);
            Ok(0)
        }
        tar::EntryType::Regular | tar::EntryType::Continuous => {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(output)?;
            }
            let mut file = private_file(&dest).map_err(output)?;
            let mut buf = vec![0u8; 64 * 1024];
            let mut total = 0u64;
            loop {
                let n = entry.read(&mut buf).map_err(EntryError::Stream)?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n]).map_err(output)?;
                total += n as u64;
            }
            set_mode(&file, item.header);
            Ok(total)
        }
        tar::EntryType::Symlink => {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(output)?;
            }
            let created = match item.link {
                Some(target) if link_stays(rel, target, bases) => {
                    make_link(target, &dest).map_err(output)?
                }
                _ => false,
            };
            *links_left_out += u64::from(!created);
            Ok(0)
        }
        // Every other type was refused by the reader.
        _ => Err(EntryError::Refused(VerifyError::new(
            Check::Tar,
            "an entry of a type the format does not use",
        ))),
    }
}

/// A new directory only its owner can enter.
#[cfg(unix)]
fn private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

/// A new file, private until its own mode is set.
#[cfg(unix)]
fn private_file(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn private_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// The permission bits the export recorded, never set-uid, set-gid or sticky.
#[cfg(unix)]
fn set_mode(file: &fs::File, header: &tar::Header) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Ok(mode) = header.mode() {
        let _ = file.set_permissions(fs::Permissions::from_mode(mode & 0o777));
    }
}

#[cfg(not(unix))]
fn set_mode(_: &fs::File, _: &tar::Header) {}

/// A directory's recorded permission bits (a private one stays private); its owner can always enter
/// and write it, or the entries below could neither be restored nor cleaned up.
#[cfg(unix)]
fn set_dir_mode(dir: &Path, header: &tar::Header) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Ok(mode) = header.mode() {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode((mode & 0o777) | 0o700));
    }
}

#[cfg(not(unix))]
fn set_dir_mode(_: &Path, _: &tar::Header) {}

/// Creates a symbolic link; `false` where the platform has none.
#[cfg(unix)]
fn make_link(target: &Path, dest: &Path) -> io::Result<bool> {
    std::os::unix::fs::symlink(target, dest).map(|()| true)
}

/// Symbolic links are not restored on this platform (they need a privilege on Windows).
#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "the same signature as the unix version"
)]
fn make_link(_: &Path, _: &Path) -> io::Result<bool> {
    Ok(false)
}
