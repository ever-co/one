//! The volume archive (spec 034 / H13 decisions 25 and 30): a volume's content as a tar, compressed
//! with zstd and, for an encrypted volume, encrypted with age under the volume's key. An `archive`
//! snapshot is one, kept in the pool's `.snapshots/` where an image cannot be copied by reference
//! (a `dir` volume, a pool without reflinks); moves and clones stream the same format.
//!
//! The tar holds the volume's tree under [`DATA`] (regular files, directories, and symbolic links
//! as links, with their mode, owner and modification time; sockets, FIFOs and devices are left out
//! and counted), sorted so one tree gives one tar, and ends with [`MANIFEST`]: every file's path,
//! size and SHA-256, computed while it was read. The volume's writers may run while it is
//! packed: on Linux [`pack`] reaches each entry through its pinned directory without following
//! it, so a link swapped in meanwhile is stored as a link and nothing outside the volume is read
//! (`Dir`). [`unpack`] hashes each file while it writes it
//! into an empty directory, and refuses the archive unless every file matches the manifest; it
//! never writes outside that directory or through a link.
//!
//! Layers, outermost first: **age v1** for an encrypted volume (every 64 KiB chunk authenticated,
//! so a cut, a reordering or a flipped byte fails), its key wrapped with scrypt from the volume's
//! key → **zstd** (the pure-Rust `ruzstd`, fastest level) → **tar**. The tar is built on its own
//! thread and handed to the compressor through a pipe, so only a few chunks are ever in memory.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use age::secrecy::SecretString;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The tar's directory that holds the volume's tree (the volume's root itself is its entry).
pub const DATA: &str = "data";

/// The tar's last entry: the [`Manifest`].
pub const MANIFEST: &str = "manifest.json";

/// The format of a plain archive.
pub const FORMAT: &str = "tar+zstd/v1";

/// The format of an encrypted one.
pub const FORMAT_ENCRYPTED: &str = "tar+zstd+age/v1";

/// The largest zstd window [`unpack`] accepts (the packer's fastest level uses far less).
pub const MAX_WINDOW_BYTES: u64 = 32 * 1024 * 1024;

/// The largest manifest [`unpack`] reads.
const MAX_MANIFEST_BYTES: u64 = 256 * 1024 * 1024;

/// scrypt's work factor for the archive's file key. The volume's key is 512 random bits (never a
/// person's passphrase), so a costly derivation would add only time.
const WORK_FACTOR: u8 = 10;

/// One regular file of the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSum {
    /// Its path in the tar (`data/…`).
    pub path: String,
    /// Its bytes.
    pub size: u64,
    /// Their SHA-256 (lowercase hex).
    pub sha256: String,
}

/// What an archive holds: the tar's last entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// [`FORMAT`] or [`FORMAT_ENCRYPTED`].
    pub format: String,
    /// The regular files, in tar order.
    pub files: Vec<FileSum>,
    /// Their bytes.
    pub bytes: u64,
    /// Sockets, FIFOs and devices left out.
    pub skipped: u64,
}

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

