//! A repository read through the `RepoReader` slot (spec 083 / H62): the tree at one commit,
//! read through the workspace's connection or anonymously, as the slot's provider decides.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_vcs_api::{LocatedRepo, ReadCx, RepoReader, TreeKind};

use crate::tree::{Entry, EntryKind, FileTree, Listing, TreeError};

/// A repository at one commit, read through [`RepoReader`].
#[derive(Debug, Clone)]
pub struct RemoteTree {
    reader: RepoReader,
    cx: ReadCx,
    repo: LocatedRepo,
    commit: String,
    /// The sizes the listing told, to tell a size refusal from any other.
    sizes: Arc<Mutex<HashMap<String, u64>>>,
}

impl RemoteTree {
    /// The tree of `repo` at `commit`, read as `cx` (its workspace and principal).
    #[must_use]
    pub fn new(
        reader: RepoReader,
        cx: ReadCx,
        repo: LocatedRepo,
        commit: impl Into<String>,
    ) -> Self {
        Self {
            reader,
            cx,
            repo,
            commit: commit.into(),
            sizes: Arc::default(),
        }
    }

    /// The commit it reads at.
    #[must_use]
    pub fn commit(&self) -> &str {
        &self.commit
    }
}

/// A host's refusal of a blob read. The contract answers `Invalid` for a file larger than the read
/// allows; only that one is [`TreeError::TooLarge`] (the listing said the file is larger, or the
/// refusal names the limit), any other `Invalid` stays the host's error.
fn mapped(e: OneError, path: &str, limit: u64, size: Option<u64>) -> TreeError {
    match e {
        OneError::NotConfigured(why) => TreeError::Unsupported(why),
        OneError::Invalid(why)
            if size.is_some_and(|s| s > limit) || why.contains(&limit.to_string()) =>
        {
            TreeError::TooLarge {
                path: path.to_owned(),
                limit,
            }
        }
        other => TreeError::Source(other),
    }
}

#[async_trait]
impl FileTree for RemoteTree {
    async fn list(&self, limit: usize) -> Result<Listing, TreeError> {
        let mut entries: Vec<Entry> = self
            .reader
            .tree(&self.cx, &self.repo, &self.commit, "", limit)
            .await
            .map_err(|e| match e {
                OneError::NotConfigured(why) => TreeError::Unsupported(why),
                other => TreeError::Source(other),
            })?
            .into_iter()
            .map(|e| Entry {
                path: e.path,
                kind: match e.kind {
                    TreeKind::File => EntryKind::File,
                    TreeKind::Dir => EntryKind::Dir,
                    TreeKind::Symlink | TreeKind::Submodule => EntryKind::Other,
                },
                size: e.size,
            })
            .collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        {
            let mut sizes = self.sizes.lock().unwrap_or_else(PoisonError::into_inner);
            for e in &entries {
                if let Some(size) = e.size {
                    sizes.insert(e.path.clone(), size);
                }
            }
        }
        // The host gave as many as asked: there may be more.
        let truncated = entries.len() >= limit;
        Ok(Listing { entries, truncated })
    }

