//! [`pack`]: the export roots → tar → zstd → age, in one pass. The tar is built on its own thread
//! and handed to the compressor through a bounded channel, so nothing but a few chunks is ever in
//! memory, and nothing touches the disk but the source files.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::sync_channel;

use crate::io::{AbortOnError, ChannelReader, ChannelWriter, HashWriter};
use crate::{
    CARGO_REGISTRY, DOCKER_DATA, EXCLUDED_DIRS, FORMAT, MAX_ENTRIES, MAX_LOG_BYTES, Manifest,
    PackError, ROOTS, Root, is_stage, parse_recipient,
};

/// What the tar thread counted.
#[derive(Debug, Default)]
pub(crate) struct TarFigures {
    pub(crate) file_count: u64,
    pub(crate) bytes: u64,
    pub(crate) skipped: u64,
    pub(crate) sha256_tar: String,
    pub(crate) git_heads: BTreeMap<String, String>,
    /// Entries written by [`walk`], and how many at most (`None`: no limit).
    entries: u64,
    max_entries: Option<u64>,
}

impl TarFigures {
    /// Counts one entry about to be written.
    fn entry(&mut self) -> io::Result<()> {
        self.entries += 1;
        match self.max_entries {
            Some(max) if self.entries > max => Err(io::Error::other(format!(
                "the workspace has more than {max} files and directories"
            ))),
            _ => Ok(()),
        }
    }
}

/// Packs `roots` (in [`ROOTS`] order; a missing directory is left out) for `recipient` into `out`,
/// and answers the manifest with `out` back. Excluded: the [`EXCLUDED_DIRS`] [`CARGO_REGISTRY`]
/// and [`DOCKER_DATA`] at any depth, `*.log` files over [`MAX_LOG_BYTES`], and what an interrupted
/// restore left in a root's staging directory ([`is_stage`]: a partial copy, never the customer's own
/// work); sockets, FIFOs and devices are counted in `skipped`. A file that shrinks while it is read
/// fails the pack, and so does a tree of more than [`MAX_ENTRIES`].
///
/// # Errors
/// [`PackError`]: a bad recipient or root, an unreadable tree, a failing `out` (the bytes written so
/// far are not a valid export and must be discarded).
pub fn pack<W: Write>(roots: &[Root], recipient: &str, out: W) -> Result<(Manifest, W), PackError> {
    for root in roots {
        if !ROOTS.contains(&root.name.as_str()) {
            return Err(PackError::Root(root.name.clone()));
        }
    }
    let mut ordered: Vec<&Root> = roots.iter().collect();
    ordered.sort_by_key(|r| ROOTS.iter().position(|n| *n == r.name));
    let recipient = parse_recipient(recipient).map_err(PackError::Recipient)?;
    let abort = Arc::new(AtomicBool::new(false));
    let (tx, rx) = sync_channel::<Vec<u8>>(32);
    let reader = ChannelReader::new(rx, abort.clone());
    std::thread::scope(|scope| {
        let tar = scope.spawn(move || build_tar(&ordered, ChannelWriter::new(tx)));
        let encryptor =
            age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
                .map_err(|e| PackError::Recipient(e.to_string()))?;
        let stream = encryptor
            .wrap_output(HashWriter::new(out))
            .map_err(PackError::Output)?;
        let mut drain = AbortOnError::new(stream, abort);
        ruzstd::encoding::compress(
            reader,
            &mut drain,
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let tar = tar
            .join()
            .map_err(|_| PackError::Source(io::Error::other("the tar thread panicked")))?;
        if let Some(error) = drain.error {
            return Err(PackError::Output(error));
        }
        let tar = tar.map_err(PackError::Source)?;
        let (out, sha256_ciphertext, _) = drain.inner.finish().map_err(PackError::Output)?.finish();
        Ok((
            Manifest {
                file_count: tar.file_count,
                bytes: tar.bytes,
                sha256_tar: tar.sha256_tar,
                sha256_ciphertext,
                git_heads: tar.git_heads,
                skipped: tar.skipped,
                format: FORMAT.to_owned(),
            },
            out,
        ))
    })
}

fn build_tar(roots: &[&Root], sink: ChannelWriter) -> io::Result<TarFigures> {
    let mut builder = tar::Builder::new(HashWriter::new(sink));
    builder.follow_symlinks(false);
    builder.mode(tar::HeaderMode::Complete);
    let mut figures = TarFigures {
        max_entries: Some(MAX_ENTRIES),
        ..TarFigures::default()
    };
    for root in roots {
        match fs::symlink_metadata(&root.path) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "export root `{}` is not a directory",
                    root.name
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
        let name = PathBuf::from(&root.name);
        figures.entry()?;
        builder.append_dir(&name, &root.path)?;
        walk(&mut builder, &root.path, &name, &mut figures)?;
    }
    let (mut sink, sha256_tar, _) = builder.into_inner()?.finish();
    sink.flush()?;
    figures.sha256_tar = sha256_tar;
    Ok(figures)
}

/// Whether a directory named `name` (inside `parent`, a tar path) is left out. Docker's data root and
/// a restore's leftovers are left out of the export roots only, not out of a backup's volumes.
fn excluded_dir(name: &OsStr, parent: &Path) -> bool {
    let child = parent.join(name);
    EXCLUDED_DIRS.iter().any(|d| name == OsStr::new(d))
        || child.ends_with(CARGO_REGISTRY)
        || ROOTS.iter().any(|root| {
            (parent.starts_with(root) && child.ends_with(DOCKER_DATA))
                || (parent == Path::new(root) && is_stage(name))
        })
}

fn big_log(name: &OsStr, len: u64) -> bool {
    len > MAX_LOG_BYTES
        && name
            .to_str()
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".log"))
}

