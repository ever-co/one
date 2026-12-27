//! An in-memory Git host for provider stand-ins: repositories with commits, branches, tags, pull
//! requests and collaborator permissions, and nothing of any host's API. A provider's tests put
//! its host's REST routes in front of one [`MemoryHost`] and script it through
//! [`super::ScriptedHost`], so every recorded-API provider runs the kit against the same model
//! (the fake keeps its own, older one).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use time::OffsetDateTime;

use crate::ChangedFiles;

/// One commit: a whole snapshot of the tree.
#[derive(Debug, Clone)]
pub struct MemCommit {
    /// The commit id (40 hex).
    pub sha: String,
    /// Its parent.
    pub parent: Option<String>,
    /// The message.
    pub message: String,
    /// The author's name.
    pub author: String,
    /// When.
    pub at: OffsetDateTime,
    /// Every file at this commit (path → content).
    pub files: BTreeMap<String, String>,
}

/// A pull or merge request.
#[derive(Debug, Clone)]
pub struct MemPull {
    /// The number.
    pub number: u64,
    /// The title.
    pub title: String,
    /// `open`, `closed` or `merged`.
    pub state: String,
    /// The head commit.
    pub head_sha: String,
    /// The head branch.
    pub head_ref: String,
    /// The head repository (`owner/name`).
    pub head_repo: String,
    /// The base branch.
    pub base_ref: String,
    /// The author's login.
    pub author: String,
    /// Draft?
    pub draft: bool,
    /// Labels.
    pub labels: Vec<String>,
}

/// A repository.
#[derive(Debug, Clone)]
pub struct MemRepo {
    /// The stable id (a rename keeps it).
    pub id: u64,
    /// Owner.
    pub owner: String,
    /// Name.
    pub name: String,
    /// Private?
    pub private: bool,
    /// The default branch.
    pub default_branch: String,
    /// Every commit, oldest first.
    pub commits: Vec<MemCommit>,
    /// Branch → head.
    pub branches: BTreeMap<String, String>,
    /// Tags with their commits, in the order they were made.
    pub tags: Vec<(String, String)>,
    /// Pull requests by number.
    pub pulls: BTreeMap<u64, MemPull>,
    /// Login → `admin`, `write`, `read` or `none`.
    pub permissions: BTreeMap<String, String>,
    /// Commit statuses, in the order they were set (the newest per commit and context counts).
    pub statuses: Vec<MemStatus>,
    /// Comments on pull requests, in the order they were made.
    pub comments: Vec<MemComment>,
    /// Deployments, in the order they were made.
    pub deployments: Vec<MemDeployment>,
}

/// A commit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemStatus {
    /// The commit.
    pub sha: String,
    /// Its context.
    pub context: String,
    /// `pending`, `success`, `failure` or `error` (as the contract says it).
    pub state: String,
    /// Where it points.
    pub target_url: Option<String>,
    /// Its line.
    pub description: String,
}

/// A comment on a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemComment {
    /// The host-wide comment id.
    pub id: u64,
    /// The pull request's number.
    pub number: u64,
    /// Who wrote it.
    pub author: String,
    /// What it says.
    pub body: String,
}

/// A deployment and its statuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemDeployment {
    /// The host-wide deployment id.
    pub id: u64,
    /// The commit.
    pub sha: String,
    /// The environment.
    pub environment: String,
    /// `(state, url)`, oldest first.
    pub statuses: Vec<(String, Option<String>)>,
}

/// An entry of a tree listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemEntry {
    /// The path from the root.
    pub path: String,
    /// A directory (else a file).
    pub dir: bool,
    /// A file's size.
    pub size: u64,
}

