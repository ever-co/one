//! File trees: what the detector reads a repository through. [`MemoryTree`] holds files in
//! memory (tests, fixtures, an uploaded folder); [`crate::RemoteTree`] reads a repository through
//! the `RepoReader` slot; [`crate::BudgetTree`] bounds what any tree may read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use async_trait::async_trait;
use ever_one_core::OneError;
use serde::{Deserialize, Serialize};

/// What a tree entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    /// A file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link or a submodule (never read).
    Other,
}

/// One entry of a tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The path from the tree's root, with `/` separators.
    pub path: String,
    /// What it is.
    pub kind: EntryKind,
    /// The size in bytes, for files when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// The entries of a tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// The entries, sorted by path.
    pub entries: Vec<Entry>,
    /// More entries exist than were asked for.
    pub truncated: bool,
}

/// Which part of a read budget ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Spent {
    /// The number of files.
    Files,
    /// The number of bytes.
    Bytes,
    /// The time.
    Time,
}

impl std::fmt::Display for Spent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Files => "files",
            Self::Bytes => "bytes",
            Self::Time => "time",
        })
    }
}

/// Why a tree could not answer.
#[derive(Debug, thiserror::Error)]
pub enum TreeError {
    /// The file is larger than the read allows: it is listed as skipped, never read in part.
    #[error("`{path}` is larger than {limit} bytes")]
    TooLarge {
        /// The file.
        path: String,
        /// The most the read allowed.
        limit: u64,
    },
    /// The read budget is spent; nothing more is read.
    #[error("the read budget is spent ({0})")]
    Budget(Spent),
    /// The source has no file API (a Git server read over its wire protocol only).
    #[error("this source cannot read files: {0}")]
    Unsupported(String),
    /// A file the tree lists that cannot be opened or read (permission denied, a sharing violation,
    /// a placeholder whose content is not on this machine): never taken for an absent file. The
    /// detection says it as a finding.
    #[error("`{path}` could not be read: {why}")]
    Unreadable {
        /// The file.
        path: String,
        /// The system's reason.
        why: String,
    },
    /// The source failed.
    #[error(transparent)]
    Source(#[from] OneError),
}

/// A tree of files the detector reads. Paths are relative to the tree's root, with `/`.
#[async_trait]
pub trait FileTree: Send + Sync {
    /// Every entry, at most `limit` of them (sorted by path; the rest are cut and `truncated` is
    /// set).
    ///
    /// # Errors
    /// [`TreeError::Unsupported`] for a source without a file API; the source's errors.
    async fn list(&self, limit: usize) -> Result<Listing, TreeError>;

    /// The bytes of the file at `path`; `None` when there is none.
    ///
    /// # Errors
    /// [`TreeError::TooLarge`] when the file has more than `max_bytes` (nothing is returned in
    /// part); [`TreeError::Budget`] from a budget; the source's errors.
    async fn read(&self, path: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, TreeError>;
}

/// The directories that hold `files`, every level of them.
#[must_use]
pub fn dirs_of<'a>(files: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    let mut dirs = BTreeSet::new();
    for path in files {
        let mut at = 0;
        while let Some(i) = path[at..].find('/') {
            dirs.insert(path[..at + i].to_owned());
            at += i + 1;
        }
    }
    dirs
}

/// The most files [`MemoryTree::from_dir`] reads.
pub const FROM_DIR_FILES_MAX: usize = 10_000;
/// The most bytes [`MemoryTree::from_dir`] reads.
pub const FROM_DIR_BYTES_MAX: u64 = 16 * 1024 * 1024;

/// A tree held in memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryTree {
    files: BTreeMap<String, Vec<u8>>,
}

impl MemoryTree {
    /// An empty tree.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The tree with `content` at `path` (replacing a file there).
    #[must_use]
    pub fn with(mut self, path: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        self.insert(path, content);
        self
    }

    /// Puts `content` at `path`.
    pub fn insert(&mut self, path: impl Into<String>, content: impl Into<Vec<u8>>) {
        self.files.insert(path.into(), content.into());
    }

    /// A tree of these files.
    #[must_use]
    pub fn from_files<P: Into<String>, C: Into<Vec<u8>>>(
        files: impl IntoIterator<Item = (P, C)>,
    ) -> Self {
        Self {
            files: files
                .into_iter()
                .map(|(p, c)| (p.into(), c.into()))
                .collect(),
        }
    }

    /// Every file under the directory `dir`, by its path relative to `dir`. Symbolic links are
    /// skipped, never followed; at most [`FROM_DIR_FILES_MAX`] files and [`FROM_DIR_BYTES_MAX`]
    /// bytes are read. For fixtures: it reads whole files and fails past its bounds, so a folder
    /// of this machine is read with [`DirTree`] through the detection's budget instead
    /// (`ever-one build detect`, `ever-one deploy --dir`).
    ///
    /// # Errors
    /// [`TreeError::Source`] when the directory cannot be read or holds more than the bounds.
    pub fn from_dir(dir: &Path) -> Result<Self, TreeError> {
        let io = |at: &Path, e: std::io::Error| {
            TreeError::Source(OneError::invalid(format!("{}: {e}", at.display())))
        };
        let mut files = BTreeMap::new();
        let mut total: u64 = 0;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(at) = stack.pop() {
            for entry in std::fs::read_dir(&at).map_err(|e| io(&at, e))? {
                let entry = entry.map_err(|e| io(&at, e))?;
                let path = entry.path();
                let kind = entry.file_type().map_err(|e| io(&path, e))?;
                // A symbolic link could point anywhere on the machine: never followed.
                if kind.is_symlink() {
                    continue;
                }
                if kind.is_dir() {
                    stack.push(path);
                    continue;
                }
                if files.len() >= FROM_DIR_FILES_MAX {
                    return Err(TreeError::Source(OneError::invalid(format!(
                        "{} holds more than {FROM_DIR_FILES_MAX} files",
                        dir.display()
                    ))));
                }
                let relative = path
                    .strip_prefix(dir)
                    .map_err(|_| {
                        TreeError::Source(OneError::invalid("a file outside the directory"))
                    })?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                let content = std::fs::read(&path).map_err(|e| io(&path, e))?;
                total = total.saturating_add(u64::try_from(content.len()).unwrap_or(u64::MAX));
                if total > FROM_DIR_BYTES_MAX {
                    return Err(TreeError::Source(OneError::invalid(format!(
                        "{} holds more than {FROM_DIR_BYTES_MAX} bytes",
                        dir.display()
                    ))));
                }
                files.insert(relative, content);
            }
        }
        Ok(Self { files })
    }