/// Packs the tree at `dir` into `out`, encrypted under `key` when there is one, and answers the
/// manifest with `out` back. A file that changes size while it is read fails the pack.
///
/// # Errors
/// `dir` is not a directory; an unreadable tree; a failing `out`. The bytes written so far are
/// then not an archive and must be discarded.
pub fn pack<W: Write>(dir: &Path, key: Option<&str>, out: W) -> io::Result<(Manifest, W)> {
    let (root, root_meta) = Dir::root(dir)?;
    let format = if key.is_some() {
        FORMAT_ENCRYPTED
    } else {
        FORMAT
    };
    let mut sink = Sink::new(out, key)?;
    let (reader, writer) = io::pipe()?;
    let stop = AtomicBool::new(false);
    let broken = AtomicBool::new(false);
    let tar = std::thread::scope(|scope| {
        let tar = scope.spawn(|| build(&root, &root_meta, writer, &stop, format));
        // `ruzstd` panics on an I/O error: its source and drain never give it one, and say so
        // through `broken` and the sink instead.
        ruzstd::encoding::compress(
            Quiet {
                inner: reader,
                broken: &broken,
            },
            Guard {
                sink: &mut sink,
                stop: &stop,
            },
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        tar.join()
            .map_err(|_| io::Error::other("the archive's tar thread panicked"))
    })?;
    // The output's own failure first: it is what stopped the tar thread.
    let out = sink.finish()?;
    let manifest = tar?;
    if broken.load(Ordering::Relaxed) {
        return Err(io::Error::other("the archive's pipe broke"));
    }
    Ok((manifest, out))
}

/// Builds the tar of `root` into `out` (the pipe to the compressor), the manifest last.
fn build(
    root: &Dir,
    root_meta: &fs::Metadata,
    out: io::PipeWriter,
    stop: &AtomicBool,
    format: &str,
) -> io::Result<Manifest> {
    let mut builder = tar::Builder::new(out);
    builder.follow_symlinks(false);
    builder.mode(tar::HeaderMode::Complete);
    let mut manifest = Manifest {
        format: format.to_owned(),
        ..Manifest::default()
    };
    let data = Path::new(DATA);
    append_dir(&mut builder, data, root_meta)?;
    walk(&mut builder, root, data, stop, &mut manifest)?;
    let json = serde_json::to_vec(&manifest).map_err(io::Error::other)?;
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(json.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    builder.append_data(&mut header, MANIFEST, json.as_slice())?;
    builder.into_inner()?.flush()?;
    Ok(manifest)
}

/// A tar path with `/` separators (the manifest's paths).
fn slash(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn walk<W: Write>(
    builder: &mut tar::Builder<W>,
    dir: &Dir,
    name: &Path,
    stop: &AtomicBool,
    manifest: &mut Manifest,
) -> io::Result<()> {
    for entry in dir.names()? {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("the archive's output failed"));
        }
        let child = name.join(&entry);
        // Gone between the listing and now: not in the archive.
        let Some(node) = dir.child(&entry)? else {
            continue;
        };
        match node {
            Node::Link(target, meta) => {
                let mut header = tar::Header::new_gnu();
                header.set_metadata_in_mode(&meta, tar::HeaderMode::Complete);
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                builder.append_link(&mut header, &child, &target)?;
            }
            Node::Dir(sub, meta) => {
                append_dir(builder, &child, &meta)?;
                walk(builder, &sub, &child, stop, manifest)?;
            }
            Node::File(file) => {
                let meta = file.metadata()?;
                let len = meta.len();
                let mut header = tar::Header::new_gnu();
                header.set_metadata_in_mode(&meta, tar::HeaderMode::Complete);
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(len);
                let mut reader = Hashed {
                    inner: file,
                    left: len,
                    path: &child,
                    hash: Sha256::new(),
                };
                builder.append_data(&mut header, &child, &mut reader)?;
                manifest.files.push(FileSum {
                    path: slash(&child),
                    size: len,
                    sha256: hex::encode(reader.hash.finalize()),
                });
                manifest.bytes += len;
            }
            Node::Other => manifest.skipped += 1,
        }
    }
    Ok(())
}

/// A directory's entry in the tar, with the directory's mode, owner and time.
fn append_dir<W: Write>(
    builder: &mut tar::Builder<W>,
    name: &Path,
    meta: &fs::Metadata,
) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_metadata_in_mode(meta, tar::HeaderMode::Complete);
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    builder.append_data(&mut header, name, io::empty())
}

/// One entry of the tree being packed, reached without following it.
enum Node {
    /// A directory, pinned as [`Dir`].
    Dir(Dir, fs::Metadata),
    /// A regular file, open for reading.
    File(fs::File),
    /// A symbolic link: its target, stored and never followed.
    Link(PathBuf, fs::Metadata),
    /// A socket, a FIFO or a device: counted, never opened.
    Other,
}

/// A directory of the tree being packed. The volume's own writers keep running while it is
/// packed, and the helper reads it as root. On Linux a directory is pinned (held open), and each
/// entry is looked up in that very directory and opened as a path only (`O_PATH | O_NOFOLLOW`)
/// before anything reads it. A directory or a file that a writer swaps for a link meanwhile is
/// then stored as that link and never followed, so nothing outside the volume reaches the
/// archive. A FIFO or a device swapped in is never opened: an open could block, or start what
/// the device's driver does on an open.
#[cfg(target_os = "linux")]
struct Dir(fs::File);

/// Elsewhere (the format's own tests on a development host) a directory is its path.
#[cfg(not(target_os = "linux"))]
struct Dir(PathBuf);

fn not_a_directory(dir: &Path) -> io::Error {
    io::Error::other(format!("`{}` is not a directory", dir.display()))
}

fn not_on_the_way(rel: &Path, name: &OsStr) -> io::Error {
    bad(format!(
        "`{}` goes through `{}`, which is not a directory",
        rel.display(),
        name.to_string_lossy()
    ))
}