fn fnv(seed: u128, s: &str) -> u128 {
    let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d ^ seed;
    for b in s.bytes() {
        h ^= u128::from(b);
        h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    h
}

impl MemRepo {
    /// `owner/name`.
    #[must_use]
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// The commit a ref names: `refs/heads/x`, `refs/tags/x`, a bare branch or tag name, or a
    /// commit id this repository has.
    #[must_use]
    pub fn resolve(&self, git_ref: &str) -> Option<String> {
        let tag = |name: &str| {
            self.tags
                .iter()
                .rev()
                .find(|(t, _)| t == name)
                .map(|(_, sha)| sha.clone())
        };
        if let Some(branch) = git_ref.strip_prefix("refs/heads/") {
            return self.branches.get(branch).cloned();
        }
        if let Some(name) = git_ref.strip_prefix("refs/tags/") {
            return tag(name);
        }
        self.branches
            .get(git_ref)
            .cloned()
            .or_else(|| tag(git_ref))
            .or_else(|| self.commit(git_ref).map(|c| c.sha.clone()))
    }

    /// One commit.
    #[must_use]
    pub fn commit(&self, sha: &str) -> Option<&MemCommit> {
        self.commits.iter().find(|c| c.sha == sha)
    }

    /// Every file and directory at a commit, sorted by path.
    #[must_use]
    pub fn tree(&self, sha: &str) -> Option<Vec<MemEntry>> {
        let commit = self.commit(sha)?;
        let mut dirs = BTreeSet::new();
        let mut out = Vec::new();
        for (path, content) in &commit.files {
            let mut at = 0;
            while let Some(i) = path[at..].find('/') {
                dirs.insert(path[..at + i].to_owned());
                at += i + 1;
            }
            out.push(MemEntry {
                path: path.clone(),
                dir: false,
                size: content.len() as u64,
            });
        }
        out.extend(dirs.into_iter().map(|path| MemEntry {
            path,
            dir: true,
            size: 0,
        }));
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Some(out)
    }

    /// A file's content at a commit.
    #[must_use]
    pub fn blob(&self, sha: &str, path: &str) -> Option<&str> {
        self.commit(sha)?.files.get(path).map(String::as_str)
    }

    /// The paths that differ between two commits' snapshots.
    #[must_use]
    pub fn compare(&self, base: &str, head: &str) -> Option<ChangedFiles> {
        let (a, b) = (self.commit(base)?, self.commit(head)?);
        let mut out = ChangedFiles::default();
        for (path, content) in &b.files {
            match a.files.get(path) {
                None => out.added.push(path.clone()),
                Some(old) if old != content => out.modified.push(path.clone()),
                Some(_) => {}
            }
        }
        for path in a.files.keys() {
            if !b.files.contains_key(path) {
                out.removed.push(path.clone());
            }
        }
        Some(out)
    }

    fn push_commit(
        &mut self,
        branch: &str,
        changes: &[(&str, Option<&str>)],
        message: &str,
    ) -> String {
        let parent = self
            .branches
            .get(branch)
            .or_else(|| self.branches.get(&self.default_branch))
            .cloned();
        let mut files = parent
            .as_deref()
            .and_then(|p| self.commit(p))
            .map(|c| c.files.clone())
            .unwrap_or_default();
        for (path, content) in changes {
            match content {
                Some(c) => {
                    files.insert((*path).to_owned(), (*c).to_owned());
                }
                None => {
                    files.remove(*path);
                }
            }
        }
        let n = self.commits.len() as u128;
        let seed = fnv((u128::from(self.id) << 64) | n, message);
        let tail = fnv(seed, branch) & 0xffff_ffff;
        let sha = format!("{:032x}{tail:08x}", fnv(seed, &format!("{files:?}")));
        self.commits.push(MemCommit {
            sha: sha.clone(),
            parent,
            message: message.to_owned(),
            author: "Ada".into(),
            at: OffsetDateTime::now_utc(),
            files,
        });
        self.branches.insert(branch.to_owned(), sha.clone());
        sha
    }
}

#[derive(Default)]
struct Inner {
    repos: Vec<MemRepo>,
    next_id: u64,
    /// Comment and deployment ids, host-wide like a host's.
    next_object: u64,
}

/// The host: shared, cheap to clone.
#[derive(Clone, Default)]
pub struct MemoryHost(Arc<Mutex<Inner>>);

impl std::fmt::Debug for MemoryHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryHost").finish_non_exhaustive()
    }
}

fn is(repo: &MemRepo, owner: &str, name: &str) -> bool {
    repo.owner.eq_ignore_ascii_case(owner) && repo.name.eq_ignore_ascii_case(name)
}