    /// The paths of its files.
    pub fn paths(&self) -> impl Iterator<Item = &String> {
        self.files.keys()
    }

    /// How many files it holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether it holds no file.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

#[async_trait]
impl FileTree for MemoryTree {
    async fn list(&self, limit: usize) -> Result<Listing, TreeError> {
        let mut entries: Vec<Entry> = self
            .files
            .iter()
            .map(|(path, content)| Entry {
                path: path.clone(),
                kind: EntryKind::File,
                size: u64::try_from(content.len()).ok(),
            })
            .chain(dirs_of(self.files.keys()).into_iter().map(|path| Entry {
                path,
                kind: EntryKind::Dir,
                size: None,
            }))
            .collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let truncated = entries.len() > limit;
        entries.truncate(limit);
        Ok(Listing { entries, truncated })
    }

    async fn read(&self, path: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, TreeError> {
        match self.files.get(path) {
            Some(content) if u64::try_from(content.len()).unwrap_or(u64::MAX) > max_bytes => {
                Err(TreeError::TooLarge {
                    path: path.to_owned(),
                    limit: max_bytes,
                })
            }
            Some(content) => Ok(Some(content.clone())),
            None => Ok(None),
        }
    }
}

/// Folders a listing of a local checkout skips: dependencies and build output, never what the
/// detector decides on.
pub const DIR_TREE_SKIPPED: &[&str] = &[
    ".git",
    "node_modules",
    "vendor",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".output",
    "__pycache__",
    ".venv",
    "venv",
    "coverage",
    "_build",
    "deps",
];

/// A folder on this machine, read lazily (`ever-one build detect`, `ever-one deploy --dir`, a
/// builder's checkout): the listing walks it without the folders of [`DIR_TREE_SKIPPED`] and never
/// follows a symbolic link; a file is read only when asked, within the asked size, from one open
/// handle whose own size is checked.
///
/// The walk and the reads are plain file calls inside async functions, so a timeout around them
/// cannot stop them: with [`DirTree::until`] they check a deadline themselves.
#[derive(Debug, Clone)]
pub struct DirTree {
    root: std::path::PathBuf,
    deadline: Option<std::time::Instant>,
}

/// The root-level names a cut listing keeps before any other entry: what the detector decides a
/// directory by.
fn root_marker(name: &str) -> bool {
    markers().any(|marker| marker == name)
}

impl DirTree {
    /// The folder `root`.
    #[must_use]
    pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            root: root.into(),
            deadline: None,
        }
    }

    /// The same folder, walked and read until `deadline` only: past it the listing stops where it
    /// is (`truncated`) and a read is refused as the budget's time spent.
    #[must_use]
    pub fn until(mut self, deadline: std::time::Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    fn past(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    }

    fn io(at: &Path, e: &std::io::Error) -> TreeError {
        TreeError::Source(OneError::invalid(format!("{}: {e}", at.display())))
    }

    /// The file at `full` (`path` in the tree), at most `max_bytes`: `None` when there is none or
    /// it is not a regular file. It is opened once and its size read from the open handle, then
    /// read through a cap of `max_bytes + 1`, so a file that grew, or was replaced by a larger one
    /// or by a symbolic link after the first look, is never read whole. A regular file that cannot
    /// be looked at, opened or read is [`TreeError::Unreadable`], never absent. `between` runs
    /// after the first look and before the open: the tests' seam for a swap.
    fn read_file(
        full: &Path,
        path: &str,
        max_bytes: u64,
        between: impl FnOnce(),
    ) -> Result<Option<Vec<u8>>, TreeError> {
        use std::io::Read as _;
        let too_large = || TreeError::TooLarge {
            path: path.to_owned(),
            limit: max_bytes,
        };
        let unreadable = |e: &std::io::Error| TreeError::Unreadable {
            path: path.to_owned(),
            why: e.to_string(),
        };
        let first = match std::fs::symlink_metadata(full) {
            Ok(first) => first,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(unreadable(&e)),
        };
        if !first.is_file() {
            return Ok(None);
        }
        if first.len() > max_bytes {
            return Err(too_large());
        }
        between();
        let file = match open_no_follow(full) {
            Ok(file) => file,
            // Gone since the first look, or no longer a regular file (a link the open refuses):
            // absent, as it is now. A regular file that does not open is said.
            Err(e) => {
                return match std::fs::symlink_metadata(full) {
                    Ok(now) if now.is_file() => Err(unreadable(&e)),
                    Ok(_) => Ok(None),
                    Err(again) if again.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(_) => Err(unreadable(&e)),
                };
            }
        };
        let opened = file.metadata().map_err(|e| unreadable(&e))?;
        if !opened.is_file() || opened.file_type().is_symlink() || !same_file(&first, &opened) {
            return Ok(None);
        }
        if opened.len() > max_bytes {
            return Err(too_large());
        }
        let mut content = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut content)
            .map_err(|e| unreadable(&e))?;
        if u64::try_from(content.len()).unwrap_or(u64::MAX) > max_bytes {
            return Err(too_large());
        }
        Ok(Some(content))
    }
}