#[cfg(target_os = "linux")]
impl Dir {
    /// `/proc/self/fd/N`: the open file itself, whatever was renamed or replaced since it was
    /// opened (the kernel resolves it to that inode, not to a path).
    fn itself(file: &fs::File) -> PathBuf {
        use std::os::fd::AsRawFd as _;
        PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }

    /// `path` opened as a path only: a link is the link itself, and nothing is opened through a
    /// driver or blocks.
    fn handle(path: &Path) -> io::Result<fs::File> {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_PATH | nix::libc::O_NOFOLLOW)
            .open(path)
    }

    /// The tree's root, which must be a directory itself (not a link to one); its metadata.
    fn root(dir: &Path) -> io::Result<(Self, fs::Metadata)> {
        let file = Self::handle(dir)?;
        let meta = file.metadata()?;
        if !meta.is_dir() {
            return Err(not_a_directory(dir));
        }
        Ok((Self(file), meta))
    }

    /// Its entries' names, sorted so one tree gives one tar.
    fn names(&self) -> io::Result<Vec<OsString>> {
        let mut names = fs::read_dir(Self::itself(&self.0))?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    /// Its entry `name`, looked up in it; `None` when it is gone.
    fn child(&self, name: &OsStr) -> io::Result<Option<Node>> {
        let file = match Self::handle(&Self::itself(&self.0).join(name)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        let kind = meta.file_type();
        Ok(Some(if kind.is_symlink() {
            let target = nix::fcntl::readlinkat(&file, "").map_err(io::Error::from)?;
            Node::Link(PathBuf::from(target), meta)
        } else if kind.is_dir() {
            Node::Dir(Self(file), meta)
        } else if kind.is_file() {
            // Opened again for reading through the handle: the very file just checked.
            Node::File(fs::File::open(Self::itself(&file))?)
        } else {
            Node::Other
        }))
    }

    /// Where its entry `name` is, to create it there: looked up in this very directory.
    fn at(&self, name: &OsStr) -> PathBuf {
        Self::itself(&self.0).join(name)
    }

    /// The directory itself, for its own owner and mode.
    fn here(&self) -> PathBuf {
        Self::itself(&self.0)
    }

    /// Its subdirectory `name`, pinned in turn: refused when it is a link or not a directory
    /// (`rel`, the entry on the way to which it is, names it).
    fn subdir(&self, name: &OsStr, rel: &Path) -> io::Result<Self> {
        let file = Self::handle(&self.at(name))?;
        if !file.metadata()?.is_dir() {
            return Err(not_on_the_way(rel, name));
        }
        Ok(Self(file))
    }
}

#[cfg(not(target_os = "linux"))]
impl Dir {
    fn root(dir: &Path) -> io::Result<(Self, fs::Metadata)> {
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() {
            return Err(not_a_directory(dir));
        }
        Ok((Self(dir.to_path_buf()), meta))
    }

    fn names(&self) -> io::Result<Vec<OsString>> {
        let mut names = fs::read_dir(&self.0)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    fn child(&self, name: &OsStr) -> io::Result<Option<Node>> {
        let path = self.0.join(name);
        let gone = |e: io::Error| {
            if e.kind() == io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(e)
            }
        };
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => return gone(e),
        };
        let kind = meta.file_type();
        Ok(Some(if kind.is_symlink() {
            Node::Link(fs::read_link(&path)?, meta)
        } else if kind.is_dir() {
            Node::Dir(Self(path), meta)
        } else if kind.is_file() {
            match fs::File::open(&path) {
                Ok(f) => Node::File(f),
                Err(e) => return gone(e),
            }
        } else {
            Node::Other
        }))
    }

    fn at(&self, name: &OsStr) -> PathBuf {
        self.0.join(name)
    }

    fn here(&self) -> PathBuf {
        self.0.clone()
    }

    fn subdir(&self, name: &OsStr, rel: &Path) -> io::Result<Self> {
        let path = self.0.join(name);
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(not_on_the_way(rel, name));
        }
        Ok(Self(path))
    }
}

/// Reads exactly `left` bytes and hashes them: a file that shrinks while it is archived fails the
/// pack (its header already promised its size).
struct Hashed<'p, R: Read> {
    inner: R,
    left: u64,
    path: &'p Path,
    hash: Sha256,
}

impl<R: Read> Read for Hashed<'_, R> {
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
                format!("`{}` changed while it was archived", self.path.display()),
            ));
        }
        self.hash.update(&out[..n]);
        self.left -= n as u64;
        Ok(n)
    }
}