impl MemoryHost {
    /// An empty host.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with<T>(&self, f: impl FnOnce(&mut Inner) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Creates a private repository whose `main` holds `files` in one commit.
    #[must_use]
    pub fn create(&self, owner: &str, name: &str, files: &[(&str, &str)]) -> MemRepo {
        self.with(|s| {
            s.next_id += 1;
            let mut repo = MemRepo {
                id: 1000 + s.next_id,
                owner: owner.to_owned(),
                name: name.to_owned(),
                private: true,
                default_branch: "main".into(),
                commits: Vec::new(),
                branches: BTreeMap::new(),
                tags: Vec::new(),
                pulls: BTreeMap::new(),
                permissions: BTreeMap::new(),
                statuses: Vec::new(),
                comments: Vec::new(),
                deployments: Vec::new(),
            };
            let changes: Vec<(&str, Option<&str>)> =
                files.iter().map(|(p, c)| (*p, Some(*c))).collect();
            repo.push_commit("main", &changes, "initial commit");
            s.repos.push(repo.clone());
            repo
        })
    }

    /// Commits on `branch` (created from the default branch when absent); the new head, or
    /// `None` for an unknown repository.
    #[must_use]
    pub fn commit(
        &self,
        owner: &str,
        name: &str,
        branch: &str,
        changes: &[(&str, Option<&str>)],
        message: &str,
    ) -> Option<String> {
        self.update(owner, name, |r| r.push_commit(branch, changes, message))
    }

    /// Tags `sha`; whether the repository has it.
    #[must_use]
    pub fn tag(&self, owner: &str, name: &str, tag: &str, sha: &str) -> bool {
        self.update(owner, name, |r| {
            if r.commit(sha).is_none() {
                return false;
            }
            r.tags.push((tag.to_owned(), sha.to_owned()));
            true
        })
        .unwrap_or(false)
    }

    /// A repository by name (any case).
    #[must_use]
    pub fn repo(&self, owner: &str, name: &str) -> Option<MemRepo> {
        self.with(|s| s.repos.iter().find(|r| is(r, owner, name)).cloned())
    }

    /// A repository by its stable id.
    #[must_use]
    pub fn repo_by_id(&self, id: u64) -> Option<MemRepo> {
        self.with(|s| s.repos.iter().find(|r| r.id == id).cloned())
    }

    /// Every repository, newest first.
    #[must_use]
    pub fn repos(&self) -> Vec<MemRepo> {
        self.with(|s| s.repos.iter().rev().cloned().collect())
    }

    /// Changes a repository in place (rename it, open a pull request, set a permission).
    pub fn update<T>(
        &self,
        owner: &str,
        name: &str,
        f: impl FnOnce(&mut MemRepo) -> T,
    ) -> Option<T> {
        self.with(|s| s.repos.iter_mut().find(|r| is(r, owner, name)).map(f))
    }

    /// Opens pull request `head` → `base` by `author` (same repository); its number, or `None`
    /// for an unknown repository or branch.
    #[must_use]
    pub fn open_pull(
        &self,
        owner: &str,
        name: &str,
        head: &str,
        base: &str,
        author: &str,
    ) -> Option<u64> {
        self.update(owner, name, |r| {
            let head_sha = r.branches.get(head)?.clone();
            r.branches.get(base)?;
            let number = r.pulls.keys().next_back().map_or(1, |n| n + 1);
            let pull = MemPull {
                number,
                title: format!("{head} into {base}"),
                state: "open".into(),
                head_sha,
                head_ref: head.to_owned(),
                head_repo: r.full_name(),
                base_ref: base.to_owned(),
                author: author.to_owned(),
                draft: false,
                labels: Vec::new(),
            };
            r.pulls.insert(number, pull);
            Some(number)
        })
        .flatten()
    }

    /// Sets a commit status; whether the repository has the commit.
    #[must_use]
    pub fn set_status(&self, owner: &str, name: &str, status: MemStatus) -> bool {
        self.update(owner, name, |r| {
            if r.commit(&status.sha).is_none() {
                return false;
            }
            r.statuses.push(status);
            true
        })
        .unwrap_or(false)
    }

    /// The newest status per context on `sha`, by context.
    #[must_use]
    pub fn statuses(&self, owner: &str, name: &str, sha: &str) -> Vec<MemStatus> {
        let all = self
            .repo(owner, name)
            .map(|r| r.statuses)
            .unwrap_or_default();
        let mut newest: BTreeMap<String, MemStatus> = BTreeMap::new();
        for s in all.into_iter().filter(|s| s.sha == sha) {
            newest.insert(s.context.clone(), s);
        }
        newest.into_values().collect()
    }

