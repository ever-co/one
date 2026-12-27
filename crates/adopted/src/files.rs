//! The agent's own files of this feature (the alias map it was sent, the log of what it did),
//! readable by its owner only.
//!
//! On Unix:
//!
//! - every file is opened without following a symbolic link (`O_NOFOLLOW`) and must be a regular
//!   file, so a link planted in the directory cannot redirect a write to another file, and a
//!   FIFO cannot hang a read (reads open with `O_NONBLOCK`);
//! - every file written here has the mode `0600`, also when it already existed with another;
//! - the directory must belong to the agent's user and be writable by nobody else
//!   ([`check_dir`]).
//!
//! A whole file is replaced atomically: written to a new file next to it (a stale one is
//! unlinked first, never followed), flushed, then renamed over it, so a crash leaves the old file
//! or the new one and never half of one. The log is rotated at [`ROTATE_AT`], keeping one older
//! file.

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

/// The size at which the log is rotated: the current file becomes `<name>.1` (replacing an older
/// one) and a new file is started.
pub const ROTATE_AT: u64 = 10 * 1024 * 1024;

/// Replaces the file at `path` with `bytes`, atomically, readable by its owner only.
///
/// # Errors
/// The I/O error that stopped it; the file at `path` is then unchanged.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let next = beside(path, ".tmp")?;
    // A leftover (or a planted link) is removed itself; its target is never touched.
    match std::fs::remove_file(&next) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    {
        let mut file = open(
            OpenOptions::new().write(true).create_new(true),
            &next,
            Mode::Write,
        )?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&next, path)
}

/// Appends `line` and a line end to the log at `path`, creating it readable by its owner only,
/// and rotates it at [`ROTATE_AT`].
///
/// # Errors
/// The I/O error that stopped it.
pub fn append_private(path: &Path, line: &str) -> io::Result<()> {
    append_within(path, line, ROTATE_AT)
}

/// [`append_private`] rotating at `limit` bytes.
///
/// # Errors
/// The I/O error that stopped it.
pub fn append_within(path: &Path, line: &str, limit: u64) -> io::Result<()> {
    let appending = || {
        open(
            OpenOptions::new().append(true).create(true),
            path,
            Mode::Write,
        )
    };
    let mut file = appending()?;
    if file.metadata()?.len() >= limit {
        drop(file);
        // `rename` moves the file itself and replaces an older `.1` (a link there included)
        // without following it.
        std::fs::rename(path, beside(path, ".1")?)?;
        file = appending()?;
    }
    let mut text = line.trim_end_matches(['\r', '\n']).to_owned();
    text.push('\n');
    file.write_all(text.as_bytes())
}

/// The file at `path` when it is a regular file of at most `limit` bytes; `Ok(None)` when there
/// is no file.
///
/// # Errors
/// The I/O error that stopped it; [`io::ErrorKind::InvalidData`] for a larger file or one that is
/// not a regular file (a link, a FIFO, a device).
pub fn read_bounded(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let file = match open(OpenOptions::new().read(true), path, Mode::Read) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the file is larger than {limit} bytes"),
        ));
    }
    Ok(Some(bytes))
}

/// Checks that `dir` can hold this feature's files: it is a directory and, on Unix, it belongs to
/// the agent's user and no group or other user may write to it (so nobody else can plant or
/// swap a file in it).
///
/// # Errors
/// What is wrong with it.
pub fn check_dir(dir: &Path) -> io::Result<()> {
    let meta = std::fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let me = nix::unistd::geteuid().as_raw();
        if meta.uid() != me {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "owned by the user {} and not by this agent's user {me}",
                    meta.uid()
                ),
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "writable by its group or by other users",
            ));
        }
    }
    Ok(())
}

/// Creates `dir` (its parent must exist) readable by its owner only (`0700` on Unix) unless it
/// exists, then [`check_dir`]s it.
///
/// # Errors
/// The I/O error that stopped it, or what [`check_dir`] found.
pub fn prepare_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt as _;

        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    match builder.create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    check_dir(dir)
}

/// Whether this process runs as the superuser (never, off Unix).
#[must_use]
pub fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        nix::unistd::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// `path` with `suffix` added to its file name.
fn beside(path: &Path, suffix: &str) -> io::Result<PathBuf> {
    let mut name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file path"))?
        .to_os_string();
    name.push(suffix);
    Ok(path.with_file_name(name))
}

/// How a file of this module is opened.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// To read: without blocking on a FIFO.
    Read,
    /// To write: the mode is narrowed to `0600`.
    Write,
}

