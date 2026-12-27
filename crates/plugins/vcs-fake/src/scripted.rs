//! The fake host as a `vcs-conformance` [`ScriptedHost`]: scenarios create repositories, commit
//! and tag on it directly, and read through a connection's [`SourceCx`]. [`load_fixture`] reads
//! a fixture repository from disk (spec 083 / H62's corpus).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_vcs_api::conformance::ScriptedHost;
use ever_one_vcs_api::{Credential, RepoRef, SourceCx, VcsProvider};

use crate::{Fake, ORG};

/// The most files [`load_fixture`] reads from one directory tree.
pub const FIXTURE_FILES_MAX: usize = 2_000;

/// The files of the fixture repository at `dir`: every file under it, by its path relative to
/// `dir` with `/` separators, as UTF-8 text; symbolic links are skipped, never followed. Hand
/// the map to [`Fake::put_repo`].
///
/// # Errors
/// [`OneError::Invalid`] for a missing directory, a file that is not UTF-8 text, or more than
/// [`FIXTURE_FILES_MAX`] files.
pub fn load_fixture(dir: &Path) -> Result<BTreeMap<String, String>, OneError> {
    let mut files = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        let entries = std::fs::read_dir(&at)
            .map_err(|e| OneError::invalid(format!("{}: {e}", at.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| OneError::invalid(format!("{}: {e}", at.display())))?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| OneError::invalid(format!("{}: {e}", path.display())))?;
            // A symbolic link is never followed (it could point anywhere on the machine).
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(dir)
                .map_err(|_| {
                    OneError::invalid(format!("{} is outside the fixture", path.display()))
                })?
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let bytes = std::fs::read(&path)
                .map_err(|e| OneError::invalid(format!("{}: {e}", path.display())))?;
            let text = String::from_utf8(bytes)
                .map_err(|_| OneError::invalid(format!("{relative} is not UTF-8 text")))?;
            files.insert(relative, text);
            if files.len() > FIXTURE_FILES_MAX {
                return Err(OneError::invalid(format!(
                    "{} holds more than {FIXTURE_FILES_MAX} files",
                    dir.display()
                )));
            }
        }
    }
    Ok(files)
}

/// The process's fake host, scripted.
#[derive(Clone)]
pub struct FakeHost {
    fake: Fake,
    workspace: WorkspaceId,
}

impl FakeHost {
    /// A scripted host over the process's fake (no database needed).
    #[must_use]
    pub fn new() -> Self {
        Self {
            fake: Fake::detached(),
            workspace: WorkspaceId::new(),
        }
    }

    /// The fake itself.
    #[must_use]
    pub fn fake(&self) -> &Fake {
        &self.fake
    }
}

impl Default for FakeHost {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ScriptedHost for FakeHost {
    fn provider(&self) -> Arc<dyn VcsProvider> {
        Arc::new(self.fake.clone())
    }

    fn cx(&self) -> SourceCx {
        SourceCx::new(
            self.workspace,
            "con_conformance",
            Credential::Installation {
                id: crate::INSTALLATION.into(),
            },
        )
    }

    async fn create_repo(&self, name: &str, files: &[(&str, &str)]) -> Result<RepoRef, String> {
        self.fake
            .create_with(ORG, name, files)
            .map_err(|e| e.to_string())
    }

    async fn open_pull(&self, repo: &RepoRef, head: &str) -> Result<u64, String> {
        self.fake
            .open_pull_by(repo, head, "mallory")
            .map_err(|e| e.to_string())
    }

    async fn statuses(
        &self,
        repo: &RepoRef,
        sha: &str,
    ) -> Result<Vec<(String, String, Option<String>)>, String> {
        Ok(self
            .fake
            .statuses(repo, sha)
            .into_iter()
            .map(|s| (s.context, s.state.as_str().to_owned(), s.target_url))
            .collect())
    }

    async fn comments(&self, repo: &RepoRef, number: u64) -> Result<Vec<String>, String> {
        Ok(self.fake.pr_comments(repo, number))
    }

    async fn commit(
        &self,
        repo: &RepoRef,
        branch: &str,
        changes: &[(&str, Option<&str>)],
        message: &str,
    ) -> Result<String, String> {
        let changes: BTreeMap<String, Option<String>> = changes
            .iter()
            .map(|(p, c)| ((*p).to_owned(), c.map(str::to_owned)))
            .collect();
        self.fake
            .commit_to(repo, branch, &changes, message)
            .map(|(_, head, _)| head)
            .map_err(|e| e.to_string())
    }

    async fn tag(&self, repo: &RepoRef, name: &str, sha: &str) -> Result<(), String> {
        self.fake
            .tag_at(repo, name, Some(sha))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}
