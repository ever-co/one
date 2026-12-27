//! Reading an export: [`verify`] (Ever One's full check, PS §7.6 E3), [`reencrypt`] (the hand-over:
//! age → age without touching the plaintext's layers) and [`unpack`] (a fresh instance's restore).

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use crate::io::{FirstFailure, HashReader, HashWriter, Layer, Tally};
use crate::{
    Check, Figures, MAX_WINDOW_BYTES, Manifest, ROOTS, Root, VerifyError, parse_identity,
    parse_recipient,
};

/// An entry handler's failure: an I/O error of the stream (attributed to the layer that caused it)
/// or a refusal of its own.
enum EntryError {
    Stream(io::Error),
    Refused(VerifyError),
}

/// The error of a layer, attributed to the deepest layer that failed first.
fn attribute(first: &FirstFailure, fallback: Check, error: &impl std::fmt::Display) -> VerifyError {
    VerifyError::new(first.get().unwrap_or(fallback), error.to_string())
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
    let (mut file_count, mut bytes) = (0u64, 0u64);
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
            .map_err(|e| VerifyError::new(Check::Tar, e.to_string()))?;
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
        if matches!(kind, tar::EntryType::Regular | tar::EntryType::Continuous) {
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
    let figures = read_archive(input, &identity, roots, |_, entry| {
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

/// Whether a directory holds anything but a restore's own hidden directories.
fn holds_files(path: &Path) -> bool {
    fs::read_dir(path).is_ok_and(|d| {
        d.filter_map(Result::ok).any(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            !(name.starts_with(".restore-") || name.starts_with(".before-restore-"))
        })
    })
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

fn output(e: &io::Error) -> VerifyError {
    VerifyError::new(Check::Output, e.to_string())
}

/// One restore target: the root's directory, whether this restore created it, and its staging
/// directory **inside** it (so the final moves never cross a filesystem or a mount point: on a
/// machine `/home/agent` is a bind mount of `/srv/state/home-agent`).
struct Target {
    name: String,
    path: PathBuf,
    created: bool,
    stage: PathBuf,
}

/// **Restore** (spec 019 decision 16): decrypts, verifies (against `expected` when given) and
/// unpacks the export into `roots`. Each root is written to a staging directory inside it and its
/// entries are moved into place only after the whole export verified, so a bad export leaves the
/// targets as they were. A root that already holds files is refused unless `overwrite`, which first
/// moves the old entries into `<root>/.before-restore-<nonce>/` (kept, never deleted).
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
) -> Result<Figures, VerifyError> {
    let identity = parse_identity(identity)?;
    for root in roots {
        if !ROOTS.contains(&root.name.as_str()) {
            return Err(VerifyError::new(
                Check::Path,
                format!("`{}` is not an export root", root.name),
            ));
        }
        if !overwrite && holds_files(&root.path) {
            return Err(VerifyError::new(
                Check::TargetNotEmpty,
                format!("{} already holds files", root.path.display()),
            ));
        }
    }
    let nonce = format!("{:x}", std::process::id() ^ time_nonce());
    let mut targets = Vec::with_capacity(roots.len());
    for root in roots {
        let created = !root.path.exists();
        fs::create_dir_all(&root.path).map_err(|e| output(&e))?;
        let stage = root.path.join(format!(".restore-{nonce}"));
        targets.push(Target {
            name: root.name.clone(),
            path: root.path.clone(),
            created,
            stage,
        });
    }
    let result = (|| {
        for t in &targets {
            fs::create_dir_all(&t.stage).map_err(|e| output(&e))?;
        }
        let figures = read_archive(input, &identity, &ROOTS, |item, entry| {
            let mut components = item.path.components();
            let Some(Component::Normal(root)) = components.next() else {
                return Ok(0);
            };
            let Some(t) = targets.iter().find(|t| root == t.name.as_str()) else {
                // A root the caller did not ask for: read past it.
                return io::copy(entry, &mut io::sink()).map_err(EntryError::Stream);
            };
            let rel: PathBuf = components.collect();
            if rel.as_os_str().is_empty() {
                return Ok(0);
            }
            write_entry(&t.stage, &rel, item.header, item.link, entry)
        })?;
        if let Some(expected) = expected {
            compare(&figures, expected)?;
        }
        Ok(figures)
    })();
    let figures = match result {
        Ok(f) => f,
        Err(e) => {
            for t in &targets {
                let _ = fs::remove_dir_all(&t.stage);
                if t.created {
                    let _ = fs::remove_dir(&t.path);
                }
            }
            return Err(e);
        }
    };
    for t in &targets {
        let stage_name = t.stage.file_name().map(std::ffi::OsStr::to_os_string);
        if overwrite {
            let aside = t.path.join(format!(".before-restore-{nonce}"));
            let old: Vec<_> = fs::read_dir(&t.path)
                .map_err(|e| output(&e))?
                .filter_map(Result::ok)
                .filter(|e| Some(e.file_name()) != stage_name)
                .collect();
            if !old.is_empty() {
                fs::create_dir_all(&aside).map_err(|e| output(&e))?;
                for e in old {
                    fs::rename(e.path(), aside.join(e.file_name())).map_err(|e| output(&e))?;
                }
            }
        }
        for e in fs::read_dir(&t.stage)
            .map_err(|e| output(&e))?
            .filter_map(Result::ok)
        {
            fs::rename(e.path(), t.path.join(e.file_name())).map_err(|e| output(&e))?;
        }
        fs::remove_dir(&t.stage).map_err(|e| output(&e))?;
    }
    Ok(figures)
}

fn time_nonce() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| {
            d.subsec_nanos() ^ u32::try_from(d.as_secs() & 0xffff_ffff).unwrap_or(0)
        })
}

fn write_entry(
    stage: &Path,
    rel: &Path,
    header: &tar::Header,
    link: Option<&Path>,
    entry: &mut dyn Read,
) -> Result<u64, EntryError> {
    let refused = EntryError::Refused;
    let output = |e: io::Error| EntryError::Refused(VerifyError::new(Check::Output, e.to_string()));
    no_links_below(stage, rel).map_err(refused)?;
    let dest = stage.join(rel);
    match header.entry_type() {
        tar::EntryType::Directory => {
            fs::create_dir_all(&dest).map_err(output)?;
            Ok(0)
        }
        tar::EntryType::Regular | tar::EntryType::Continuous => {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(output)?;
            }
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dest)
                .map_err(output)?;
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
            set_mode(&file, header);
            Ok(total)
        }
        tar::EntryType::Symlink => {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(output)?;
            }
            if let Some(target) = link {
                make_link(target, &dest).map_err(output)?;
            }
            Ok(0)
        }
        // Every other type was refused by the reader.
        _ => Err(EntryError::Refused(VerifyError::new(
            Check::Tar,
            "an entry of a type the format does not use",
        ))),
    }
}

#[cfg(unix)]
fn set_mode(file: &fs::File, header: &tar::Header) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Ok(mode) = header.mode() {
        let _ = file.set_permissions(fs::Permissions::from_mode(mode & 0o777));
    }
}

#[cfg(not(unix))]
fn set_mode(_: &fs::File, _: &tar::Header) {}

#[cfg(unix)]
fn make_link(target: &Path, dest: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, dest)
}

/// Symbolic links are not restored on this platform (they need a privilege on Windows).
#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "the same signature as the unix version"
)]
fn make_link(_: &Path, _: &Path) -> io::Result<()> {
    Ok(())
}