/// The compressor's source: the pipe, whose error ends the stream and is told through `broken`.
struct Quiet<'a> {
    inner: io::PipeReader,
    broken: &'a AtomicBool,
}

impl Read for Quiet<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.inner.read(out) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.broken.store(true, Ordering::Relaxed);
                    return Ok(0);
                }
            }
        }
    }
}

/// Where the compressed bytes go: `out`, or age's stream over it.
enum Layer<W: Write> {
    Plain(W),
    Age(age::stream::StreamWriter<W>),
}

/// `out` with the first error it gave kept for [`Sink::finish`].
struct Sink<W: Write> {
    layer: Layer<W>,
    error: Option<io::Error>,
}

impl<W: Write> Sink<W> {
    fn new(out: W, key: Option<&str>) -> io::Result<Self> {
        let layer = match key {
            None => Layer::Plain(out),
            Some(key) => Layer::Age(encryptor(key)?.wrap_output(out)?),
        };
        Ok(Self { layer, error: None })
    }

    fn finish(self) -> io::Result<W> {
        if let Some(error) = self.error {
            return Err(error);
        }
        match self.layer {
            Layer::Plain(mut out) => {
                out.flush()?;
                Ok(out)
            }
            Layer::Age(stream) => stream.finish(),
        }
    }
}

/// The compressor's drain: never an error; the first one is kept and stops the tar thread.
struct Guard<'a, W: Write> {
    sink: &'a mut Sink<W>,
    stop: &'a AtomicBool,
}