/// Opens `path` for reading without following a symbolic link where the platform lets a program say
/// so: on Windows the link itself is opened (`FILE_FLAG_OPEN_REPARSE_POINT`), and its handle then
/// reads as a link, which is refused. On Unix the open itself refuses a link (`O_NOFOLLOW`) and
/// never waits on a FIFO or a device (`O_NONBLOCK`), whose handle is then refused as not a regular
/// file before anything is read. The two flags come from `libc`, as each Unix target defines them
/// (no hand-kept table, so no Unix target opens without them). Everywhere [`same_file`] also
/// refuses a path that changed between the first look and the open.
fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        /// `FILE_FLAG_OPEN_REPARSE_POINT`: open a symbolic link itself, not what it points at.
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path)
}

/// Whether the open handle is the file the first look saw: the same device and inode on Unix.
/// Windows opened the path without following a link and reads its kind from the handle; a
/// regular file swapped in between is read within the handle's own size check and the cap.
fn same_file(first: &std::fs::Metadata, opened: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        first.dev() == opened.dev() && first.ino() == opened.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (first, opened);
        true
    }
}

impl DirTree {
    /// `path` from the tree's root, with `/`.
    fn relative(&self, path: &Path) -> Option<String> {
        path.strip_prefix(&self.root)
            .ok()
            .map(|r| r.to_string_lossy().replace('\\', "/"))
    }

    /// The manifests and `Dockerfile` of `folders`: what the detector decides a directory by,
    /// listed before any first-level folder is walked, so a big folder walked first never hides
    /// another's; how many of the folders' entries were listed for it, `None` past the deadline.
    ///
    /// Each name is looked up first: a folder is listed only when a look-up finds a regular file,
    /// so the root or a first-level folder with 300 000 files and no marker, or 1 000 first-level
    /// folders, cost a look-up of each name, never a listing in full. A name found is a marker only
    /// by the exact name the folder holds: on a disk that ignores letter case a look-up of
    /// `package.json` finds `Package.json`, which a builder on Linux would not find. Where the disk
    /// tells letter case apart (the same name in capitals is not found) the look-up is exact;
    /// elsewhere the folder's entries are listed until every name found is seen letter for letter,
    /// and a name never seen is not a marker. At most `cap` entries of each folder are listed so
    /// (otherwise a wrong-case `Package.json` beside 300 000 files would list them all, until the
    /// deadline); a name not seen by then is not a marker either, and the search says it was cut
    /// (the listing is then `truncated`).
    fn markers_of(
        &self,
        folders: &[std::path::PathBuf],
        found: &mut BTreeSet<String>,
        entries: &mut Vec<Entry>,
        cap: usize,
    ) -> Option<Searched> {
        let mut searched = Searched::default();
        for folder in folders {
            let mut looked_up: Vec<(&str, std::fs::Metadata)> = Vec::new();
            let mut exact = true;
            for name in markers() {
                if self.past() {
                    return None;
                }
                // `symlink_metadata` does not follow a symbolic link: a link is never a marker.
                let Ok(meta) = std::fs::symlink_metadata(folder.join(name)) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                if std::fs::symlink_metadata(folder.join(name.to_ascii_uppercase())).is_ok() {
                    exact = false;
                }
                looked_up.push((name, meta));
            }
            if looked_up.is_empty() {
                continue;
            }
            let mut push = |name: &str, size: u64| {
                if let Some(relative) = self.relative(&folder.join(name))
                    && found.insert(relative.clone())
                {
                    entries.push(Entry {
                        path: relative,
                        kind: EntryKind::File,
                        size: Some(size),
                    });
                }
            };
            if exact {
                for (name, meta) in &looked_up {
                    push(name, meta.len());
                }
                continue;
            }
            // A folder that cannot be read is said by the walk, which reads it again.
            let Ok(read) = std::fs::read_dir(folder) else {
                continue;
            };
            let mut seen = 0;
            // `before`: this folder's entries listed before this one.
            for (before, entry) in read.enumerate() {
                if self.past() {
                    return None;
                }
                if seen == looked_up.len() {
                    break;
                }
                if before == cap {
                    searched.cut = true;
                    break;
                }
                searched.listed += 1;
                let Ok(entry) = entry else {
                    continue;
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                // `file_type` does not follow a symbolic link either.
                if let Some((name, meta)) = looked_up.iter().find(|(n, _)| *n == name)
                    && entry.file_type().is_ok_and(|kind| kind.is_file())
                {
                    seen += 1;
                    push(name, meta.len());
                }
            }
        }
        Some(searched)
    }
}

/// What [`DirTree::markers_of`] listed to find the markers' exact names.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Searched {
    /// The folders' entries listed.
    listed: usize,
    /// A folder's listing reached the cap before every name found was seen.
    cut: bool,
}

/// What the detector decides a directory by: `Dockerfile` and the manifests, by their exact names.
fn markers() -> impl Iterator<Item = &'static str> {
    std::iter::once("Dockerfile").chain(crate::manifest::MANIFESTS.iter().copied())
}

/// Whether `entry` is a manifest or a `Dockerfile` of the root or of a first-level folder: what a
/// cut listing keeps first.
fn shallow_marker(entry: &Entry) -> bool {
    let depth = entry.path.matches('/').count();
    let name = entry.path.rsplit('/').next().unwrap_or_default();
    entry.kind == EntryKind::File && depth <= 1 && root_marker(name)
}

