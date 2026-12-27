//! The password's only resting place inside the helper: a mode-0600 `pgpass` file in a private
//! directory on a tmpfs ([`default_dir`], or `EVER_HELPER_RUN`), named to the client by
//! `PGPASSFILE`. Never `PGPASSWORD`: a process's environment shows in `/proc/<pid>/environ`. The
//! file goes as soon as the last client has connected, and on every exit path (it is removed when
//! its guard drops).

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Where the file is made when `EVER_HELPER_RUN` names no other directory: `/dev/shm` is a tmpfs
/// in every container engine and pod, and a system run has no tmpfs mount of its own;
/// `/run/ever-helper` where `/dev/shm` is absent.
#[must_use]
pub fn default_dir() -> PathBuf {
    let shm = Path::new("/dev/shm");
    if shm.is_dir() {
        shm.join("ever-helper")
    } else {
        PathBuf::from("/run/ever-helper")
    }
}

/// The file, removed when dropped.
#[derive(Debug)]
pub struct PassFile {
    path: Option<PathBuf>,
}

impl PassFile {
    /// Writes `host:port:*:user:password` into a new file in `dir`.
    ///
    /// # Errors
    /// The directory or the file cannot be made (the error never repeats the password).
    pub fn create(
        dir: &Path,
        host: &str,
        port: u16,
        user: &str,
        password: &str,
    ) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let path = dir.join(format!("pgpass-{}", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // Host, user and the password are plain names and letters (the plan's checks): nothing to
        // escape.
        let line = format!("{host}:{port}:*:{user}:{password}\n");
        let written = file
            .write_all(line.as_bytes())
            .and_then(|()| file.sync_all());
        let guard = Self { path: Some(path) };
        written.map_err(|e| format!("the password file: {e}"))?;
        Ok(guard)
    }

    /// The file's path, for `PGPASSFILE`.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Removes the file now (the last client has connected).
    pub fn forget(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for PassFile {
    fn drop(&mut self) {
        self.forget();
    }
}