impl<W: Write> Write for Guard<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.sink.error.is_none() {
            let written = match &mut self.sink.layer {
                Layer::Plain(out) => out.write_all(data),
                Layer::Age(stream) => stream.write_all(data),
            };
            if let Err(e) = written {
                self.sink.error = Some(e);
                self.stop.store(true, Ordering::Relaxed);
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Unpacks the archive `input` (encrypted under `key` when there is one) into the empty
/// directory `into`, which takes the volume root's mode and owner, and answers its manifest.
/// Every file is hashed as it is written and must match the manifest; nothing is written outside
/// `into` or through a link. Owners are set when the caller may (root); otherwise the files are
/// the caller's.
///
/// # Errors
/// `into` is not an empty directory; a wrong key; a broken, cut or tampered archive (what was
/// written so far is then not the volume and must be discarded); a failing disk.
pub fn unpack<R: Read>(input: R, key: Option<&str>, into: &Path) -> io::Result<Manifest> {
    if fs::read_dir(into)?.next().is_some() {
        return Err(io::Error::other(format!(
            "`{}` is not empty",
            into.display()
        )));
    }
    match key {
        None => unpack_plain(input, into),
        Some(key) => unpack_plain(decrypted(input, key)?, into),
    }
}

/// Whether `key` opens the encrypted archive `input` (only its header is read).
pub fn opens<R: Read>(input: R, key: &str) -> bool {
    decrypted(input, key).is_ok()
}

/// The encrypted archive `input`, opened with `from`, written to `out` encrypted under `to` (a
/// key rotation, status Q-4d). The compressed tar inside is kept as it is: only the age layer is
/// new, its file key wrapped with `to`.
///
/// # Errors
/// `from` does not open it; a cut or tampered archive (what was written is then not an archive);
/// a failing disk.
pub fn rekey<R: Read, W: Write>(input: R, from: &str, to: &str, out: W) -> io::Result<W> {
    let mut plain = decrypted(input, from)?;
    let mut stream = encryptor(to)?.wrap_output(out)?;
    io::copy(&mut plain, &mut stream)?;
    stream.finish()
}

/// Removes everything in the directory `dir`, which stays: the tree a restore replaces. A link
/// is removed, never followed.
///
/// # Errors
/// `dir` is not a directory; an entry could not be removed.
pub fn empty(dir: &Path) -> io::Result<()> {
    let (root, _) = Dir::root(dir)?;
    for name in root.names()? {
        let path = root.at(&name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(&path)?,
            Ok(_) => fs::remove_file(&path)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// age's encryption to the volume's key `key`.
fn encryptor(key: &str) -> io::Result<age::Encryptor> {
    let mut recipient = age::scrypt::Recipient::new(SecretString::from(key.to_owned()));
    recipient.set_work_factor(WORK_FACTOR);
    age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
        .map_err(io::Error::other)
}

/// The plain stream inside the encrypted archive `input`, opened with `key`; every chunk is
/// checked as it is read.
fn decrypted<R: Read>(input: R, key: &str) -> io::Result<impl Read> {
    let mut identity = age::scrypt::Identity::new(SecretString::from(key.to_owned()));
    identity.set_max_work_factor(WORK_FACTOR);
    let decryptor = age::Decryptor::new(input).map_err(|e| bad(e.to_string()))?;
    decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|e| bad(format!("the volume's key does not open it ({e})")))
}

/// [`unpack`] below the age layer: zstd, then the tar.
fn unpack_plain<R: Read>(plain: R, into: &Path) -> io::Result<Manifest> {
    let zstd =
        ruzstd::decoding::StreamingDecoder::new_with_max_window_size(plain, MAX_WINDOW_BYTES)
            .map_err(|e| bad(e.to_string()))?;
    let mut archive = tar::Archive::new(zstd);
    let (root, _) = Dir::root(into)?;
    let mut parents = Parents {
        root: &root,
        last: None,
    };
    let mut written = Vec::new();
    let mut dirs: Vec<(PathBuf, tar::Header)> = Vec::new();
    let mut manifest: Option<Manifest> = None;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if manifest.is_some() {
            return Err(bad("it has entries after its manifest"));
        }
        let path = entry.path()?.into_owned();
        if path == Path::new(MANIFEST) {
            let mut json = Vec::new();
            (&mut entry)
                .take(MAX_MANIFEST_BYTES)
                .read_to_end(&mut json)?;
            manifest =
                Some(serde_json::from_slice(&json).map_err(|e| bad(format!("its manifest: {e}")))?);
            continue;
        }
        let rel = inside(&path)?;
        let header = entry.header().clone();
        // The volume's root (`data/` itself): its mode and owner, last.
        let Some(name) = rel.file_name().map(OsStr::to_owned) else {
            if header.entry_type() != tar::EntryType::Directory {
                return Err(bad(format!(
                    "`{}` is the volume's root and not a directory",
                    path.display()
                )));
            }
            dirs.push((rel, header));
            continue;
        };
        let parent = parents.get(rel.parent().unwrap_or_else(|| Path::new("")))?;
        let target = parent.at(&name);
        match header.entry_type() {
            tar::EntryType::Directory => {
                match fs::create_dir(&target) {
                    Ok(()) => {}
                    // Only a real directory: never a link an earlier entry made.
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        parent.subdir(&name, &rel)?;
                    }
                    Err(e) => return Err(e),
                }
                dirs.push((rel, header));
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                written.push(write_file(&mut entry, &header, &path, &target)?);
            }
            tar::EntryType::Symlink => {
                let link = entry
                    .link_name()?
                    .ok_or_else(|| bad(format!("the link `{}` has no target", path.display())))?
                    .into_owned();
                symlink(&link, &target)?;
                apply_link(&target, &header)?;
            }
            other => {
                return Err(bad(format!(
                    "`{}` is a {other:?}, which an archive never holds",
                    path.display()
                )));
            }
        }
    }
    let manifest = manifest.ok_or_else(|| bad("it has no manifest (it was cut short)"))?;
    if let Some(i) = (0..manifest.files.len().max(written.len()))
        .find(|&i| manifest.files.get(i) != written.get(i))
    {
        let name =
            |f: Option<&FileSum>| f.map_or("nothing".to_owned(), |f| format!("`{}`", f.path));
        return Err(bad(format!(
            "its file {} does not match its manifest (the manifest says {}, the archive holds {})",
            i + 1,
            name(manifest.files.get(i)),
            name(written.get(i)),
        )));
    }
    // Directories' modes last and deepest first, so a read-only one did not stop its children;
    // each reached again without following a link.
    for (rel, header) in dirs.iter().rev() {
        match rel.file_name() {
            None => apply_dir(&root.here(), header)?,
            Some(name) => {
                let parent = parents.get(rel.parent().unwrap_or_else(|| Path::new("")))?;
                apply_dir(&parent.subdir(name, rel)?.here(), header)?;
            }
        }
    }
    Ok(manifest)
}

/// The directories an unpack writes in, each reached from the target's pinned root one step at
/// a time without following a link ([`Dir::subdir`]), so an entry never lands outside the target
/// through a link, whoever made it. The last one is kept: a tar's entries come directory by
/// directory.
struct Parents<'r> {
    root: &'r Dir,
    last: Option<(PathBuf, Dir)>,
}

impl Parents<'_> {
    /// The directory `rel` under the root.
    fn get(&mut self, rel: &Path) -> io::Result<&Dir> {
        if rel.as_os_str().is_empty() {
            return Ok(self.root);
        }
        let last = match self.last.take() {
            Some((at, dir)) if at == rel => (at, dir),
            _ => {
                let mut parts = rel.components().map(Component::as_os_str);
                let mut dir = match parts.next() {
                    Some(first) => self.root.subdir(first, rel)?,
                    None => return Ok(self.root),
                };
                for part in parts {
                    dir = dir.subdir(part, rel)?;
                }
                (rel.to_path_buf(), dir)
            }
        };
        Ok(&self.last.insert(last).1)
    }
}