#[async_trait]
impl FileTree for DirTree {
    async fn list(&self, limit: usize) -> Result<Listing, TreeError> {
        let mut entries = Vec::new();
        let mut found: BTreeSet<String> = BTreeSet::new();
        // Breadth first: a folder's own entries before anything deeper.
        let mut queue = std::collections::VecDeque::from([(self.root.clone(), 0_usize)]);
        // Four times the limit is enough to choose what a cut listing keeps; past it, or past the
        // deadline, the whole walk ends (not only the folder being read). The marker search lists
        // at most as much of each folder; a search cut so makes the listing `truncated` (the folder
        // holds more entries than the walk keeps anyway, but the listing says so without relying on
        // that).
        let cap = limit.saturating_mul(4);
        let mut cut = false;
        let mut stopped = match self.markers_of(
            std::slice::from_ref(&self.root),
            &mut found,
            &mut entries,
            cap,
        ) {
            Some(searched) => {
                cut = searched.cut;
                false
            }
            None => true,
        };
        let mut first_level_looked_up = false;
        'walk: while let Some((at, depth)) = queue.pop_front() {
            if stopped {
                break;
            }
            if depth == 1 && !first_level_looked_up {
                first_level_looked_up = true;
                let folders: Vec<std::path::PathBuf> = std::iter::once(at.clone())
                    .chain(
                        queue
                            .iter()
                            .filter(|(_, d)| *d == 1)
                            .map(|(folder, _)| folder.clone()),
                    )
                    .collect();
                let Some(searched) = self.markers_of(&folders, &mut found, &mut entries, cap)
                else {
                    stopped = true;
                    break;
                };
                cut |= searched.cut;
            }
            let read = std::fs::read_dir(&at).map_err(|e| Self::io(&at, &e))?;
            for entry in read {
                if self.past() {
                    stopped = true;
                    break 'walk;
                }
                let entry = entry.map_err(|e| Self::io(&at, &e))?;
                let path = entry.path();
                let kind = entry.file_type().map_err(|e| Self::io(&path, &e))?;
                let Some(relative) = self.relative(&path) else {
                    continue;
                };
                if found.contains(&relative) {
                    continue;
                }
                if kind.is_symlink() {
                    entries.push(Entry {
                        path: relative,
                        kind: EntryKind::Other,
                        size: None,
                    });
                } else if kind.is_dir() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if DIR_TREE_SKIPPED.contains(&name.as_str()) {
                        continue;
                    }
                    entries.push(Entry {
                        path: relative,
                        kind: EntryKind::Dir,
                        size: None,
                    });
                    queue.push_back((path, depth + 1));
                } else {
                    let size = entry.metadata().ok().map(|m| m.len());
                    entries.push(Entry {
                        path: relative,
                        kind: EntryKind::File,
                        size,
                    });
                }
                if entries.len() > cap {
                    stopped = true;
                    break 'walk;
                }
            }
        }
        // What a cut keeps: the manifests and Dockerfiles of the root and of the first-level
        // folders first, then the shallowest (a big folder never loses the root's manifest to
        // entries that sort before it; nor a first-level folder's). The listing is then sorted by
        // path.
        let depth = |e: &Entry| e.path.matches('/').count();
        entries.sort_by(|a, b| {
            let rank = |e: &Entry| (!shallow_marker(e), depth(e));
            rank(a).cmp(&rank(b)).then_with(|| a.path.cmp(&b.path))
        });
        let truncated = stopped || cut || entries.len() > limit;
        entries.truncate(limit);
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Listing { entries, truncated })
    }

    async fn read(&self, path: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, TreeError> {
        // Only paths inside the folder, never a parent or an absolute one.
        if path.split('/').any(|seg| seg == ".." || seg.is_empty()) || path.contains(':') {
            return Ok(None);
        }
        if self.past() {
            return Err(TreeError::Budget(Spent::Time));
        }
        Self::read_file(&self.root.join(path), path, max_bytes, || {})
    }
}

#[cfg(test)]
mod tests {
    use super::{EntryKind, FileTree, MemoryTree, TreeError};

