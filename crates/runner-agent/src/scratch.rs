//! Scratch directories an agent running inside another process (tests) makes for itself in place
//! of the node's own places (the files tmpfs, the build layout), removed with what made them, so
//! test runs leave nothing in the system's temporary directory.

use std::path::{Path, PathBuf};

/// A directory `<temp>/<prefix>-<ulid>`, removed with everything in it when this is dropped.
#[derive(Debug)]
pub(crate) struct ScratchDir(PathBuf);

impl ScratchDir {
    /// A new directory's place (created by whoever writes into it first).
    pub(crate) fn new(prefix: &str) -> Self {
        Self(std::env::temp_dir().join(format!("{prefix}-{}", ulid::Ulid::new())))
    }

    /// Where it is.
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(dir = %self.0.display(), error = %e, "a scratch directory was not removed");
        }
    }
}