    /// Adds a comment to pull request `number`; its id, or `None` for an unknown one.
    #[must_use]
    pub fn add_comment(
        &self,
        owner: &str,
        name: &str,
        number: u64,
        author: &str,
        body: &str,
    ) -> Option<u64> {
        self.with(|s| {
            let repo = s.repos.iter_mut().find(|r| is(r, owner, name))?;
            repo.pulls.get(&number)?;
            s.next_object += 1;
            let id = 5000 + s.next_object;
            repo.comments.push(MemComment {
                id,
                number,
                author: author.to_owned(),
                body: body.to_owned(),
            });
            Some(id)
        })
    }

    /// Replaces comment `id`'s body; the comment as it is now, or `None` for an unknown one.
    #[must_use]
    pub fn edit_comment(&self, owner: &str, name: &str, id: u64, body: &str) -> Option<MemComment> {
        self.update(owner, name, |r| {
            let c = r.comments.iter_mut().find(|c| c.id == id)?;
            body.clone_into(&mut c.body);
            Some(c.clone())
        })
        .flatten()
    }

    /// The comments on pull request `number`, oldest first.
    #[must_use]
    pub fn comments(&self, owner: &str, name: &str, number: u64) -> Vec<MemComment> {
        self.repo(owner, name)
            .map(|r| {
                r.comments
                    .into_iter()
                    .filter(|c| c.number == number)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Creates a deployment of `sha` to `environment`; its id, or `None` for an unknown commit.
    #[must_use]
    pub fn create_deployment(
        &self,
        owner: &str,
        name: &str,
        sha: &str,
        environment: &str,
    ) -> Option<u64> {
        self.with(|s| {
            let repo = s.repos.iter_mut().find(|r| is(r, owner, name))?;
            repo.commit(sha)?;
            s.next_object += 1;
            let id = 5000 + s.next_object;
            repo.deployments.push(MemDeployment {
                id,
                sha: sha.to_owned(),
                environment: environment.to_owned(),
                statuses: Vec::new(),
            });
            Some(id)
        })
    }

    /// Adds a status to deployment `id`; whether it exists.
    #[must_use]
    pub fn deployment_status(
        &self,
        owner: &str,
        name: &str,
        id: u64,
        state: &str,
        url: Option<&str>,
    ) -> bool {
        self.update(owner, name, |r| {
            let Some(d) = r.deployments.iter_mut().find(|d| d.id == id) else {
                return false;
            };
            d.statuses.push((state.to_owned(), url.map(str::to_owned)));
            true
        })
        .unwrap_or(false)
    }

    /// Removes a repository; whether it existed.
    #[must_use]
    pub fn remove(&self, owner: &str, name: &str) -> bool {
        self.with(|s| {
            let before = s.repos.len();
            s.repos.retain(|r| !is(r, owner, name));
            s.repos.len() != before
        })
    }
}

#[cfg(test)]
mod tests {
    use super::MemoryHost;

    #[test]
    fn the_model_keeps_history_refs_and_trees() {
        let host = MemoryHost::new();
        let repo = host.create(
            "acme",
            "shop",
            &[("README.md", "hi"), ("apps/web/a.ts", "a")],
        );
        let first = repo.resolve("main").unwrap();
        let head = host
            .commit(
                "acme",
                "shop",
                "feature/x",
                &[("b.txt", Some("b")), ("README.md", None)],
                "b",
            )
            .unwrap();
        assert!(host.tag("ACME", "Shop", "v1", &first));
        assert!(!host.tag("acme", "shop", "v2", "nope"));
        let repo = host.repo("acme", "shop").unwrap();
        assert_eq!(
            repo.resolve("refs/heads/feature/x").as_deref(),
            Some(head.as_str())
        );
        assert_eq!(
            repo.resolve("refs/tags/v1").as_deref(),
            Some(first.as_str())
        );
        assert_eq!(repo.resolve(&first).as_deref(), Some(first.as_str()));
        assert_eq!(repo.resolve("nope"), None);
        let tree = repo.tree(&first).unwrap();
        assert!(tree.iter().any(|e| e.path == "apps" && e.dir));
        assert!(
            tree.iter()
                .any(|e| e.path == "apps/web/a.ts" && !e.dir && e.size == 1)
        );
        let diff = repo.compare(&first, &head).unwrap();
        assert_eq!(diff.added, ["b.txt"]);
        assert_eq!(diff.removed, ["README.md"]);
        assert_eq!(repo.blob(&head, "b.txt"), Some("b"));
        assert_eq!(host.repo_by_id(repo.id).unwrap().name, "shop");
    }
}