    #[tokio::test]
    async fn a_local_folder_is_listed_and_read_inside_itself_only() {
        use super::{DirTree, EntryKind, FileTree as _};
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/repos/node-express-npm");
        let tree = DirTree::new(&dir);
        let listing = tree.list(100).await.unwrap();
        assert!(
            listing
                .entries
                .iter()
                .any(|e| e.path == "package.json" && e.kind == EntryKind::File)
        );
        assert!(
            tree.read("package.json", 64 * 1024)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            tree.read("../node-koa-npm/package.json", 64 * 1024)
                .await
                .unwrap()
                .is_none()
        );
        assert!(tree.read("missing.txt", 1024).await.unwrap().is_none());
        assert!(
            tree.read("package.json", 1).await.is_err(),
            "too large is said"
        );
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("build-detect-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A symbolic link is skipped, never followed (the file beside it is the control).
    #[cfg(unix)]
    #[test]
    fn from_dir_never_follows_a_symlink() {
        let dir = scratch("symlink");
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", dir.join("leak.txt")).unwrap();
        let tree = MemoryTree::from_dir(&dir).unwrap();
        assert_eq!(tree.paths().collect::<Vec<_>>(), ["package.json"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A directory past the bounds is refused (one within them is the control).
    #[test]
    fn from_dir_is_bounded() {
        let dir = scratch("bounded");
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        assert_eq!(MemoryTree::from_dir(&dir).unwrap().len(), 1);
        let big = vec![b'x'; usize::try_from(super::FROM_DIR_BYTES_MAX).unwrap() / 2 + 1];
        std::fs::write(dir.join("b.bin"), &big).unwrap();
        std::fs::write(dir.join("c.bin"), &big).unwrap();
        assert!(MemoryTree::from_dir(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_memory_tree_lists_files_and_their_directories() {
        let tree = MemoryTree::new()
            .with("a/b/c.txt", "c")
            .with("a/d.txt", "dd")
            .with("e.txt", "");
        let listing = tree.list(100).await.unwrap();
        let shown: Vec<(&str, EntryKind)> = listing
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.kind))
            .collect();
        assert_eq!(
            shown,
            [
                ("a", EntryKind::Dir),
                ("a/b", EntryKind::Dir),
                ("a/b/c.txt", EntryKind::File),
                ("a/d.txt", EntryKind::File),
                ("e.txt", EntryKind::File),
            ]
        );
        assert!(!listing.truncated);
        let cut = tree.list(2).await.unwrap();
        assert!(cut.truncated && cut.entries.len() == 2);
        assert_eq!(tree.read("a/d.txt", 2).await.unwrap().unwrap(), b"dd");
        assert!(matches!(
            tree.read("a/d.txt", 1).await,
            Err(TreeError::TooLarge { limit: 1, .. })
        ));
        assert!(tree.read("nope", 10).await.unwrap().is_none());
    }

    /// A size that looked small, then a file larger than the cap: the file grows in place, or is
    /// replaced by a larger one, between the first look and the open. Neither is ever read whole:
    /// the open handle's own size refuses it, and the read is capped anyway. The control: the same
    /// file left alone is read.
    #[test]
    fn a_file_that_grows_or_is_swapped_after_its_check_is_never_read_whole() {
        use super::DirTree;
        const MAX: u64 = 1024;
        let dir = scratch("s3-grow");
        let full = dir.join("package.json");
        std::fs::write(&full, "{}").unwrap();
        let big = vec![b'x'; 64 * 1024];
        let read = DirTree::read_file(&full, "package.json", MAX, || {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&full)
                .unwrap();
            f.write_all(&big).unwrap();
        });
        assert!(
            matches!(read, Err(TreeError::TooLarge { limit: MAX, .. })),
            "grown in place: {:?}",
            read.as_ref().map(|c| c.as_ref().map(Vec::len))
        );
        std::fs::write(&full, "{}").unwrap();
        let swapped = DirTree::read_file(&full, "package.json", MAX, || {
            let other = dir.join("other.json");
            std::fs::write(&other, &big).unwrap();
            std::fs::rename(&other, &full).unwrap();
        });
        assert!(
            matches!(swapped, Err(TreeError::TooLarge { .. }) | Ok(None)),
            "swapped for a larger file: {:?}",
            swapped.as_ref().map(|c| c.as_ref().map(Vec::len))
        );
        std::fs::write(&full, "{}").unwrap();
        let left = DirTree::read_file(&full, "package.json", MAX, || {}).unwrap();
        assert_eq!(left.as_deref(), Some(&b"{}"[..]), "the control");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file replaced by a symbolic link between the first look and the open is not followed:
    /// nothing of what the link points at is read. Windows lets a program make a link only with a
    /// privilege (or developer mode); without it the test says that it skipped and why, on the
    /// console (written past the test harness's capture, which shows a passing test's output only
    /// with `--nocapture`), and stops. Elsewhere a link that cannot be made fails the test.
    #[test]
    fn a_file_swapped_for_a_link_after_its_check_is_never_followed() {
        use super::DirTree;
        let dir = scratch("s3-link");
        let outside = scratch("s3-link-outside");
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "EVER-SENTINEL-H62-outside").unwrap();
        let full = dir.join("package.json");
        std::fs::write(&full, "{}").unwrap();
        let mut linked: std::io::Result<()> = Err(std::io::Error::other("not tried"));
        let read = DirTree::read_file(&full, "package.json", 1024, || {
            std::fs::remove_file(&full).unwrap();
            #[cfg(unix)]
            {
                linked = std::os::unix::fs::symlink(&secret, &full);
            }
            #[cfg(windows)]
            {
                linked = std::os::windows::fs::symlink_file(&secret, &full);
            }
        });
        if let Err(why) = &linked {
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&outside);
            // Only Windows may refuse the test a link; anywhere else that is a failure.
            #[cfg(windows)]
            {
                let _ =
                    std::io::Write::write_all(&mut std::io::stderr(), skipped_link(why).as_bytes());
                return;
            }
            #[cfg(not(windows))]
            panic!("the test could not make a symbolic link: {why}");
        }
        assert!(
            matches!(read, Ok(None)),
            "a link is never followed: {:?}",
            read.as_ref()
                .map(|c| c.as_ref().map(|b| String::from_utf8_lossy(b).into_owned()))
        );
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::remove_dir_all(&outside).unwrap();
    }

    /// What the link test says when it skips: that it skipped, and why.
    fn skipped_link(why: &std::io::Error) -> String {
        format!(
            "skipped: a_file_swapped_for_a_link_after_its_check_is_never_followed: this machine did not let the test make a symbolic link ({why}); Windows allows it with developer mode or the privilege to create symbolic links, so the link swap was not checked here\n"
        )
    }

    /// The skip names the test, says it skipped and gives the system's reason.
    #[test]
    fn the_link_tests_skip_says_why() {
        let said = skipped_link(&std::io::Error::from_raw_os_error(1314));
        assert!(
            said.starts_with("skipped: a_file_swapped_for_a_link"),
            "{said}"
        );
        assert!(
            said.contains("did not let the test make a symbolic link ("),
            "{said}"
        );
        assert!(said.contains("was not checked here"), "{said}");
    }

    /// A folder with more entries than the listing keeps still lists its root manifest (entries
    /// under `a/` sort before it), and the cut says it is cut.
    #[tokio::test]
    async fn a_cut_listing_keeps_the_roots_manifest() {
        use super::{DirTree, FileTree as _};
        let dir = scratch("nit1-cut");
        std::fs::create_dir_all(dir.join("a")).unwrap();
        for i in 0..60 {
            std::fs::write(dir.join(format!("a/f{i:02}.txt")), "x").unwrap();
        }
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::fs::write(dir.join("zz.txt"), "z").unwrap();
        let listing = DirTree::new(&dir).list(10).await.unwrap();
        assert!(listing.truncated);
        assert_eq!(listing.entries.len(), 10);
        let paths: Vec<&str> = listing.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"package.json"), "{paths:?}");
        let mut sorted = paths.clone();
        sorted.sort_unstable();
        assert_eq!(paths, sorted, "the listing is sorted by path");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A walk past its deadline stops where it is (cut, not an error) and a read past it is refused
    /// as the budget's time spent; the control without a deadline lists and reads the same folder.
    #[tokio::test]
    async fn a_walk_past_its_deadline_stops() {
        use super::{DirTree, FileTree as _, Spent};
        let dir = scratch("nit1-deadline");
        for i in 0..20 {
            std::fs::write(dir.join(format!("f{i:02}.txt")), "x").unwrap();
        }
        let late = DirTree::new(&dir).until(std::time::Instant::now());
        let listing = late.list(100).await.unwrap();
        assert!(listing.truncated, "a walk past its deadline is cut");
        assert!(listing.entries.is_empty(), "{:?}", listing.entries);
        assert!(matches!(
            late.read("f00.txt", 10).await,
            Err(TreeError::Budget(Spent::Time))
        ));
        let open = DirTree::new(&dir);
        let all = open.list(100).await.unwrap();
        assert!(!all.truncated && all.entries.len() == 20, "the control");
        assert!(open.read("f00.txt", 10).await.unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A first-level folder's manifest is kept when the walk's cap ends it, even when sibling
    /// folders hold more entries than the cap and are walked first (`aa/` before it in a
    /// breadth-first walk, `zz/` before it in a depth-first one). The cut keeps the root's and the
    /// first-level folders' manifests first.
    #[tokio::test]
    async fn a_cut_walk_keeps_the_first_level_manifests() {
        use super::{DirTree, FileTree as _};
        let dir = scratch("n4-first-level");
        for big in ["aa", "zz"] {
            std::fs::create_dir_all(dir.join(big)).unwrap();
            for i in 0..60 {
                std::fs::write(dir.join(format!("{big}/f{i:02}.txt")), "x").unwrap();
            }
        }
        std::fs::create_dir_all(dir.join("web")).unwrap();
        std::fs::write(dir.join("web/package.json"), "{}").unwrap();
        std::fs::write(dir.join("web/Dockerfile"), "FROM scratch").unwrap();
        std::fs::write(dir.join("go.mod"), "module x").unwrap();
        let listing = DirTree::new(&dir).list(10).await.unwrap();
        assert!(listing.truncated);
        let paths: Vec<&str> = listing.entries.iter().map(|e| e.path.as_str()).collect();
        for kept in ["go.mod", "web/package.json", "web/Dockerfile"] {
            assert!(paths.contains(&kept), "{kept}: {paths:?}");
        }
        assert_eq!(
            paths.iter().filter(|p| **p == "web/package.json").count(),
            1,
            "listed once: {paths:?}"
        );
        let mut sorted = paths.clone();
        sorted.sort_unstable();
        assert_eq!(paths, sorted, "the listing is sorted by path");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// On a disk that ignores letter case (Windows, and macOS by default), a `Package.json` and a
    /// lowercase `dockerfile`, in the root and in a first-level folder, are listed once each under
    /// their own names, never as `package.json` or `Dockerfile`, and the detection takes neither
    /// for the manifest or the Dockerfile (a builder on Linux finds neither). The control: the
    /// exact names are listed once and found.
    ///
    /// It guards only where it runs on such a disk: on a disk that tells letter case apart (Linux,
    /// CI) a look-up of `package.json` never finds `Package.json`, so the test passes there
    /// whatever [`super::DirTree`] does about letter case. It guards on Windows, and on macOS by
    /// default.
    #[tokio::test]
    async fn a_name_in_another_letter_case_is_never_the_manifest() {
        use super::{DirTree, FileTree as _};
        let presets = crate::builtin().unwrap();
        let pkg = r#"{ "scripts": { "start": "node index.js" } }"#;
        for (manifest, dockerfile, control) in [
            ("Package.json", "dockerfile", false),
            ("package.json", "Dockerfile", true),
        ] {
            let dir = scratch(if control { "f-case-control" } else { "f-case" });
            std::fs::create_dir_all(dir.join("web")).unwrap();
            for at in ["", "web/"] {
                std::fs::write(dir.join(format!("{at}{manifest}")), pkg).unwrap();
                std::fs::write(dir.join(format!("{at}{dockerfile}")), "FROM scratch").unwrap();
            }
            let listing = DirTree::new(&dir).list(100).await.unwrap();
            let paths: Vec<&str> = listing.entries.iter().map(|e| e.path.as_str()).collect();
            let mut wanted = vec![
                manifest.to_owned(),
                dockerfile.to_owned(),
                "web".to_owned(),
                format!("web/{manifest}"),
                format!("web/{dockerfile}"),
            ];
            wanted.sort_unstable();
            assert_eq!(paths, wanted, "listed once each, under its own name");
            let analysis =
                crate::analyze(&DirTree::new(&dir), &presets, &crate::Options::default())
                    .await
                    .unwrap();
            let node = analysis
                .roots
                .iter()
                .any(|r| r.language.as_deref() == Some("node"));
            let runnable = analysis.roots.iter().any(|r| r.runnable);
            assert_eq!(node, control, "a Node manifest: {analysis:?}");
            assert_eq!(runnable, control, "a Dockerfile or a start: {analysis:?}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A folder is listed for its markers only when a look-up of their names finds one. The root
    /// and a first-level folder of 2 000 files each, with no manifest and no `Dockerfile`, are not
    /// listed for them at all. Once `web/package.json` is there, it is found once by its name, and
    /// `web/` is listed only until that name is seen: the entries the folder's own order puts
    /// before it, and it (whatever that order is; this disk sorts its entries, others do not). A
    /// disk that tells letter case apart lists nothing: the look-up is exact there.
    #[test]
    fn a_folder_is_listed_for_its_markers_only_when_a_look_up_finds_one() {
        use super::{DirTree, Searched};
        let dir = scratch("n1-look-up");
        std::fs::create_dir_all(dir.join("web")).unwrap();
        for i in 0..2_000 {
            std::fs::write(dir.join(format!("z{i:04}.txt")), "").unwrap();
            std::fs::write(dir.join(format!("web/z{i:04}.txt")), "").unwrap();
        }
        let tree = DirTree::new(&dir);
        let folders = [dir.clone(), dir.join("web")];
        let mut found = std::collections::BTreeSet::new();
        let mut entries = Vec::new();
        let searched = tree.markers_of(&folders, &mut found, &mut entries, usize::MAX);
        assert_eq!(
            searched,
            Some(Searched::default()),
            "no look-up found a marker: nothing is listed"
        );
        assert!(entries.is_empty(), "{entries:?}");
        // The control: a manifest in `web/`.
        std::fs::write(dir.join("web/package.json"), "{}").unwrap();
        let searched = tree.markers_of(&folders, &mut found, &mut entries, usize::MAX);
        let exact = std::fs::symlink_metadata(dir.join("web/PACKAGE.JSON")).is_err();
        let until_seen = if exact {
            0
        } else {
            1 + std::fs::read_dir(dir.join("web"))
                .unwrap()
                .position(|e| e.unwrap().file_name().to_str() == Some("package.json"))
                .unwrap()
        };
        assert_eq!(
            searched,
            Some(Searched {
                listed: until_seen,
                cut: false
            }),
            "listed until the name was seen, then stopped"
        );
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["web/package.json"], "found once, by its name");
        assert_eq!(entries[0].size, Some(2), "{entries:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The marker search lists at most `cap` of a folder's entries. A wrong-case `Package.json`
    /// beside 50 files, which a look-up of `package.json` finds on a disk that ignores letter case,
    /// lists 10 of them with a cap of 10, never all 51, says the search was cut, and is not taken
    /// for `package.json`. The control: an exact `package.json`, with a cap above the folder's 51
    /// entries, is found and nothing is cut. A disk that tells letter case apart lists nothing (the
    /// look-up is exact there), so this guards only where the disk ignores letter case: Windows,
    /// and macOS by default.
    #[test]
    fn the_marker_search_lists_at_most_its_cap() {
        use super::{DirTree, Searched};
        for (manifest, control) in [("Package.json", false), ("package.json", true)] {
            let dir = scratch(if control {
                "nit1-cap-control"
            } else {
                "nit1-cap"
            });
            for i in 0..50 {
                std::fs::write(dir.join(format!("a{i:02}.txt")), "").unwrap();
            }
            std::fs::write(dir.join(manifest), "{}").unwrap();
            let exact = std::fs::symlink_metadata(dir.join("PACKAGE.JSON")).is_err();
            let mut found = std::collections::BTreeSet::new();
            let mut entries = Vec::new();
            let cap = if control { 100 } else { 10 };
            let searched = DirTree::new(&dir)
                .markers_of(std::slice::from_ref(&dir), &mut found, &mut entries, cap)
                .unwrap();
            let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
            if control {
                assert!(!searched.cut && searched.listed <= 51, "{searched:?}");
                assert_eq!(paths, ["package.json"], "the control");
            } else {
                let cut = if exact {
                    Searched::default()
                } else {
                    Searched {
                        listed: 10,
                        cut: true,
                    }
                };
                assert_eq!(searched, cut, "at most the cap, then cut");
                assert!(
                    paths.is_empty(),
                    "never taken for `package.json`: {paths:?}"
                );
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A file the folder lists but that cannot be opened (another program holds it without sharing)
    /// is said, never taken for an absent one. The controls: a missing file is absent, and the same
    /// file is read once it is free.
    #[cfg(windows)]
    #[test]
    fn a_file_another_program_holds_is_said_never_absent() {
        use std::os::windows::fs::OpenOptionsExt as _;

        use super::DirTree;
        let dir = scratch("n2-held");
        let full = dir.join("package.json");
        std::fs::write(&full, "{}").unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&full)
            .unwrap();
        let read = DirTree::read_file(&full, "package.json", 1024, || {});
        assert!(
            matches!(&read, Err(TreeError::Unreadable { path, .. }) if path == "package.json"),
            "{read:?}"
        );
        drop(held);
        let missing = DirTree::read_file(&dir.join("gone.json"), "gone.json", 1024, || {});
        assert!(matches!(missing, Ok(None)), "{missing:?}");
        let free = DirTree::read_file(&full, "package.json", 1024, || {}).unwrap();
        assert_eq!(free.as_deref(), Some(&b"{}"[..]), "the control");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The variable that hands [`unreadable_as_another_user`] its file.
    #[cfg(unix)]
    const UNREADABLE_AT: &str = "EVER_BUILD_DETECT_UNREADABLE_AT";

    /// On Unix, a file without read permission is said, never taken for an absent one. A user who
    /// reads every file anyway (root) does not skip it. Root may start a program as another user,
    /// so the check runs in a child of this test binary started as `nobody` (with the ids the
    /// system gives it, [`nobody`]), [`unreadable_as_another_user`]; the test fails when that child
    /// runs and the check fails. Only when no child can be started as `nobody` here (the system
    /// names no such user, or it may not run this binary: a folder on its path it cannot enter,
    /// say) does the test say that it skipped, and why ([`skipped_unreadable`]). CI's Linux runners
    /// do not run tests as root, so only a run as root takes this branch.
    #[cfg(unix)]
    #[test]
    fn a_file_without_read_permission_is_said_never_absent() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::process::CommandExt as _;

        use super::DirTree;
        let dir = scratch("n2-mode");
        let full = dir.join("package.json");
        std::fs::write(&full, "{}").unwrap();
        std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&full).is_err() {
            let read = DirTree::read_file(&full, "package.json", 1024, || {});
            std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(
                matches!(&read, Err(TreeError::Unreadable { path, .. }) if path == "package.json"),
                "{read:?}"
            );
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        // Root: the check runs as `nobody`, in a child of this binary, with the ids this system
        // gives `nobody` (they differ between systems).
        let child = nobody().and_then(|(uid, gid)| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tree::tests::unreadable_as_another_user",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env(UNREADABLE_AT, &full)
                .uid(uid)
                .gid(gid)
                .output()
                .map_err(|e| e.to_string())
        });
        let _ = std::fs::remove_dir_all(&dir);
        match child {
            Ok(out) => {
                let said = String::from_utf8_lossy(&out.stdout);
                assert!(
                    out.status.success() && said.contains("1 passed"),
                    "the check as `nobody`: {said}{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            Err(why) => {
                let _ = std::io::Write::write_all(
                    &mut std::io::stderr(),
                    skipped_unreadable(&why).as_bytes(),
                );
            }
        }
    }

    /// The user and group ids this system gives `nobody` (65534 on Debian and its kin, 99 on
    /// others, 4294967294 on macOS), read with `id`; why not, when it cannot say.
    #[cfg(unix)]
    fn nobody() -> Result<(u32, u32), String> {
        let id = |flag: &str| -> Result<u32, String> {
            let asked = format!("`id {flag} nobody`");
            let out = std::process::Command::new("id")
                .args([flag, "nobody"])
                .output()
                .map_err(|e| format!("{asked}: {e}"))?;
            let text = String::from_utf8_lossy(&out.stdout);
            if !out.status.success() {
                return Err(format!(
                    "{asked}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            text.trim()
                .parse()
                .map_err(|e| format!("{asked} answered {:?}: {e}", text.trim()))
        };
        Ok((id("-u")?, id("-g")?))
    }

    /// The ids of `nobody` are the system's, read from `id`, never a number written here: the user
    /// `id` names `nobody` has the user id read, and it is not root. Where the system names no
    /// `nobody` or has no `id`, it says that it skipped, and why, as the root test it serves does
    /// there.
    #[cfg(unix)]
    #[test]
    fn nobodys_ids_are_the_systems() {
        let uid = match nobody() {
            Ok((uid, _)) => uid,
            Err(why) => {
                let _ = std::io::Write::write_all(
                    &mut std::io::stderr(),
                    format!("skipped: nobodys_ids_are_the_systems: {why}\n").as_bytes(),
                );
                return;
            }
        };
        assert_ne!(uid, 0, "nobody is not root");
        let out = std::process::Command::new("id")
            .args(["-un", &uid.to_string()])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "nobody");
    }

    /// The check of [`a_file_without_read_permission_is_said_never_absent`], run by it as `nobody`
    /// when the tests run as root; it checks nothing when it is not handed a file.
    #[cfg(unix)]
    #[test]
    #[ignore = "run as another user by a_file_without_read_permission_is_said_never_absent"]
    fn unreadable_as_another_user() {
        use super::DirTree;
        let Some(full) = std::env::var_os(UNREADABLE_AT) else {
            return;
        };
        let read = DirTree::read_file(std::path::Path::new(&full), "package.json", 1024, || {});
        assert!(
            matches!(&read, Err(TreeError::Unreadable { path, .. }) if path == "package.json"),
            "{read:?}"
        );
    }

    /// What the unreadable file's test says when it skips: that it skipped, and why.
    fn skipped_unreadable(why: &dyn std::fmt::Display) -> String {
        format!(
            "skipped: a_file_without_read_permission_is_said_never_absent: this user (root) reads a file without read permission, and the check could not run as `nobody` ({why}), so it was not checked here\n"
        )
    }

    /// Nit I: the skip names the test, says it skipped and gives the system's reason.
    #[test]
    fn the_unreadable_tests_skip_says_why() {
        let said = skipped_unreadable(&std::io::Error::from_raw_os_error(13));
        assert!(
            said.starts_with("skipped: a_file_without_read_permission_is_said_never_absent"),
            "{said}"
        );
        assert!(said.contains("could not run as `nobody` ("), "{said}");
        assert!(said.contains("was not checked here"), "{said}");
    }

    /// On Unix, the open itself refuses a symbolic link, and it never waits on a FIFO that no
    /// program writes: it answers at once, and the handle is refused as not a regular file before
    /// anything is read. The FIFO is made with `mkfifo`; without it the test says so and checks the
    /// link only. The flags come from `libc` on every Unix target, so the test runs on each of
    /// them.
    #[cfg(unix)]
    #[test]
    fn on_unix_the_open_refuses_a_link_and_never_waits_on_a_fifo() {
        use super::{DirTree, open_no_follow};
        let dir = scratch("n3-unix");
        let target = dir.join("target.txt");
        std::fs::write(&target, "EVER-SENTINEL-H62-n3").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            open_no_follow(&link).is_err(),
            "the open itself refuses a link"
        );
        let fifo = dir.join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        if made {
            let (tx, rx) = std::sync::mpsc::channel();
            let at = fifo.clone();
            std::thread::spawn(move || {
                let _ = tx.send(open_no_follow(&at).map(|f| f.metadata().map(|m| m.is_file())));
            });
            let opened = rx
                .recv_timeout(std::time::Duration::from_mins(1))
                .expect("the open of a FIFO nobody writes answers at once");
            assert!(
                matches!(opened, Ok(Ok(false)) | Err(_)),
                "never a regular file: {opened:?}"
            );
            let full = dir.join("package.json");
            std::fs::write(&full, "{}").unwrap();
            let swapped = DirTree::read_file(&full, "package.json", 1024, || {
                std::fs::remove_file(&full).unwrap();
                let _ = std::process::Command::new("mkfifo").arg(&full).status();
            });
            assert!(matches!(swapped, Ok(None)), "{swapped:?}");
        } else {
            let _ = std::io::Write::write_all(
                &mut std::io::stderr(),
                b"skipped in part: on_unix_the_open_refuses_a_link_and_never_waits_on_a_fifo: no mkfifo here, the FIFO was not checked\n",
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