/// Opens `path` with `options`, never through a symbolic link, and only when it is a regular
/// file; a file opened to write is created with (and narrowed to) the mode `0600` on Unix.
fn open(options: &mut OpenOptions, path: &Path, mode: Mode) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

        let mut flags = nix::libc::O_NOFOLLOW;
        if mode == Mode::Read {
            flags |= nix::libc::O_NONBLOCK;
        }
        let file = options.mode(0o600).custom_flags(flags).open(path)?;
        regular(&file)?;
        if mode == Mode::Write {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a symbolic link, not a file",
            ));
        }
        let file = options.open(path)?;
        regular(&file)?;
        Ok(file)
    }
}

/// Refuses an open file that is not a regular file.
fn regular(file: &File) -> io::Result<()> {
    if file.metadata()?.is_file() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        append_private, append_within, check_dir, prepare_dir, read_bounded, write_private,
    };

    fn dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ever-one-adopted-files-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        // Owner-only whatever the umask, as the agent requires of its state directory.
        prepare_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn a_file_is_replaced_whole_and_read_back_within_its_bound() {
        let dir = dir("write");
        let path = dir.join("aliases.json");
        assert_eq!(read_bounded(&path, 10).unwrap(), None, "no file yet");
        write_private(&path, b"first").unwrap();
        // A stale temporary file from a crash is replaced, not appended to.
        std::fs::write(dir.join("aliases.json.tmp"), b"stale stale stale").unwrap();
        write_private(&path, b"second").unwrap();
        assert_eq!(read_bounded(&path, 10).unwrap().unwrap(), b"second");
        assert!(
            !dir.join("aliases.json.tmp").exists(),
            "the temporary file is renamed away"
        );
        assert!(read_bounded(&path, 5).is_err(), "larger than its bound");
        // A directory is not a file to read.
        assert!(read_bounded(&dir, 10).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lines_are_appended_one_per_line_and_rotated_at_the_limit() {
        let dir = dir("append");
        let path = dir.join("actions.log");
        append_private(&path, "one").unwrap();
        append_private(&path, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        // At the limit the file moves to `.1` and a new one starts; an older `.1` is replaced.
        std::fs::write(dir.join("actions.log.1"), "oldest\n").unwrap();
        append_within(&path, "three", 8).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "three\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("actions.log.1")).unwrap(),
            "one\ntwo\n"
        );
        // Control: under the limit nothing moves.
        append_within(&path, "four", 1_000).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "three\nfour\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_state_directory_must_be_a_directory() {
        let dir = dir("isdir");
        assert!(check_dir(&dir).is_ok(), "control: a directory of this user");
        std::fs::write(dir.join("file"), "x").unwrap();
        assert!(check_dir(&dir.join("file")).is_err());
        assert!(check_dir(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn files_are_readable_by_their_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = dir("mode");
        let log = dir.join("actions.log");
        // A file that already existed with a wider mode is narrowed too.
        std::fs::write(&log, "old\n").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        append_private(&log, "new").unwrap();
        let map = dir.join("aliases.json");
        write_private(&map, b"{}").unwrap();
        for path in [&log, &map] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_link_never_redirects_a_write() {
        let dir = dir("links");
        let victim = dir.join("victim");
        std::fs::write(&victim, "precious\n").unwrap();
        // The temporary file of the alias map is a link to another file: the link is replaced.
        std::os::unix::fs::symlink(&victim, dir.join("aliases.json.tmp")).unwrap();
        write_private(&dir.join("aliases.json"), b"{}").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious\n");
        assert_eq!(std::fs::read(dir.join("aliases.json")).unwrap(), b"{}");
        // The log is a link to another file: refused, and the file is untouched.
        std::os::unix::fs::symlink(&victim, dir.join("actions.log")).unwrap();
        assert!(append_private(&dir.join("actions.log"), "line").is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious\n");
        // The alias map is a link: not read.
        std::fs::remove_file(dir.join("aliases.json")).unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("aliases.json")).unwrap();
        assert!(read_bounded(&dir.join("aliases.json"), 100).is_err());
        // Known-good control: a plain file is read.
        assert_eq!(read_bounded(&victim, 100).unwrap().unwrap(), b"precious\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_in_place_of_the_alias_map_does_not_hang_the_read() {
        let dir = dir("fifo");
        let fifo = dir.join("aliases.json");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let started = std::time::Instant::now();
        assert!(read_bounded(&fifo, 100).is_err());
        assert!(started.elapsed() < std::time::Duration::from_mins(1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_others_may_write_to_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = dir("perm");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(check_dir(&dir).is_ok(), "control: 0700");
        for mode in [0o770, 0o707, 0o777, 0o720] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(check_dir(&dir).is_err(), "{mode:o}");
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(check_dir(&dir).is_ok(), "readable by the group is fine");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