    async fn read(&self, path: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, TreeError> {
        self.reader
            .blob(&self.cx, &self.repo, &self.commit, path, max_bytes)
            .await
            .map_err(|e| {
                let size = self
                    .sizes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(path)
                    .copied();
                mapped(e, path, max_bytes, size)
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::{OneError, Principal, WorkspaceId};
    use ever_one_vcs_api::{
        LocatedRepo, ReadCx, RefInfo, RepoLocator, RepoReadProvider, RepoReader, RepoRef,
        SourceRepo, TreeEntry, TreeKind, Visibility,
    };

    use super::RemoteTree;
    use crate::tree::{EntryKind, FileTree, TreeError};

    /// A reader over two fixed files; `tree` and `blob` answer what a host would.
    struct Fixed;

    #[async_trait]
    impl RepoReadProvider for Fixed {
        async fn locate(
            &self,
            _ws: &ReadCx,
            _l: &RepoLocator,
        ) -> Result<Option<LocatedRepo>, OneError> {
            Ok(None)
        }
        async fn branches(&self, _ws: &ReadCx, _r: &LocatedRepo) -> Result<Vec<RefInfo>, OneError> {
            Ok(Vec::new())
        }
        async fn resolve_ref(
            &self,
            _ws: &ReadCx,
            _r: &LocatedRepo,
            _g: &str,
        ) -> Result<Option<String>, OneError> {
            Ok(None)
        }
        async fn tree(
            &self,
            _ws: &ReadCx,
            _r: &LocatedRepo,
            commit: &str,
            _p: &str,
            _limit: usize,
        ) -> Result<Vec<TreeEntry>, OneError> {
            if commit == "nofiles" {
                return Err(ever_one_vcs_api::unsupported("git", "list_tree"));
            }
            Ok(vec![
                TreeEntry {
                    path: "src".into(),
                    kind: TreeKind::Dir,
                    size: None,
                },
                TreeEntry {
                    path: "package.json".into(),
                    kind: TreeKind::File,
                    size: Some(2),
                },
                TreeEntry {
                    path: "src/big.js".into(),
                    kind: TreeKind::File,
                    size: Some(1_000),
                },
            ])
        }
        async fn blob(
            &self,
            _ws: &ReadCx,
            _r: &LocatedRepo,
            _c: &str,
            path: &str,
            max: u64,
        ) -> Result<Option<Vec<u8>>, OneError> {
            match path {
                "package.json" => Ok(Some(b"{}".to_vec())),
                "src/big.js" if max < 1_000 => Err(OneError::invalid("larger")),
                "bad" => Err(OneError::invalid("a path with a NUL")),
                _ => Ok(None),
            }
        }
        async fn search_public(
            &self,
            _ws: &ReadCx,
            _h: &str,
            _q: &str,
            _p: u32,
        ) -> Result<Vec<SourceRepo>, OneError> {
            Ok(Vec::new())
        }
    }

    fn rcx() -> ReadCx {
        ReadCx {
            workspace: WorkspaceId::new(),
            principal: Principal::Anonymous,
        }
    }

    fn located() -> LocatedRepo {
        LocatedRepo {
            repo: RepoRef {
                host: "fake".into(),
                owner: "o".into(),
                repo: "r".into(),
            },
            connection: None,
            visibility: Visibility::Public,
            default_branch: "main".into(),
            base_url: None,
            external_id: None,
            html_url: None,
        }
    }

    #[tokio::test]
    async fn a_remote_tree_reads_through_the_reader_slot() {
        let reader = RepoReader::new();
        reader.install(Arc::new(Fixed)).unwrap();
        let tree = RemoteTree::new(reader.clone(), rcx(), located(), "abc");
        let listing = tree.list(100).await.unwrap();
        assert_eq!(listing.entries[0].path, "package.json", "sorted");
        assert_eq!(listing.entries[1].kind, EntryKind::Dir);
        assert!(!listing.truncated);
        assert!(tree.list(3).await.unwrap().truncated, "as many as asked");
        assert_eq!(tree.read("package.json", 10).await.unwrap().unwrap(), b"{}");
        assert!(matches!(
            tree.read("src/big.js", 10).await,
            Err(TreeError::TooLarge { .. })
        ));
        assert!(tree.read("absent", 10).await.unwrap().is_none());
        // Another refusal is the host's, not a size (the control is big.js above).
        assert!(matches!(
            tree.read("bad", 10).await,
            Err(TreeError::Source(OneError::Invalid(_)))
        ));
        // A host without a file API says so.
        let bare = RemoteTree::new(reader, rcx(), located(), "nofiles");
        assert!(matches!(
            bare.list(10).await,
            Err(TreeError::Unsupported(_))
        ));
        // An empty slot is a source error that says so too.
        let empty = RemoteTree::new(RepoReader::new(), rcx(), located(), "abc");
        assert!(matches!(
            empty.list(10).await,
            Err(TreeError::Unsupported(_))
        ));
    }
}