/// Writes the file `entry` at `target` (new: a second entry for one path is refused, and a link
/// there is never followed), hashing it; its time, owner and mode are set on the open file.
fn write_file<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    header: &tar::Header,
    path: &Path,
    target: &Path,
) -> io::Result<FileSum> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = entry.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n])?;
        size += n as u64;
    }
    if let Ok(mtime) = header.mtime() {
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime))?;
    }
    apply_file(&file, header)?;
    Ok(FileSum {
        path: slash(path),
        size,
        sha256: hex::encode(hash.finalize()),
    })
}

/// The path under `data/` an entry names (empty for the volume's root), or a refusal for one
/// outside it.
fn inside(path: &Path) -> io::Result<PathBuf> {
    let outside = || {
        bad(format!(
            "`{}` is outside the archive's `{DATA}/`",
            path.display()
        ))
    };
    let mut parts = path.components();
    match parts.next() {
        Some(Component::Normal(first)) if first == DATA => {}
        _ => return Err(outside()),
    }
    let mut rel = PathBuf::new();
    for part in parts {
        match part {
            Component::Normal(p) => rel.push(p),
            Component::CurDir => {}
            _ => return Err(outside()),
        }
    }
    Ok(rel)
}

#[cfg(unix)]
fn symlink(link: &Path, target: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(link, target)
}

#[cfg(not(unix))]
fn symlink(_link: &Path, target: &Path) -> io::Result<()> {
    Err(io::Error::other(format!(
        "`{}` is a link, which only a Unix host restores",
        target.display()
    )))
}

/// The entry's owner and mode, set on the open file.
#[cfg(unix)]
fn apply_file(file: &fs::File, header: &tar::Header) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let (uid, gid) = owner(header);
    owned(std::os::unix::fs::fchown(file, uid, gid))?;
    if let Ok(mode) = header.mode() {
        file.set_permissions(fs::Permissions::from_mode(mode & 0o7777))?;
    }
    Ok(())
}

/// A link's owner (its mode is not its own): the link itself, never what it names.
#[cfg(unix)]
fn apply_link(path: &Path, header: &tar::Header) -> io::Result<()> {
    let (uid, gid) = owner(header);
    owned(std::os::unix::fs::lchown(path, uid, gid))
}

/// A directory's owner and mode, `path` being the pinned directory itself ([`Dir::here`]).
#[cfg(unix)]
fn apply_dir(path: &Path, header: &tar::Header) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let (uid, gid) = owner(header);
    owned(std::os::unix::fs::chown(path, uid, gid))?;
    if let Ok(mode) = header.mode() {
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))?;
    }
    Ok(())
}

/// The entry's owner as the tar has it.
#[cfg(unix)]
fn owner(header: &tar::Header) -> (Option<u32>, Option<u32>) {
    (
        header.uid().ok().and_then(|u| u32::try_from(u).ok()),
        header.gid().ok().and_then(|g| u32::try_from(g).ok()),
    )
}

/// An owner set, or left as the caller's when it may not set one (not root).
#[cfg(unix)]
fn owned(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() != io::ErrorKind::PermissionDenied => Err(e),
        _ => Ok(()),
    }
}

/// Modes and owners are Unix's: elsewhere the entry need only be there.
#[cfg(not(unix))]
fn apply_file(file: &fs::File, _header: &tar::Header) -> io::Result<()> {
    file.metadata().map(|_| ())
}

#[cfg(not(unix))]
fn apply_link(path: &Path, _header: &tar::Header) -> io::Result<()> {
    fs::symlink_metadata(path).map(|_| ())
}

#[cfg(not(unix))]
fn apply_dir(path: &Path, _header: &tar::Header) -> io::Result<()> {
    fs::symlink_metadata(path).map(|_| ())
}

#[cfg(test)]
mod tests;