/// A tar path with `/` separators (the manifest's keys).
fn slash(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn walk<W: Write>(
    builder: &mut tar::Builder<W>,
    dir: &Path,
    name: &Path,
    figures: &mut TarFigures,
) -> io::Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    if let Some(head) = git_head(dir) {
        figures.git_heads.insert(slash(name), head);
    }
    for entry in entries {
        let path = entry.path();
        let file_name = entry.file_name();
        let child = name.join(&file_name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            // Gone between the listing and now: nothing to export.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let kind = meta.file_type();
        if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            header.set_mtime(mtime(&meta));
            figures.entry()?;
            builder.append_link(&mut header, &child, &target)?;
        } else if kind.is_dir() {
            if excluded_dir(&file_name, name) {
                continue;
            }
            figures.entry()?;
            builder.append_dir(&child, &path)?;
            walk(builder, &path, &child, figures)?;
        } else if kind.is_file() {
            if big_log(&file_name, meta.len()) {
                continue;
            }
            let file = match fs::File::open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let meta = file.metadata()?;
            let len = meta.len();
            let mut header = tar::Header::new_gnu();
            header.set_metadata_in_mode(&meta, tar::HeaderMode::Complete);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(len);
            figures.entry()?;
            builder.append_data(
                &mut header,
                &child,
                Exact {
                    inner: file,
                    left: len,
                    path: &path,
                },
            )?;
            figures.file_count += 1;
            figures.bytes += len;
        } else {
            figures.skipped += 1;
        }
    }
    Ok(())
}

fn mtime(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Reads exactly `left` bytes: a file that shrinks while it is archived fails the pack (the header
/// already promised its size).
struct Exact<'p, R: Read> {
    inner: R,
    left: u64,
    path: &'p Path,
}

impl<R: Read> Read for Exact<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let want = usize::try_from(self.left)
            .unwrap_or(usize::MAX)
            .min(out.len());
        let n = self.inner.read(&mut out[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("{} changed while it was exported", self.path.display()),
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// The `HEAD` of the repository at `dir`, if it is one (`.git` a directory): a detached hash, or the
/// branch's loose or packed ref. Informational only.
fn git_head(dir: &Path) -> Option<String> {
    let git = dir.join(".git");
    if !fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let head = fs::read_to_string(git.join("HEAD")).ok()?;
    let head = head.trim();
    let Some(reference) = head.strip_prefix("ref:").map(str::trim) else {
        return is_hash(head).then(|| head.to_owned());
    };
    if !reference.starts_with("refs/") || reference.split('/').any(|p| p == ".." || p.is_empty()) {
        return None;
    }
    if let Ok(loose) = fs::read_to_string(git.join(reference))
        && is_hash(loose.trim())
    {
        return Some(loose.trim().to_owned());
    }
    let packed = fs::read_to_string(git.join("packed-refs")).ok()?;
    packed.lines().find_map(|line| {
        let (hash, name) = line.split_once(' ')?;
        (name == reference && is_hash(hash)).then(|| hash.to_owned())
    })
}

fn is_hash(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}
